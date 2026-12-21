//! Attachments (`spec/data-model.md` section 4.1), in the encryption build: content comes from
//! JavaScript and goes to it in pieces, so none is held whole in wasm memory.
//!
//! What spans several calls (content being prepared, prepared attachments, reads) is named by a
//! handle, a string the caller chooses and never uses twice. The keys and addresses of
//! attachments stay in here.

use std::collections::BTreeMap;

use cairndb::attachments::{
    Attachment, AttachmentChunks, AttachmentInfo, AttachmentPreparer, AttachmentWrites,
    Attachments, ContentState, PrepareOptions, PreparedAttachment, ReadTry, Resolution,
};
use cairndb::{Database, Error, ErrorKind, Transaction, Value};
use js_sys::{Array, Object, Uint8Array};
use serde_json::Value as JsonValue;
use wasm_bindgen::prelude::*;

use crate::convert::{
    author_to_js, define, device_hex, float, get, hex, object_keys, set, string, time_to_js, whole,
    write_from_js, write_to_js,
};
use crate::database::{WasmDatabase, closed};
use crate::errors::{JsResult, invalid, js};

/// The most bytes one chunk of content holds.
const CHUNK: usize = 64 * 1024;

/// The attachments under way, by handle.
#[derive(Default)]
pub(crate) struct Handles {
    preparing: BTreeMap<String, AttachmentPreparer>,
    prepared: BTreeMap<String, PreparedAttachment>,
    reads: BTreeMap<String, AttachmentChunks>,
}

/// The most bytes one `attachmentNext` gives, a chunk more or less.
const MAX_READ: usize = 4 * 1024 * 1024;

/// The error for a handle that names nothing under way. The package ends each thing it
/// starts once, so it was the tab holding it that closed.
fn ended(what: &str) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!("the tab that held the database closed, and {what} with it: start again"),
    )
}

/// The handles the write `op` puts.
fn handles_of(op: &JsValue) -> Vec<String> {
    let attachments = get(op, "attachments");
    let inserted = if attachments.is_object() {
        object_keys(&attachments)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| get(&attachments, &id.as_string()?).as_string())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    get(op, "attachment")
        .as_string()
        .into_iter()
        .chain(inserted)
        .collect()
}

impl Handles {
    fn prepared(&self, handle: &str) -> Result<&PreparedAttachment, Error> {
        self.prepared.get(handle).ok_or_else(|| {
            invalid(
                "the prepared attachment is not known: it was put or discarded already, or the \
                 tab that held the database closed; prepare it again",
            )
        })
    }

    /// Inserts a record with prepared attachments: `attachments` maps each id to a handle.
    pub(crate) fn insert(
        &self,
        tx: &mut Transaction<'_>,
        collection: &str,
        values: &BTreeMap<String, Value>,
        attachments: &JsValue,
    ) -> Result<String, Error> {
        let ids = object_keys(attachments)
            .map_err(|_| invalid("`attachments` must be an object of attachments by id"))?;
        let mut prepared = BTreeMap::new();
        for id in ids.iter() {
            let id = id.as_string().unwrap_or_default();
            let handle = string(attachments, &id)?;
            prepared.insert(id, self.prepared(&handle)?);
        }
        tx.insert_with_attachments(collection, values, &prepared)
    }

    /// Runs one write of an attachment: `putAttachment` (`{ key, id?, attachment }`, its
    /// result the id), `removeAttachment` (`{ key, id }`), or `resolveAttachment`
    /// (`{ key, id, attachment? | write? }`, with neither to remove it).
    pub(crate) fn run_op(
        &self,
        tx: &mut Transaction<'_>,
        kind: &str,
        collection: &str,
        op: &JsValue,
    ) -> Result<JsonValue, Error> {
        let key = string(op, "key")?;
        let handle = get(op, "attachment").as_string();
        if kind == "putAttachment" {
            let id = get(op, "id");
            let id = if id.is_undefined() {
                None
            } else {
                Some(string(op, "id")?)
            };
            let prepared = self.prepared(&handle.unwrap_or_default())?;
            return tx
                .put_attachment(collection, &key, id.as_deref(), prepared)
                .map(JsonValue::String);
        }
        let id = string(op, "id")?;
        if kind == "removeAttachment" {
            tx.remove_attachment(collection, &key, &id)?;
            return Ok(JsonValue::Null);
        }
        let write = get(op, "write");
        let resolution = if let Some(handle) = &handle {
            Resolution::Put(self.prepared(handle)?)
        } else if write.is_undefined() {
            Resolution::Remove
        } else {
            Resolution::Version(write_from_js(&write)?)
        };
        tx.resolve_attachment(collection, &key, &id, resolution)?;
        Ok(JsonValue::Null)
    }

    /// Forgets the prepared attachments that `ops`, now committed, put.
    pub(crate) fn forget_put(&mut self, ops: &[JsValue]) {
        for handle in ops.iter().flat_map(handles_of) {
            self.prepared.remove(&handle);
        }
    }
}

