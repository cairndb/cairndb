//! Export and import in chunks: export text goes to JavaScript a chunk at a time, and import
//! text is read from a list of chunks or staged in the database a piece at a time, so neither is
//! held whole in wasm memory.

use std::io::{BufReader, Write};

use cairndb::{
    Error, ErrorKind, ExportOptions, ExportReport, ImportOptions, ImportReport, OnExisting,
};
use js_sys::{Array, Function, Object, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::callbacks::thrown;
use crate::convert::{float, set, whole};
use crate::database::WasmDatabase;
use crate::errors::{JsResult, invalid, js};

/// How many bytes of an export go to JavaScript at a time.
pub(crate) const CHUNK: usize = 64 * 1024;

/// Export text on its way to a JavaScript function, in chunks of about [`CHUNK`] bytes.
pub(crate) struct Sink<'a> {
    function: &'a Function,
    buffer: Vec<u8>,
}

impl Sink<'_> {
    fn send(&mut self) -> std::io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = Uint8Array::from(self.buffer.as_slice());
        self.buffer.clear();
        self.function
            .call1(&JsValue::UNDEFINED, &chunk)
            .map(|_| ())
            .map_err(|e| std::io::Error::other(thrown(&e)))
    }
}

impl Write for Sink<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= CHUNK {
            self.send()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send()
    }
}

/// Import text read from a list of `Uint8Array`, copied into wasm one chunk at a time.
pub(crate) struct Chunks {
    list: Array,
    next: u32,
    current: Vec<u8>,
    at: usize,
}

