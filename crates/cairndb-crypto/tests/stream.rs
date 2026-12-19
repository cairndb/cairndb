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
    DEFAULT_PADDING_MINIMUM, Key, STREAM_CHUNK_LENGTH, STREAM_HEADER_LENGTH, StreamOpener,
    StreamSealer, StreamSize, decrypt_stream, encrypt_stream,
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
        // The reader's opener makes the metadata's checks itself, and agrees with
        // `decrypt_stream` plus the caller's checks.
        let checked: [u8; 32] = hash.clone().try_into().unwrap();
        let read = (bytes.len() >= STREAM_HEADER_LENGTH)
            .then(|| {
                StreamOpener::new(
                    &key,
                    &bytes[..STREAM_HEADER_LENGTH],
                    bytes.len() as u64,
                    size,
                    &checked,
                )
                .ok()
            })
            .flatten()
            .map(|mut opener| open_all(&mut opener, &bytes));
        let read_ok = matches!(&read, Some((_, None)));
        if let Some((_, Some(error))) = &read {
            assert_eq!(error.name(), "tampered", "{note}");
        }
        let outcome = decrypt_stream(&key, &bytes).and_then(|content| {
            if content.len() as u64 != size || Sha256::digest(&content).to_vec() != hash {
                Err(cairndb_crypto::Error::Length)
            } else {
                Ok(content)
            }
        });
        assert_eq!(read_ok, outcome.is_ok(), "{note}");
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

/// The streamed sealer, given the content in pieces of any size, makes the vector's bytes; the
/// streamed opener, given them a chunk at a time, gives the content back, the last chunk's only
/// once the hash matches.
#[test]
fn streamed_sealing_and_opening_match_the_vectors() {
    for text in [
        include_str!("../../../spec/vectors/encryption/attachment-001.json"),
        include_str!("../../../spec/vectors/encryption/attachment-002.json"),
    ] {
        let vector = vector(text);
        let stream = made(&vector);
        let key = Key::from_bytes(hex(&vector["attachmentKey"]).try_into().unwrap());
        let content = content(&vector);
        let size = content.len() as u64;
        for piece in [1, 7, 4_096, STREAM_CHUNK_LENGTH, STREAM_CHUNK_LENGTH + 3] {
            let random = Fixed(RefCell::new(hex(&vector["noncePrefix"])));
            let lengths = StreamSize::new(size, DEFAULT_PADDING_MINIMUM).unwrap();
            assert_eq!(lengths.stream_length(), stream.len() as u64);
            let mut sealer = StreamSealer::new(&key, lengths, &random).unwrap();
            let mut out = sealer.header().to_vec();
            for part in content.chunks(piece) {
                sealer.update(part, &mut out).unwrap();
            }
            sealer.finish(&mut out).unwrap();
            assert_eq!(out, stream, "pieces of {piece}");
        }

        let hash: [u8; 32] = Sha256::digest(&content).into();
        let (header, mut body) = stream.split_at(STREAM_HEADER_LENGTH);
        let mut opener = StreamOpener::new(&key, header, stream.len() as u64, size, &hash).unwrap();
        let mut given = Vec::new();
        while opener.next_chunk_length() > 0 {
            let (chunk, rest) = body.split_at(opener.next_chunk_length());
            opener.open(&mut chunk.to_vec(), &mut given).unwrap();
            body = rest;
        }
        assert_eq!(body, &[] as &[u8]);
        assert_eq!(opener.content_length(), Some(size));
        assert_eq!(given, content);
    }
}