pub(crate) fn info_to_js(info: &AttachmentInfo) -> Object {
    let object = Object::new();
    set(&object, "id", &info.id.as_str().into());
    set(&object, "type", &info.media_type.as_str().into());
    set(&object, "size", &float(info.size).into());
    set(&object, "hash", &hex(&info.hash).into());
    object
}

fn attachment_to_js(attachment: &Attachment) -> JsValue {
    let object = info_to_js(&attachment.info);
    let state = match attachment.content {
        ContentState::Local => "local",
        ContentState::Uploading => "uploading",
        ContentState::Remote => "remote",
        ContentState::Unavailable(reason) => {
            set(&object, "reason", &reason.name().into());
            "unavailable"
        }
        _ => "unknown",
    };
    set(&object, "state", &state.into());
    object.into()
}

fn optional_info(info: Option<&AttachmentInfo>) -> JsValue {
    info.map_or(JsValue::UNDEFINED, |i| info_to_js(i).into())
}

impl WasmDatabase {
    /// The database and the handles, borrowed apart.
    fn with_handles(&mut self) -> Result<(&Database, &mut Handles), Error> {
        let db = self.inner.as_ref().ok_or_else(closed)?;
        Ok((db, &mut self.attachments))
    }
}

#[wasm_bindgen(js_class = Db)]
impl WasmDatabase {
    /// Starts preparing `size` bytes of content of media type `mediaType` for `collection`,
    /// under `handle`: `attachmentChunk` gives the bytes. `paddingMinimum` as
    /// `PrepareOptions::padding_minimum`.
    ///
    /// # Errors
    ///
    /// `invalidValue` if the content cannot be put in the collection; `storage`.
    #[wasm_bindgen(js_name = attachmentBegin)]
    pub fn attachment_begin(
        &mut self,
        handle: &str,
        collection: &str,
        media_type: &str,
        size: &JsValue,
        padding_minimum: &JsValue,
    ) -> JsResult<()> {
        (|| {
            let size = whole(size, "an attachment's `size`")?;
            let mut options = PrepareOptions::new();
            if !padding_minimum.is_undefined() {
                options = options.padding_minimum(whole(padding_minimum, "`paddingMinimum`")?);
            }
            let (db, handles) = self.with_handles()?;
            let preparer = db.begin_attachment(collection, media_type, size, options)?;
            if let Some(earlier) = handles.preparing.insert(handle.to_owned(), preparer) {
                earlier.discard(db)?;
            }
            Ok(())
        })()
        .map_err(|e: Error| js(&e))
    }

    /// Adds the next bytes of the content being prepared under `handle`.
    ///
    /// # Errors
    ///
    /// `invalidValue` for bytes past its size; `storage`, also for a handle that names nothing
    /// being prepared, and `storageFull`. The content is then no longer being prepared.
    #[wasm_bindgen(js_name = attachmentChunk)]
    pub fn attachment_chunk(&mut self, handle: &str, chunk: &Uint8Array) -> JsResult<()> {
        (|| {
            let (db, handles) = self.with_handles()?;
            let preparer = handles
                .preparing
                .get_mut(handle)
                .ok_or_else(|| ended("the attachment it prepared"))?;
            let bytes = zeroize::Zeroizing::new(chunk.to_vec());
            let written = preparer.write(db, &bytes);
            if written.is_err()
                && let Some(preparer) = handles.preparing.remove(handle)
            {
                // Best effort: what is left goes when the database opens next.
                let _ = preparer.discard(db);
            }
            written
        })()
        .map_err(|e| js(&e))
    }

    /// Ends the content being prepared under `handle`, which then names the prepared
    /// attachment: `{ type, size, hash }`.
    ///
    /// # Errors
    ///
    /// `invalidValue` if less than its size was given; `storage`, also for a handle that names
    /// nothing being prepared, and `storageFull`.
    #[wasm_bindgen(js_name = attachmentFinish)]
    pub fn attachment_finish(&mut self, handle: &str) -> JsResult<Object> {
        (|| {
            let (db, handles) = self.with_handles()?;
            let prepared = handles
                .preparing
                .remove(handle)
                .ok_or_else(|| ended("the attachment it prepared"))?
                .finish(db)?;
            let object = Object::new();
            set(&object, "type", &prepared.media_type().into());
            set(&object, "size", &float(prepared.size()).into());
            set(&object, "hash", &hex(prepared.hash()).into());
            handles.prepared.insert(handle.to_owned(), prepared);
            Ok(object)
        })()
        .map_err(|e| js(&e))
    }

    /// Removes what `handle` names, being prepared or prepared, and the content no committed
    /// write put. Does nothing for a handle that names neither.
    ///
    /// # Errors
    ///
    /// `storage`.
    #[wasm_bindgen(js_name = attachmentDiscard)]
    pub fn attachment_discard(&mut self, handle: &str) -> JsResult<()> {
        (|| {
            let (db, handles) = self.with_handles()?;
            if let Some(preparer) = handles.preparing.remove(handle) {
                preparer.discard(db)?;
            }
            if let Some(prepared) = handles.prepared.remove(handle) {
                db.discard_attachment(prepared)?;
            }
            Ok(())
        })()
        .map_err(|e| js(&e))
    }

