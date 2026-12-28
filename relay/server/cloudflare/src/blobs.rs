//! The relay's part of the requests for blobs, and of moving attachments to R2.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cairndb_crypto::RandomSource;
use cairndb_relay::web::{byte_range, content_range, lower_hexadecimal, session_token};
use cairndb_relay::{BlobBytes, BlobUpload, Deleted};
use cairndb_sync::protocol::ErrorCode;
use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::{PlatformRandom, RelayObject, refuse};

/// Which blob a request is about, and who asks.
#[wasm_bindgen]
pub struct BlobKey {
    token: [u8; 32],
    sync_id: [u8; 16],
    address: [u8; 32],
}

#[wasm_bindgen]
#[allow(
    clippy::needless_pass_by_value,
    reason = "a text that may be missing crosses from JavaScript owned"
)]
impl BlobKey {
    /// From the two parts of the request's path and its `Authorization` header.
    ///
    /// # Errors
    ///
    /// The number of the error it is refused with, as for all here.
    #[wasm_bindgen(constructor)]
    pub fn new(
        sync_id: &str,
        address: &str,
        authorization: Option<String>,
    ) -> Result<BlobKey, JsValue> {
        let malformed = || refuse(ErrorCode::Malformed);
        let sync_id = lower_hexadecimal(sync_id).ok_or_else(malformed)?;
        let address = lower_hexadecimal(address).ok_or_else(malformed)?;
        let token = authorization
            .as_deref()
            .and_then(session_token)
            .ok_or_else(|| refuse(ErrorCode::Unauthenticated))?;
        Ok(Self {
            token,
            sync_id,
            address,
        })
    }

    /// The token, to count its transfers by.
    #[must_use]
    pub fn token(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.token)
    }
}

/// `[start, length, size]` of an upload, from its `Content-Range`, or from its length alone.
///
/// # Errors
///
/// The number of the error it is refused with.
#[wasm_bindgen]
pub fn upload_range(range: Option<String>, length: Option<String>) -> Result<Vec<f64>, JsValue> {
    let range = match range {
        Some(range) => content_range(&range),
        None => length
            .and_then(|length| length.parse().ok())
            .map(|length| (0, length, length)),
    };
    let (start, length, size) = range.ok_or_else(|| refuse(ErrorCode::Malformed))?;
    Ok(vec![start as f64, length as f64, size as f64])
}

/// `[start]` or `[start, end]` of a download, from its `Range`.
///
/// # Errors
///
/// The number of the error it is refused with.
#[wasm_bindgen]
pub fn download_range(range: Option<String>) -> Result<Vec<f64>, JsValue> {
    let Some(range) = range else {
        return Ok(vec![0.0]);
    };
    let (start, end) = byte_range(&range).ok_or_else(|| refuse(ErrorCode::Malformed))?;
    Ok([Some(start), end]
        .into_iter()
        .flatten()
        .map(|at| at as f64)
        .collect())
}

#[wasm_bindgen]
impl RelayObject {
    /// Checks an upload's part before its bytes: the blob's size when it is already whole.
    ///
    /// # Errors
    ///
    /// The number of the error it is refused with, as for all that follow.
    pub fn start_upload(
        &mut self,
        key: &BlobKey,
        offset: f64,
        size: f64,
        now: f64,
    ) -> Result<Option<f64>, JsValue> {
        let part = (offset as u64, size as u64);
        self.relay
            .start_blob_upload(
                &key.token,
                None,
                &key.sync_id,
                &key.address,
                part,
                now as u64,
            )
            .map(|whole| whole.map(|size| size as f64))
            .map_err(refuse)
    }

