//! The driver's transport, called inside the host's calls, and the encodings it hands to
//! JavaScript.

use std::cell::RefCell;
use std::rc::Rc;

use cairndb::Error;
use cairndb::sync::{Blob, BlobRequest, Transport};
use js_sys::{Function, Object, Uint8Array};
use wasm_bindgen::prelude::*;

use super::{id_number, set};
use crate::convert::get;
use crate::errors::{JsResult, invalid, js};

/// The driver's transport: its four functions, called inside the host's calls.
pub(super) struct JsTransport {
    target: JsValue,
    connect: Function,
    close: Function,
    send: Function,
    blob: Function,
    /// The blob requests whose function threw: the class answers them as failed after the
    /// host's call, so the host does not wait for ever.
    failed: Rc<RefCell<Vec<u64>>>,
}

impl JsTransport {
    pub(super) fn new(value: &JsValue, failed: Rc<RefCell<Vec<u64>>>) -> JsResult<Self> {
        let function = |name: &str| -> JsResult<Function> {
            get(value, name).dyn_into().map_err(|_| {
                js(&invalid(format!(
                    "the transport must have the function `{name}`"
                )))
            })
        };
        Ok(Self {
            target: value.clone(),
            connect: function("connect")?,
            close: function("close")?,
            send: function("send")?,
            blob: function("blob")?,
            failed,
        })
    }

    /// Calls `function`; whether it returned without throwing. The driver's functions only
    /// start work and do not throw; one that throws is a bug in the driver: the host learns of
    /// a connection's failure from `closed`, and a blob request's from the class.
    fn call(&self, function: &Function, argument: Option<&JsValue>) -> bool {
        match argument {
            Some(argument) => function.call1(&self.target, argument),
            None => function.call0(&self.target),
        }
        .is_ok()
    }
}

impl Transport for JsTransport {
    fn connect(&mut self) {
        let _ = self.call(&self.connect, None);
    }

    fn close(&mut self) {
        let _ = self.call(&self.close, None);
    }

    fn send(&mut self, message: Vec<u8>) {
        let _ = self.call(
            &self.send,
            Some(&Uint8Array::from(message.as_slice()).into()),
        );
    }

    /// The request as `{ id, token, syncId, address, method, bytes?, snapshot?, size? }`: the
    /// session token in unpadded base64url, as the `Authorization` header takes it (the one
    /// secret the transport must see), the ids in hex, `method` `PUT`, `GET` or `DELETE`.
    fn blob(&mut self, request: BlobRequest) {
        let object = Object::new();
        set(&object, "id", &JsValue::from_f64(id_number(request.id)));
        set(
            &object,
            "token",
            &base64url(request.token.as_bytes()).into(),
        );
        set(&object, "syncId", &hex(&request.sync_id).into());
        set(&object, "address", &hex(&request.address).into());
        match &request.blob {
            Blob::Put { bytes, snapshot } => {
                set(&object, "method", &"PUT".into());
                set(&object, "bytes", &Uint8Array::from(bytes.as_slice()).into());
                set(&object, "snapshot", &JsValue::from_bool(*snapshot));
            }
            Blob::Get { size } => {
                set(&object, "method", &"GET".into());
                set(&object, "size", &JsValue::from_f64(id_number(*size)));
            }
            Blob::Delete => set(&object, "method", &"DELETE".into()),
            // Attachment content: this build has no attachments, so the host never asks.
            Blob::Head | Blob::PutPart { .. } | Blob::GetPart { .. } => {
                self.failed.borrow_mut().push(request.id);
                return;
            }
        }
        if !self.call(&self.blob, Some(&object.into())) {
            self.failed.borrow_mut().push(request.id);
        }
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A device's fingerprint from 64 hex digits.
pub(super) fn fingerprint(text: &str) -> Result<[u8; 32], Error> {
    let bad = || {
        invalid(format!(
            "a device's fingerprint is 64 hex digits; got {text:?}"
        ))
    };
    if text.len() != 64 || !text.is_ascii() {
        return Err(bad());
    }
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

/// Unpadded base64url (RFC 4648 section 5).
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}