    /// The attachments of record `key`: `[{ id, type, size, hash, state, reason? }]`.
    ///
    /// # Errors
    ///
    /// `notFound` if there is no such record; `invalidValue` if the collection does not turn
    /// attachments on; `storage`.
    pub fn attachments(&self, collection: &str, key: &str) -> JsResult<Array> {
        let attachments = self
            .db()
            .and_then(|db| db.attachments(collection, key))
            .map_err(|e| js(&e))?;
        Ok(attachments.iter().map(attachment_to_js).collect())
    }

    /// The open attachment conflicts of record `key`, by attachment id: `{ base, versions,
    /// provisional }`, each version `{ value, author, device, time, write }`.
    ///
    /// # Errors
    ///
    /// As `attachments`.
    #[wasm_bindgen(js_name = attachmentConflicts)]
    pub fn attachment_conflicts(&self, collection: &str, key: &str) -> JsResult<Object> {
        let conflicts = self
            .db()
            .and_then(|db| db.attachment_conflicts(collection, key))
            .map_err(|e| js(&e))?;
        let object = Object::new();
        for (id, conflict) in &conflicts {
            let item = Object::new();
            set(&item, "base", &optional_info(conflict.base.as_ref()));
            let versions: Array = conflict
                .versions
                .iter()
                .map(|version| {
                    let out = Object::new();
                    set(&out, "value", &optional_info(version.value.as_ref()));
                    set(&out, "author", &author_to_js(version.author.as_ref()));
                    set(&out, "device", &device_hex(&version.device).into());
                    set(&out, "time", &time_to_js(version.time));
                    set(&out, "write", &write_to_js(&version.write));
                    JsValue::from(out)
                })
                .collect();
            set(&item, "versions", &versions);
            set(
                &item,
                "provisional",
                &optional_info(conflict.provisional.as_ref()),
            );
            define(&object, id, &item);
        }
        Ok(object)
    }

    /// Opens the content of the attachment record `key` shows under `id`, to read under
    /// `handle` with `attachmentNext`: `{ type, size }`. Content that is not on
    /// the device is asked for from sync; `again` says that this read asked before
    /// (`ReadTry::Again`).
    ///
    /// # Errors
    ///
    /// `notFound`, `attachmentUnavailable`, `tampered`, `invalidValue`, `storage`.
    #[wasm_bindgen(js_name = attachmentOpen)]
    pub fn attachment_open(
        &mut self,
        handle: &str,
        collection: &str,
        key: &str,
        id: &str,
        again: bool,
    ) -> JsResult<Object> {
        (|| {
            let (db, handles) = self.with_handles()?;
            let read_try = if again {
                ReadTry::Again
            } else {
                ReadTry::First
            };
            let chunks = db.open_attachment(collection, key, id, read_try)?;
            let object = Object::new();
            set(&object, "type", &chunks.media_type().into());
            set(&object, "size", &float(chunks.size()).into());
            handles.reads.insert(handle.to_owned(), chunks);
            Ok(object)
        })()
        .map_err(|e: Error| js(&e))
    }

    /// The next bytes of the content read under `handle`, about `length` of them:
    /// `{ bytes, done }`. With `done`, the whole content was given and fits the attachment,
    /// and the read is over.
    ///
    /// # Errors
    ///
    /// As `AttachmentChunks::next_chunk`, after which the read is over; `storage` for a
    /// handle that names no read.
    #[wasm_bindgen(js_name = attachmentNext)]
    pub fn attachment_next(&mut self, handle: &str, length: u32) -> JsResult<Object> {
        (|| {
            let (db, handles) = self.with_handles()?;
            // Put back unless the read is over.
            let mut chunks = handles
                .reads
                .remove(handle)
                .ok_or_else(|| ended("this read of the attachment"))?;
            let length = usize::try_from(length).unwrap_or(usize::MAX).min(MAX_READ);
            // Room for all of it: a vector that grew would leave copies that are not wiped.
            let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(length + CHUNK));
            let mut done = false;
            while !done && bytes.len() < length {
                match chunks.next_chunk(db)? {
                    Some(chunk) => bytes.extend_from_slice(chunk),
                    None => done = true,
                }
            }
            if !done {
                handles.reads.insert(handle.to_owned(), chunks);
            }
            let object = Object::new();
            set(&object, "bytes", &Uint8Array::from(bytes.as_slice()));
            set(&object, "done", &done.into());
            Ok(object)
        })()
        .map_err(|e| js(&e))
    }

    /// Ends the read under `handle` before its end.
    #[wasm_bindgen(js_name = attachmentEnd)]
    pub fn attachment_end(&mut self, handle: &str) {
        self.attachments.reads.remove(handle);
    }

    /// Removes the device's copy of the content of an attachment the remote store holds;
    /// whether it removed any.
    ///
    /// # Errors
    ///
    /// `notFound`, `invalidValue`, `storage`.
    #[wasm_bindgen(js_name = attachmentRelease)]
    pub fn attachment_release(&self, collection: &str, key: &str, id: &str) -> JsResult<bool> {
        self.db()
            .and_then(|db| db.release_attachment(collection, key, id))
            .map_err(|e| js(&e))
    }
}
