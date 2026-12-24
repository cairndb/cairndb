//! The driver's transport, called inside the host's calls, and the encodings it hands to
//! JavaScript.

use std::cell::RefCell;
use std::rc::Rc;

use cairndb::Error;
use cairndb::sync::{Blob, BlobAnswer, BlobRequest, Transport};
use cairndb_sync::protocol::{Body, ErrorCode, Message};
use js_sys::{Function, Object, Uint8Array};
use wasm_bindgen::prelude::*;

use super::{id_number, set};
use crate::convert::{get, hex, whole};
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

    /// The request as `{ id, token, syncId, address, kind, bytes?, snapshot?, size?, offset?,
    /// length? }`: the session token in unpadded base64url, as the `Authorization` header takes
    /// it (the one secret the transport must see), the ids in hex, and `kind` `put`, `get`,
    /// `delete`, `head`, `putPart` or `getPart`, with the fields of [`Blob`]'s of that name.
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
                set(&object, "kind", &"put".into());
                set(&object, "bytes", &Uint8Array::from(bytes.as_slice()).into());
                set(&object, "snapshot", &JsValue::from_bool(*snapshot));
            }
            Blob::Get { size } => {
                set(&object, "kind", &"get".into());
                set(&object, "size", &JsValue::from_f64(id_number(*size)));
            }
            Blob::Delete => set(&object, "kind", &"delete".into()),
            Blob::Head => set(&object, "kind", &"head".into()),
            Blob::PutPart {
                offset,
                size,
                bytes,
            } => {
                set(&object, "kind", &"putPart".into());
                set(&object, "offset", &JsValue::from_f64(id_number(*offset)));
                set(&object, "size", &JsValue::from_f64(id_number(*size)));
                set(&object, "bytes", &Uint8Array::from(bytes.as_slice()).into());
            }
            Blob::GetPart {
                offset,
                length,
                size,
            } => {
                set(&object, "kind", &"getPart".into());
                set(&object, "size", &JsValue::from_f64(id_number(*size)));
                set(&object, "offset", &JsValue::from_f64(id_number(*offset)));
                set(&object, "length", &JsValue::from_f64(id_number(*length)));
            }
        }
        if !self.call(&self.blob, Some(&object.into())) {
            self.failed.borrow_mut().push(request.id);
        }
    }
}

/// A blob request's outcome from the driver: `{ ok: true, bytes?, size?, stored?, marked? }`, or
/// `{ ok: false }` when the request did not reach the relay, with `refusal`, the body of the
/// relay's answer, when it refused it, and `missing` for a `HEAD` the relay answered 404.
pub(super) fn blob_answer(answer: &JsValue) -> BlobAnswer {
    let bytes = |name: &str| get(answer, name).dyn_into::<Uint8Array>().ok();
    let number = |name: &str| whole(&get(answer, name), name).ok();
    if get(answer, "ok").as_bool() != Some(true) {
        if get(answer, "missing").as_bool() == Some(true) {
            return BlobAnswer::Refused(ErrorCode::BlobNotFound);
        }
        if get(answer, "brokenOff").as_bool() == Some(true) {
            return BlobAnswer::BrokenOff;
        }
        return bytes("refusal")
            .and_then(|body| refusal(&body.to_vec()))
            .map_or(BlobAnswer::Failed, BlobAnswer::Refused);
    }
    if get(answer, "marked").as_bool() == Some(true) {
        return BlobAnswer::Marked;
    }
    match (bytes("bytes"), number("stored"), number("size")) {
        (Some(bytes), _, Some(size)) => BlobAnswer::Part {
            bytes: bytes.to_vec(),
            size,
            out_of_time: get(answer, "outOfTime").as_bool() == Some(true),
        },
        (Some(bytes), _, None) => BlobAnswer::Bytes(bytes.to_vec()),
        (None, Some(stored), Some(size)) => BlobAnswer::Length { stored, size },
        (None, Some(stored), None) => BlobAnswer::Stored(stored),
        (None, None, _) => BlobAnswer::Done,
    }
}

/// The code of the `error` message in the body of a refused request (`spec/sync.md` section
/// 4.1), if it is one this version knows.
fn refusal(body: &[u8]) -> Option<ErrorCode> {
    match Message::decode(body).ok()?.body {
        Body::Error { code, .. } => ErrorCode::from_code(code),
        _ => None,
    }
}

/// A device's fingerprint from 64 hex digits.
pub(super) fn fingerprint(text: &str) -> Result<[u8; 32], Error> {
    hex_bytes(text, "a device's fingerprint")
}

/// `N` bytes from the hex digits of `what`.
pub(super) fn hex_bytes<const N: usize>(text: &str, what: &str) -> Result<[u8; N], Error> {
    let bad = || invalid(format!("{what} is {} hex digits; got {text:?}", N * 2));
    if text.len() != N * 2 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let mut out = [0; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

/// Unpadded base64url (RFC 4648 section 5).
pub(super) fn base64url(bytes: &[u8]) -> String {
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
