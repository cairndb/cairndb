//! Errors as JavaScript gets them, and the list of the core's error names.

use cairndb::{Error, ErrorKind};
use js_sys::{Array, Object};
use wasm_bindgen::prelude::*;

use crate::convert::{error_to_js, set};

pub(crate) type JsResult<T> = Result<T, JsValue>;

pub(crate) fn js(error: &Error) -> JsValue {
    error_to_js(error)
}

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}

pub(crate) fn invalid_query(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidQuery, message)
}

/// Every error name of the core, with its hint and docs anchor (`spec/data-model.md` section
/// 10): `[{ code, hint, docsAnchor }]`, in the order of [`ErrorKind::ALL`]. The package's
/// `src/error-kinds.ts` is written from it when the wasm file is built.
#[wasm_bindgen(js_name = errorKinds)]
#[must_use]
pub fn error_kinds() -> Array {
    ErrorKind::ALL
        .iter()
        .map(|kind| {
            let object = Object::new();
            set(&object, "code", &JsValue::from_str(kind.name()));
            set(&object, "hint", &JsValue::from_str(kind.hint()));
            set(
                &object,
                "docsAnchor",
                &JsValue::from_str(&kind.docs_anchor()),
            );
            JsValue::from(object)
        })
        .collect()
}