impl std::io::Read for Chunks {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.current.len() {
            if self.next >= self.list.length() {
                return Ok(0);
            }
            self.current = Uint8Array::new(&self.list.get(self.next)).to_vec();
            self.next += 1;
            self.at = 0;
        }
        let n = out.len().min(self.current.len() - self.at);
        out[..n].copy_from_slice(&self.current[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

#[wasm_bindgen(js_class = Db)]
impl WasmDatabase {
    /// Writes the records of `collections` (a list of names), or of every collection when it is
    /// `undefined`, as JSON lines (`spec/data-model.md` section 12), with each record's open
    /// conflicts when `conflicts` is true. The text goes to `sink` in chunks of UTF-8 bytes
    /// (`Uint8Array`) as it is written. With `setAside`, the records are written as they would be
    /// with the set-aside transactions taken back in. Returns `{ records, setAside }`: how many
    /// records it wrote, and how many set-aside transactions it left out.
    ///
    /// # Errors
    ///
    /// `invalidValue` for an unknown collection, `storage` if SQLite fails or `sink` throws.
    pub fn export(
        &mut self,
        collections: &JsValue,
        conflicts: bool,
        #[wasm_bindgen(js_name = setAside)] set_aside: bool,
        sink: &Function,
    ) -> JsResult<Object> {
        let names: Option<Vec<String>> = if collections.is_undefined() || collections.is_null() {
            None
        } else if Array::is_array(collections) {
            Some(
                Array::from(collections)
                    .iter()
                    .map(|n| {
                        n.as_string()
                            .ok_or_else(|| js(&invalid("a collection name must be a string")))
                    })
                    .collect::<JsResult<_>>()?,
            )
        } else {
            return Err(js(&invalid("`collections` must be a list of names")));
        };
        let mut out = Sink {
            function: sink,
            buffer: Vec::with_capacity(CHUNK),
        };
        let report = self
            .db_mut()
            .and_then(|db| {
                let mut options = ExportOptions::default()
                    .with_conflicts(conflicts)
                    .with_set_aside(set_aside);
                if let Some(names) = names {
                    options = options.with_collections(names);
                }
                db.export_with(&options, &mut out)
            })
            .map_err(|e| js(&e))?;
        out.flush().map_err(|e| {
            js(&Error::new(
                ErrorKind::Storage,
                format!("cannot write the export: {e}"),
            ))
        })?;
        Ok(export_report_to_js(&report))
    }

    /// Reads an export (`spec/data-model.md` section 12) from `chunks`, a list of `Uint8Array`
    /// holding its UTF-8 text in order, into the database, all or nothing. `onExisting` is
    /// `"fail"`, `"skip"` or `"replace"`; `maxLineBytes` the longest line it reads.
    /// Returns `{ records, replaced, skipped }`.
    ///
    /// # Errors
    ///
    /// The first failing line's error, naming the line: `invalidValue`, `exists`, `required`,
    /// `counterOverflow`, `formatTooNew`, `storage`. Nothing is stored.
    pub fn import(
        &mut self,
        chunks: &JsValue,
        on_existing: &str,
        max_line_bytes: &JsValue,
    ) -> JsResult<Object> {
        if !Array::is_array(chunks)
            || !Array::from(chunks).every(&mut |c, _, _| c.is_instance_of::<Uint8Array>())
        {
            return Err(js(&invalid("an import reads a list of Uint8Array")));
        }
        let options = import_options(on_existing, max_line_bytes).map_err(|e| js(&e))?;
        let mut input = BufReader::new(Chunks {
            list: Array::from(chunks),
            next: 0,
            current: Vec::new(),
            at: 0,
        });
        self.db_mut()
            .and_then(|db| db.import_with(&options, &mut input))
            .map(|report| report_to_js(&report))
            .map_err(|e| js(&e))
    }

    /// Begins a staged import, for input that arrives in pieces: the pieces wait in the database
    /// file (`Database::import_begin`). `onExisting` and `maxLineBytes` as for `import`. Returns
    /// its number.
    ///
    /// # Errors
    ///
    /// `invalidValue` for another `onExisting`; `storage` if SQLite fails.
    #[wasm_bindgen(js_name = importBegin)]
    pub fn import_begin(&mut self, on_existing: &str, max_line_bytes: &JsValue) -> JsResult<f64> {
        let options = import_options(on_existing, max_line_bytes).map_err(|e| js(&e))?;
        self.db_mut()
            .and_then(|db| db.import_begin(&options))
            .map(float)
            .map_err(|e| js(&e))
    }

    /// Adds the next piece of a staged import's UTF-8 text.
    ///
    /// # Errors
    ///
    /// `invalidValue` if no staged import has the number; `storage` or `storageFull` if SQLite
    /// fails.
    #[wasm_bindgen(js_name = importChunk)]
    pub fn import_chunk(&mut self, import: &JsValue, chunk: &Uint8Array) -> JsResult<()> {
        let import = whole(import, "an import's number").map_err(|e| js(&e))?;
        let text = chunk.to_vec();
        self.db_mut()
            .and_then(|db| db.import_chunk(import, &text))
            .map_err(|e| js(&e))
    }

    /// Reads a staged import's text as one import and ends it. Returns
    /// `{ records, replaced, skipped }`.
    ///
    /// # Errors
    ///
    /// `invalidValue` if no staged import has the number; otherwise as `import`.
    #[wasm_bindgen(js_name = importFinish)]
    pub fn import_finish(&mut self, import: &JsValue) -> JsResult<Object> {
        let import = whole(import, "an import's number").map_err(|e| js(&e))?;
        self.db_mut()
            .and_then(|db| db.import_finish(import))
            .map(|report| report_to_js(&report))
            .map_err(|e| js(&e))
    }

    /// Ends a staged import without reading it. Nothing is stored.
    ///
    /// # Errors
    ///
    /// `invalidValue` if no staged import has the number; `storage` if SQLite fails.
    #[wasm_bindgen(js_name = importAbort)]
    pub fn import_abort(&mut self, import: &JsValue) -> JsResult<()> {
        let import = whole(import, "an import's number").map_err(|e| js(&e))?;
        self.db_mut()
            .and_then(|db| db.import_abort(import))
            .map_err(|e| js(&e))
    }
}

fn import_options(on_existing: &str, max_line_bytes: &JsValue) -> Result<ImportOptions, Error> {
    let on_existing = match on_existing {
        "fail" => OnExisting::Fail,
        "skip" => OnExisting::Skip,
        "replace" => OnExisting::Replace,
        other => {
            return Err(invalid(format!(
                "`onExisting` is \"fail\", \"skip\" or \"replace\"; got {other:?}"
            )));
        }
    };
    let mut options = ImportOptions::default().with_on_existing(on_existing);
    if !max_line_bytes.is_undefined() {
        let bytes = whole(max_line_bytes, "`maxLineBytes`")?;
        let bytes = usize::try_from(bytes)
            .ok()
            .filter(|&b| b >= 1)
            .ok_or_else(|| invalid("`maxLineBytes` is a whole number of bytes from 1"))?;
        options = options.with_max_line_bytes(bytes);
    }
    Ok(options)
}

fn export_report_to_js(report: &ExportReport) -> Object {
    let out = Object::new();
    set(&out, "records", &float(report.records).into());
    set(&out, "setAside", &float(report.set_aside).into());
    out
}

fn report_to_js(report: &ImportReport) -> Object {
    let out = Object::new();
    set(&out, "records", &float(report.records).into());
    set(&out, "replaced", &float(report.replaced).into());
    set(&out, "skipped", &float(report.skipped).into());
    out
}
