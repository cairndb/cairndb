//! The message vectors of `spec/vectors/sync/`: `message-001` to `message-005` (kind
//! `messages`: each message's value and its encoding, byte for byte, both ways) and
//! `message-006` (kind `invalidMessages`: encodings refused as `malformed`).

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use serde_json::Value;

use super::{Body, MAX_GRANT_HASHES, Message};
use crate::cbor::Item;
use crate::error::Error;
use crate::testing::hex;

const MESSAGES: [&str; 5] = [
    include_str!("../../../../../spec/vectors/sync/message-001.json"),
    include_str!("../../../../../spec/vectors/sync/message-002.json"),
    include_str!("../../../../../spec/vectors/sync/message-003.json"),
    include_str!("../../../../../spec/vectors/sync/message-004.json"),
    include_str!("../../../../../spec/vectors/sync/message-005.json"),
];

const INVALID: &str = include_str!("../../../../../spec/vectors/sync/message-006.json");

/// A vector's value as a CBOR item: every string is a byte string in hexadecimal, map keys too.
fn item(value: &Value) -> Item {
    match value {
        Value::Null => Item::Null,
        Value::Bool(b) => Item::Bool(*b),
        Value::Number(n) => Item::Unsigned(n.as_u64().expect("an unsigned integer")),
        Value::String(_) => Item::Bytes(hex(value)),
        Value::Array(items) => Item::Array(items.iter().map(item).collect()),
        Value::Object(map) => Item::Map(
            map.iter()
                .map(|(key, value)| (Item::Bytes(hex(&Value::String(key.clone()))), item(value)))
                .collect(),
        ),
    }
}

#[test]
fn every_message_type_is_written_and_read_byte_for_byte() {
    let mut types = std::collections::BTreeSet::new();
    for file in MESSAGES {
        let vector: Value = serde_json::from_str(file).unwrap();
        assert_eq!(vector["kind"], "messages");
        for case in vector["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let cbor = hex(&case["cbor"]);
            let message = Message::decode(&cbor).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(message.encode(), cbor, "{name}: written again");
            assert_eq!(
                item(&case["value"]).encode(),
                cbor,
                "{name}: the vector's value"
            );
            assert_eq!(
                Some(message.body.type_number()),
                case["value"][0].as_u64(),
                "{name}"
            );
            types.insert(message.body.type_number());
        }
    }
    // Every type of section 5.2 appears.
    assert_eq!(
        types.into_iter().collect::<Vec<_>>(),
        [
            1, 2, 3, 4, 5, 6, 10, 11, 12, 13, 14, 15, 16, 20, 22, 23, 24, 25, 30, 31, 32, 40, 41,
            42, 50, 51, 52, 60, 61, 70, 98, 99
        ]
    );
}

#[test]
fn refused_encodings_are_malformed() {
    let vector: Value = serde_json::from_str(INVALID).unwrap();
    assert_eq!(vector["kind"], "invalidMessages");
    for case in vector["cases"].as_array().unwrap() {
        assert_eq!(case["error"], "malformed");
        assert_eq!(
            Message::decode(&hex(&case["cbor"])),
            Err(Error::Malformed),
            "{}",
            case["why"]
        );
    }
}

#[test]
fn other_refusals() {
    let ok = |id: u64| Item::Array(vec![Item::Unsigned(98), Item::Unsigned(id)]).encode();
    assert!(Message::decode(&ok(1)).is_ok());
    assert_eq!(
        Message::decode(&ok(0)),
        Err(Error::Malformed),
        "ok with id 0"
    );
    let sync_id = Item::Bytes(vec![7; 16]);
    // Login sync ids out of order, and repeated.
    for ids in [[2, 1], [1, 1]] {
        let login = Item::Array(vec![
            Item::Unsigned(3),
            Item::Unsigned(1),
            Item::Bytes(vec![0; 32]),
            Item::Bytes(vec![0; 32]),
            Item::Array(ids.iter().map(|&b| Item::Bytes(vec![b; 16])).collect()),
            Item::Unsigned(1),
            Item::Bytes(vec![0; 10]),
        ]);
        assert_eq!(Message::decode(&login.encode()), Err(Error::Malformed));
    }
    // An error whose value is not of its code's kind: gap with null, conflict with 16 bytes.
    for (code, value) in [(10, Item::Null), (11, Item::Bytes(vec![0; 16]))] {
        let error = Item::Array(vec![
            Item::Unsigned(99),
            Item::Unsigned(1),
            Item::Unsigned(code),
            value,
        ]);
        assert_eq!(Message::decode(&error.encode()), Err(Error::Malformed));
    }
    // An unknown code may carry any kind.
    let error = Item::Array(vec![
        Item::Unsigned(99),
        Item::Unsigned(1),
        Item::Unsigned(200),
        Item::Bytes(vec![1, 2]),
    ]);
    assert!(Message::decode(&error.encode()).is_ok());
    // Over the limits of section 14.
    let fetch = |max: u64| {
        Item::Array(vec![
            Item::Unsigned(22),
            Item::Unsigned(1),
            sync_id.clone(),
            Item::Map(Vec::new()),
            Item::Unsigned(max),
        ])
        .encode()
    };
    assert!(Message::decode(&fetch(4 << 20)).is_ok());
    assert_eq!(Message::decode(&fetch((4 << 20) + 1)), Err(Error::TooLarge));
    let put = |count: usize| {
        Message::new(
            1,
            Body::PutBatches {
                sync_id: [7; 16],
                batches: vec![vec![1]; count],
            },
        )
        .encode()
    };
    assert!(Message::decode(&put(256)).is_ok());
    assert_eq!(Message::decode(&put(257)), Err(Error::TooLarge));
    let report = |size: usize| {
        Message::new(
            1,
            Body::PutReport {
                sync_id: [7; 16],
                report: vec![0; size],
            },
        )
        .encode()
    };
    assert!(Message::decode(&report(64 << 10)).is_ok());
    assert_eq!(
        Message::decode(&report((64 << 10) + 1)),
        Err(Error::TooLarge)
    );
    let have = |count: usize| {
        let have = (0..count)
            .map(|n| {
                let mut hash = [0; 32];
                hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
                hash
            })
            .collect();
        let sync_id = [7; 16];
        Message::new(1, Body::FetchGrants { sync_id, have }).encode()
    };
    assert!(Message::decode(&have(MAX_GRANT_HASHES)).is_ok());
    assert_eq!(
        Message::decode(&have(MAX_GRANT_HASHES + 1)),
        Err(Error::TooLarge)
    );
    // A message over 6 MiB is refused before it is read.
    assert_eq!(
        Message::decode(&vec![0; (6 << 20) + 1]),
        Err(Error::TooLarge)
    );
}