/// Ending a stream a chunk at a time appends at most one sealed chunk per call, even when
/// the padding is many chunks, and gives the same stream as `finish`.
#[test]
fn finishing_a_chunk_at_a_time_holds_at_most_one_chunk() {
    let key = Key::from_bytes([7; 32]);
    let random = || Fixed(RefCell::new(vec![1; 19]));
    // A few bytes padded to 1 MiB: 16 chunks, all but the first of padding only.
    let content = b"a few bytes";
    let size = StreamSize::new(content.len() as u64, 1 << 20).unwrap();
    let mut whole = StreamSealer::new(&key, size, &random()).unwrap();
    let mut expected = whole.header().to_vec();
    whole.update(content, &mut expected).unwrap();
    whole.finish(&mut expected).unwrap();
    assert_eq!(expected.len() as u64, size.stream_length());

    let mut sealer = StreamSealer::new(&key, size, &random()).unwrap();
    let mut stream = sealer.header().to_vec();
    sealer.update(content, &mut stream).unwrap();
    let mut out = Vec::new();
    let mut calls = 0;
    loop {
        let last = sealer.finish_chunk(&mut out).unwrap();
        assert!(
            out.len() <= SEALED_CHUNK,
            "call {calls} held {} bytes",
            out.len()
        );
        stream.append(&mut out);
        calls += 1;
        if last {
            break;
        }
    }
    assert_eq!(calls, 16);
    assert!(sealer.finish_chunk(&mut out).unwrap());
    assert_eq!(out, b"");
    assert_eq!(stream, expected);
}

/// A size no stream can hold is refused before anything is sealed; a sealer refuses content
/// of another length than its size.
#[test]
fn a_sealer_refuses_content_of_another_size() {
    assert_eq!(
        StreamSize::new(u64::MAX - 3, DEFAULT_PADDING_MINIMUM),
        Err(cairndb_crypto::Error::ContentSize)
    );
    assert_eq!(
        StreamSize::new(1 << 50, DEFAULT_PADDING_MINIMUM),
        Err(cairndb_crypto::Error::ContentSize)
    );
    let key = Key::from_bytes([7; 32]);
    let random = || Fixed(RefCell::new(vec![1; 19]));
    let size = StreamSize::new(3, DEFAULT_PADDING_MINIMUM).unwrap();
    let mut more = StreamSealer::new(&key, size, &random()).unwrap();
    let mut out = Vec::new();
    assert_eq!(
        more.update(b"four", &mut out),
        Err(cairndb_crypto::Error::ContentSize)
    );
    let mut less = StreamSealer::new(&key, size, &random()).unwrap();
    less.update(b"tw", &mut out).unwrap();
    assert_eq!(
        less.finish(&mut out),
        Err(cairndb_crypto::Error::ContentSize)
    );
}

/// Opens `stream` a chunk at a time with `opener`; returns the content given and the first
/// error.
fn open_all(opener: &mut StreamOpener, stream: &[u8]) -> (Vec<u8>, Option<cairndb_crypto::Error>) {
    let mut body = &stream[STREAM_HEADER_LENGTH..];
    let mut given = Vec::new();
    while opener.next_chunk_length() > 0 {
        let take = opener.next_chunk_length().min(body.len());
        let (chunk, rest) = body.split_at(take);
        if let Err(error) = opener.open(&mut chunk.to_vec(), &mut given) {
            return (given, Some(error));
        }
        body = rest;
    }
    (given, None)
}

/// An opener refuses another key, a chunk changed, a chunk of the wrong length, another size
/// or hash, and gives nothing after an error: never the last chunk's content of a content whose
/// hash does not match.
#[test]
fn an_opener_refuses_what_does_not_open() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/attachment-002.json"
    ));
    let stream = made(&vector);
    let content = content(&vector);
    let key = Key::from_bytes(hex(&vector["attachmentKey"]).try_into().unwrap());
    let header = &stream[..STREAM_HEADER_LENGTH];
    let length = stream.len() as u64;
    let size = content.len() as u64;
    let hash: [u8; 32] = Sha256::digest(&content).into();
    let opener = |length: u64, size: u64, hash: &[u8; 32]| {
        StreamOpener::new(&key, header, length, size, hash).unwrap()
    };
    assert_eq!(
        StreamOpener::new(&Key::from_bytes([9; 32]), header, length, size, &hash).err(),
        Some(cairndb_crypto::Error::Commitment)
    );

    let mut changed = stream.clone();
    changed[STREAM_HEADER_LENGTH + 100] ^= 1;
    let mut first = opener(length, size, &hash);
    let (given, error) = open_all(&mut first, &changed);
    assert_eq!((given.len(), error), (0, Some(cairndb_crypto::Error::Tag)));
    assert_eq!(first.next_chunk_length(), 0);

    let mut short = opener(length, size, &hash);
    assert_eq!(
        short.open(&mut [0; 10], &mut Vec::new()),
        Err(cairndb_crypto::Error::Length)
    );
    // A length one past the real one moves where the last chunk ends.
    let (_, error) = open_all(&mut opener(length + 1, size, &hash), &stream);
    assert!(error.is_some());
    let (given, error) = open_all(&mut opener(length, size + 1, &hash), &stream);
    assert_eq!(
        (given.len(), error),
        (0, Some(cairndb_crypto::Error::Length))
    );

    let mut other = hash;
    other[0] ^= 1;
    let (given, error) = open_all(&mut opener(length, size, &other), &stream);
    assert_eq!(error, Some(cairndb_crypto::Error::ContentHash));
    assert!(given.len() < content.len());
    assert_eq!(given[..], content[..given.len()]);
}