    /// Stores bytes of a blob: how many are stored now.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn put_blob(
        &mut self,
        key: &BlobKey,
        offset: f64,
        size: f64,
        bytes: &[u8],
        snapshot: bool,
        now: f64,
    ) -> Result<f64, JsValue> {
        let upload = BlobUpload {
            offset: offset as u64,
            size: size as u64,
            bytes,
            snapshot,
        };
        self.relay
            .put_blob(
                &key.token,
                None,
                &key.sync_id,
                &key.address,
                upload,
                now as u64,
            )
            .map(|stored| stored as f64)
            .map_err(refuse)
    }

    /// `[stored, size]` of a blob, or nothing.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn blob_length(&mut self, key: &BlobKey, now: f64) -> Result<Option<Vec<f64>>, JsValue> {
        self.relay
            .blob_length(&key.token, None, &key.sync_id, &key.address, now as u64)
            .map(|found| found.map(|(stored, size)| vec![stored as f64, size as f64]))
            .map_err(refuse)
    }

    /// `[size, bytes]`, or `[size, object, start, length]` for bytes in R2.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn get_blob(
        &mut self,
        key: &BlobKey,
        start: f64,
        end: Option<f64>,
        now: f64,
    ) -> Result<Array, JsValue> {
        let range = (start as u64, end.map(|end| end as u64));
        let (found, size) = self
            .relay
            .find_blob_bytes(
                &key.token,
                None,
                &key.sync_id,
                &key.address,
                range,
                now as u64,
            )
            .map_err(refuse)?;
        let size = JsValue::from_f64(size as f64);
        Ok(match found {
            BlobBytes::Stored(bytes) => Array::of2(&size, &Uint8Array::from(&bytes[..])),
            BlobBytes::InObject {
                object,
                start,
                length,
            } => Array::of4(
                &size,
                &JsValue::from_str(&object),
                &JsValue::from_f64(start as f64),
                &JsValue::from_f64(length as f64),
            ),
        })
    }

    /// Whether the blob is gone at once, not only marked.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn delete_blob(&mut self, key: &BlobKey, now: f64) -> Result<bool, JsValue> {
        self.relay
            .delete_blob(&key.token, None, &key.sync_id, &key.address, now as u64)
            .map(|deleted| deleted == Deleted::Gone)
            .map_err(refuse)
    }

    /// `[object, size, blob]` of the next attachment to move to R2, or nothing; `blob` names it.
    ///
    /// # Errors
    ///
    /// The number of the store's error, as for all about moves.
    pub fn start_move(&mut self) -> Result<Option<Array>, JsValue> {
        let mut id = [0; 8];
        PlatformRandom
            .fill_random(&mut id)
            .map_err(|()| refuse(ErrorCode::Internal))?;
        // After the last one tried, so that one that fails does not hold up the rest.
        let next = self.relay.start_blob_move(self.tried.as_ref(), id);
        self.moving = next.map_err(refuse)?;
        self.tried.clone_from(&self.moving);
        Ok(self.moving.as_ref().map(|blob| {
            Array::of3(
                &JsValue::from_str(&blob.object),
                &JsValue::from_f64(blob.size as f64),
                &JsValue::from_str(
                    &URL_SAFE_NO_PAD.encode([&blob.sync_id[..], &blob.address].concat()),
                ),
            )
        }))
    }

    /// Bytes of the attachment being moved, from `start`.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn read_move(&self, start: f64) -> Result<Vec<u8>, JsValue> {
        let blob = self
            .moving
            .as_ref()
            .ok_or_else(|| refuse(ErrorCode::Internal))?;
        self.relay
            .read_blob_move(blob, start as u64)
            .map_err(refuse)
    }

    /// R2 holds the attachment being moved.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn finish_move(&mut self) -> Result<bool, JsValue> {
        let blob = self
            .moving
            .take()
            .ok_or_else(|| refuse(ErrorCode::Internal))?;
        self.relay.finish_blob_move(&blob).map_err(refuse)
    }

    /// Removes some of the bytes that R2 holds now: whether more are left.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn remove_moved_bytes(&mut self) -> Result<bool, JsValue> {
        self.relay.remove_moved_bytes().map_err(refuse)
    }

    /// The next object to delete from R2 after `after`.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn object_to_delete(&self, after: &str) -> Result<Option<String>, JsValue> {
        self.relay.object_to_delete(after).map_err(refuse)
    }

    /// R2 deleted `object`.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn object_deleted(&mut self, object: &str) -> Result<(), JsValue> {
        self.relay.object_deleted(object).map_err(refuse)
    }
}
