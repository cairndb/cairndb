//! The vectors of an attachment's stream (`spec/encryption.md` section 10): `attachment-001` and
//! `attachment-002` made, and `attachment-003` opened as made and after changes to refuse.

#![allow(
    clippy::cast_possible_truncation,
    reason = "the vectors' lengths are small"
)]

mod support;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::RefCell;

use cairndb_crypto::{
    DEFAULT_PADDING_MINIMUM, Key, STREAM_CHUNK_LENGTH, STREAM_HEADER_LENGTH, decrypt_stream,
    encrypt_stream,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use support::Fixed;

const SEALED_CHUNK: usize = STREAM_CHUNK_LENGTH + 16;

fn vector(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn content(vector: &Value) -> Vec<u8> {
    let length = vector["content"]["length"].as_u64().unwrap();
    (0..length).map(|i| (i % 251) as u8).collect()
}

/// Makes the vector's stream and checks it; returns it.
fn made(vector: &Value) -> Vec<u8> {
    let key = Key::from_bytes(hex(&vector["attachmentKey"]).try_into().unwrap());
    let random = Fixed(RefCell::new(hex(&vector["noncePrefix"])));
    let content = content(vector);
    assert_eq!(
        Sha256::digest(&content).to_vec(),
        hex(&vector["contentHash"])
    );
    let stream = encrypt_stream(&key, &content, DEFAULT_PADDING_MINIMUM, &random).unwrap();
    assert_eq!(stream[..STREAM_HEADER_LENGTH], hex(&vector["header"]));
    assert_eq!(
        stream.len() as u64,
        vector["ciphertextLength"].as_u64().unwrap()
    );
    assert_eq!(Sha256::digest(&stream).to_vec(), hex(&vector["address"]));
    let chunks = vector["chunks"].as_u64().unwrap() as usize;
    let tags = vector["tags"].as_array().unwrap();
    assert_eq!(tags.len(), chunks);
    for (i, tag) in tags.iter().enumerate() {
        let end = (STREAM_HEADER_LENGTH + (i + 1) * SEALED_CHUNK).min(stream.len());
        assert_eq!(stream[end - 16..end], hex(tag), "tag {i}");
    }
    if let Some(ciphertext) = vector.get("ciphertext") {
        assert_eq!(stream, hex(ciphertext));
    }
    assert_eq!(decrypt_stream(&key, &stream).unwrap(), content);
    stream
}

#[test]
fn attachment_001() {
    made(&vector(include_str!(
        "../../../spec/vectors/encryption/attachment-001.json"
    )));
}

#[test]
fn attachment_002() {
    made(&vector(include_str!(
        "../../../spec/vectors/encryption/attachment-002.json"
    )));
}

#[test]
fn attachment_003() {
    let base = vector(include_str!(
        "../../../spec/vectors/encryption/attachment-002.json"
    ));
    let stream = made(&base);
    let key = Key::from_bytes(hex(&base["attachmentKey"]).try_into().unwrap());
    let opens = vector(include_str!(
        "../../../spec/vectors/encryption/attachment-003.json"
    ));
    let cases = opens["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 7);
    for case in cases {
        let note = case["note"].as_str().unwrap();
        let edit = &case["edit"];
        let mut bytes = stream.clone();
        let chunk = |i: usize| {
            let start = STREAM_HEADER_LENGTH + i * SEALED_CHUNK;
            start..(start + SEALED_CHUNK).min(stream.len())
        };
        if edit.get("dropLastChunk").is_some() {
            bytes.truncate(chunk(2).start);
        }
        if let Some(swap) = edit.get("swapChunks") {
            let (a, b) = (
                swap[0].as_u64().unwrap() as usize,
                swap[1].as_u64().unwrap() as usize,
            );
            let (first, second) = (stream[chunk(a)].to_vec(), stream[chunk(b)].to_vec());
            bytes[chunk(a)].copy_from_slice(&second);
            bytes[chunk(b)].copy_from_slice(&first);
        }
        if edit.get("repeatLastChunk").is_some() {
            bytes.extend_from_slice(&stream[chunk(2)]);
        }
        if let Some(flips) = edit.get("flip") {
            for at in flips.as_array().unwrap() {
                bytes[at.as_u64().unwrap() as usize] ^= 1;
            }
        }
        let hash = edit
            .get("contentHash")
            .map_or_else(|| hex(&base["contentHash"]), hex);
        let size = edit
            .get("size")
            .map_or(base["content"]["length"].as_u64().unwrap(), |s| {
                s.as_u64().unwrap()
            });
        // The metadata's checks are the caller's, as an attachment's reader makes them.
        let outcome = decrypt_stream(&key, &bytes).and_then(|content| {
            if content.len() as u64 != size || Sha256::digest(&content).to_vec() != hash {
                Err(cairndb_crypto::Error::Length)
            } else {
                Ok(content)
            }
        });
        if let Some(length) = case["expect"].get("contentLength") {
            assert_eq!(
                outcome.unwrap().len() as u64,
                length.as_u64().unwrap(),
                "{note}"
            );
        } else {
            assert_eq!(case["expect"]["error"], "tampered", "{note}");
            assert!(outcome.is_err(), "{note}");
        }
    }
}