/// When the content ends before the last chunk (chunks of padding only follow), the opener
/// holds back the chunk where it ends until the last chunk has opened and the hash matches.
#[test]
fn an_opener_holds_back_the_end_of_content_followed_by_padding_only() {
    let key = Key::from_bytes([5; 32]);
    for (size, minimum) in [(100u64, 1 << 20), (70_000, 1 << 20)] {
        let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8 + 1).collect();
        let random = Fixed(RefCell::new(vec![2; 19]));
        let stream = encrypt_stream(&key, &content, minimum, &random).unwrap();
        let header = &stream[..STREAM_HEADER_LENGTH];
        let hash: [u8; 32] = Sha256::digest(&content).into();
        let length = stream.len() as u64;
        let mut right = StreamOpener::new(&key, header, length, size, &hash).unwrap();
        assert_eq!(open_all(&mut right, &stream), (content.clone(), None));
        let mut other = hash;
        other[0] ^= 1;
        let mut wrong = StreamOpener::new(&key, header, length, size, &other).unwrap();
        let (given, error) = open_all(&mut wrong, &stream);
        assert_eq!(error, Some(cairndb_crypto::Error::ContentHash));
        assert!(given.len() < content.len(), "{size}: {} given", given.len());
    }
}

/// A stream cut after any chunk opens chunk by chunk without error; only `finish` tells it
/// from a whole one.
#[test]
fn finish_refuses_a_stream_cut_after_any_chunk() {
    let key = Key::from_bytes([9; 32]);
    let content: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let random = Fixed(RefCell::new(vec![3; 19]));
    let stream = encrypt_stream(&key, &content, DEFAULT_PADDING_MINIMUM, &random).unwrap();
    let header = &stream[..STREAM_HEADER_LENGTH];
    let hash: [u8; 32] = Sha256::digest(&content).into();
    let length = stream.len() as u64;
    let chunks = (stream.len() - STREAM_HEADER_LENGTH).div_ceil(65_536 + 16);
    for cut in 0..=chunks {
        let mut opener =
            StreamOpener::new(&key, header, length, content.len() as u64, &hash).unwrap();
        let mut body = &stream[STREAM_HEADER_LENGTH..];
        let mut given = Vec::new();
        for _ in 0..cut {
            let (chunk, rest) = body.split_at(opener.next_chunk_length());
            opener.open(&mut chunk.to_vec(), &mut given).unwrap();
            body = rest;
        }
        let whole = opener.finish();
        if cut == chunks {
            assert_eq!(whole, Ok(()));
            assert_eq!(given, content);
        } else {
            assert_eq!(whole, Err(cairndb_crypto::Error::Length), "cut after {cut}");
        }
    }
    // After an error, too.
    let mut opener = StreamOpener::new(&key, header, length, content.len() as u64, &hash).unwrap();
    let mut bad = stream[STREAM_HEADER_LENGTH..][..opener.next_chunk_length()].to_vec();
    bad[0] ^= 1;
    assert!(opener.open(&mut bad, &mut Vec::new()).is_err());
    assert_eq!(opener.finish(), Err(cairndb_crypto::Error::Length));
}
