//! Export and import in chunks: export text goes to JavaScript a chunk at a time, and import
//! text is read from a list of chunks, so neither is held whole in wasm memory.

use std::io::{BufReader, Write};

use cairndb::{Error, ErrorKind, ExportOptions};
use js_sys::{Array, Function, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::callbacks::thrown;
use crate::convert::float;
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
    /// (`Uint8Array`) as it is written. Returns how many records it wrote.
    ///
    /// # Errors
    ///
    /// `invalidValue` for an unknown collection, `storage` if SQLite fails or `sink` throws.
    pub fn export(&self, collections: &JsValue, conflicts: bool, sink: &Function) -> JsResult<f64> {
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
        let count = self
            .db()
            .and_then(|db| {
                let mut options = ExportOptions::default().with_conflicts(conflicts);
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
        Ok(float(count))
    }

    /// Reads an export (`spec/data-model.md` section 12) from `chunks`, a list of `Uint8Array`
    /// holding its UTF-8 text in order, into the database, as one transaction. Returns how many
    /// records it inserted.
    ///
    /// # Errors
    ///
    /// The first failing line's error, naming the line: `invalidValue`, `exists`, `required`,
    /// `formatTooNew`, `storage`. Nothing is stored.
    pub fn import(&mut self, chunks: &JsValue) -> JsResult<f64> {
        if !Array::is_array(chunks)
            || !Array::from(chunks).every(&mut |c, _, _| c.is_instance_of::<Uint8Array>())
        {
            return Err(js(&invalid("an import reads a list of Uint8Array")));
        }
        let mut input = BufReader::new(Chunks {
            list: Array::from(chunks),
            next: 0,
            current: Vec::new(),
            at: 0,
        });
        self.db_mut()
            .and_then(|db| db.import(&mut input))
            .map(|report| float(report.records))
            .map_err(|e| js(&e))
    }
}
