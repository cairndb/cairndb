//! Attachments in the default build, which has none: every write of one is refused.

use std::collections::BTreeMap;

use cairndb::{Error, ErrorKind, Transaction, Value};
use serde_json::Value as JsonValue;
use wasm_bindgen::JsValue;

/// The attachments under way: none.
#[derive(Default)]
pub(crate) struct Handles {}

fn not_here() -> Error {
    Error::new(
        ErrorKind::NotSupported,
        "this database was opened without attachments: give `attachments` from \
         `cairndb/attachments` to createDatabase",
    )
}

#[allow(
    clippy::unused_self,
    reason = "the same calls as the encryption build's `attachments` module"
)]
impl Handles {
    pub(crate) fn insert(
        &self,
        _tx: &mut Transaction<'_>,
        _collection: &str,
        _values: &BTreeMap<String, Value>,
        _attachments: &JsValue,
    ) -> Result<String, Error> {
        Err(not_here())
    }

    pub(crate) fn run_op(
        &self,
        _tx: &mut Transaction<'_>,
        _kind: &str,
        _collection: &str,
        _op: &JsValue,
    ) -> Result<JsonValue, Error> {
        Err(not_here())
    }

    pub(crate) fn forget_put(&mut self, _ops: &[JsValue]) {}
}
