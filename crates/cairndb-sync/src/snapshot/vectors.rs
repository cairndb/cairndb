//! The snapshot vectors of `spec/vectors/sync/`: `snapshot-001` (kind `snapshot`: headers,
//! their body's CBOR, signed message and encoding with the placeholder signature, and the
//! content's key), `snapshot-002` (kind `lateTransactions`: the late rule) and `snapshot-003`
//! (kind `invalidSnapshots`: headers refused for their form).
//!
//! The test builds each vector from its inputs and compares it with the file. With
//! `CAIRNDB_WRITE_VECTORS` set (natively), it writes the files instead.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, SIGNATURE_LENGTH};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Frontier, HeaderBody, SnapshotHeader, is_late, snapshot_key};
use crate::cbor::Item;
use crate::device_list::DeviceId;

const SNAPSHOT_001: &str = include_str!("../../../../spec/vectors/sync/snapshot-001.json");
const SNAPSHOT_002: &str = include_str!("../../../../spec/vectors/sync/snapshot-002.json");
const SNAPSHOT_003: &str = include_str!("../../../../spec/vectors/sync/snapshot-003.json");

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, b| {
        write!(text, "{b:02x}").expect("writing to a string");
        text
    })
}

/// 32 bytes named by a label, so the vector's values are easy to tell apart.
fn filler(label: &str) -> [u8; 32] {
    Sha256::digest(label.as_bytes()).into()
}

fn id(label: &str) -> [u8; 16] {
    filler(label)[..16].try_into().unwrap()
}

/// A body as the vectors write it: the CBOR array with byte strings in hexadecimal.
fn body_json(body: &HeaderBody) -> Value {
    let frontier: serde_json::Map<String, Value> = body
        .frontier
        .iter()
        .map(|(id, (number, hash))| (hex(id), json!([number, hex(hash)])))
        .collect();
    json!([
        hex(&body.sync_id),
        hex(&body.snapshot_id),
        body.previous
            .map_or(Value::Null, |id| Value::from(hex(&id))),
        body.heads.iter().map(|h| hex(h)).collect::<Vec<_>>(),
        frontier,
        body.epoch,
        hex(&body.address),
        body.size,
        hex(&body.signer),
    ])
}

fn snapshot_001() -> Value {
    let sync_id = id("sync id");
    let database_key = filler("database key");
    let a1 = id("device id a1");
    let b1 = id("device id b1");
    let first = HeaderBody {
        sync_id,
        snapshot_id: id("snapshot 1"),
        previous: None,
        heads: vec![filler("entry head")],
        frontier: Frontier::from([(a1, (12, filler("batch a1#12")))]),
        epoch: 2,
        address: filler("blob of snapshot 1"),
        size: 1_048_576,
        signer: filler("fingerprint of A"),
    };
    let mut heads = vec![filler("entry head x"), filler("entry head y")];
    heads.sort_unstable();
    let second = HeaderBody {
        sync_id,
        snapshot_id: id("snapshot 2"),
        previous: Some(first.snapshot_id),
        heads,
        frontier: Frontier::from([
            (a1, (40, filler("batch a1#40"))),
            (b1, (7, filler("batch b1#7"))),
        ]),
        epoch: 3,
        address: filler("blob of snapshot 2"),
        size: 70_000_000,
        signer: filler("fingerprint of B"),
    };
    let cases: Vec<Value> = [("first", first), ("second", second)]
        .into_iter()
        .map(|(name, body)| {
            let key = snapshot_key(
                &Key::from_bytes(database_key),
                &sync_id,
                body.epoch,
                &body.snapshot_id,
            );
            let header = SnapshotHeader::with_signature(body.clone(), vec![0; SIGNATURE_LENGTH]);
            json!({
                "name": name,
                "body": body_json(&body),
                "bodyCbor": hex(header.body_bytes()),
                "signedMessage": hex(&header.signed_message()),
                "header": hex(&header.encode()),
                "snapshotKey": hex(key.as_bytes()),
            })
        })
        .collect();
    json!({
        "id": "snapshot-001",
        "description": "Two snapshot headers, the first with no previous snapshot, the second after it: each body's CBOR, the signed message, the header with the placeholder signature, and the key of its content under the database key given, as the key of each header's epoch.",
        "spec": ["sync.md#84-snapshots"],
        "kind": "snapshot",
        "syncId": hex(&sync_id),
        "databaseKey": hex(&database_key),
        "cases": cases,
    })
}

fn snapshot_002() -> Value {
    let [a1, b1, c1]: [DeviceId; 3] = [id("device id a1"), id("device id b1"), id("device id c1")];
    let frontier = BTreeMap::from([(a1, 120), (b1, 45)]);
    let cases = [
        (
            "a transaction of a1 the frontier covers",
            a1,
            100,
            vec![(b1, 10)],
        ),
        (
            "a1 above the frontier, having seen b1's batch",
            a1,
            121,
            vec![(b1, 45)],
        ),
        (
            "a1 above the frontier, not having seen all of b1's batch",
            a1,
            121,
            vec![(b1, 44)],
        ),
        (
            "c1, which the frontier does not name, having seen both",
            c1,
            1,
            vec![(a1, 120), (b1, 50)],
        ),
        ("c1 having seen nothing of b1", c1, 1, vec![(a1, 130)]),
        (
            "b1 just above the frontier, having seen a1's batch",
            b1,
            46,
            vec![(a1, 120)],
        ),
        ("b1 at its frontier's last write", b1, 45, vec![]),
    ];
    let cases: Vec<Value> = cases
        .into_iter()
        .map(|(name, device, first, saw)| {
            let saw: BTreeMap<DeviceId, u64> = saw.into_iter().collect();
            let late = is_late(&device, first, &saw, &frontier);
            let saw: serde_json::Map<String, Value> =
                saw.iter().map(|(id, n)| (hex(id), json!(n))).collect();
            json!({ "name": name, "device": hex(&device), "first": first, "saw": saw, "late": late })
        })
        .collect();
    let frontier: serde_json::Map<String, Value> =
        frontier.iter().map(|(id, n)| (hex(id), json!(n))).collect();
    json!({
        "id": "snapshot-002",
        "description": "The late rule: a snapshot that counts, its frontier given as the last write number of each batch it names, and transactions by their device id, first write number and saw; each is late or not.",
        "spec": ["sync.md#84-snapshots"],
        "kind": "lateTransactions",
        "frontier": frontier,
        "cases": cases,
    })
}

/// A header of `suite` around `body`, with the placeholder signature.
fn header_bytes(suite: u64, body: Vec<u8>) -> Vec<u8> {
    Item::Array(vec![
        Item::Unsigned(suite),
        Item::Bytes(body),
        Item::Bytes(vec![0; SIGNATURE_LENGTH]),
    ])
    .encode()
}

/// `body`'s encoding with item `place` replaced, or dropped with `None`.
fn changed(body: &HeaderBody, place: usize, item: Option<Item>) -> Vec<u8> {
    let Ok(Item::Array(mut items)) = Item::decode(&body.encode()) else {
        unreachable!("a body is an array");
    };
    match item {
        Some(item) => items[place] = item,
        None => {
            items.remove(place);
        }
    }
    Item::Array(items).encode()
}

fn snapshot_003() -> Value {
    let good = HeaderBody {
        sync_id: id("sync id"),
        snapshot_id: id("snapshot 1"),
        previous: None,
        heads: vec![filler("entry head")],
        frontier: Frontier::from([(id("device id a1"), (12, filler("batch a1#12")))]),
        epoch: 2,
        address: filler("blob of snapshot 1"),
        size: 1_048_576,
        signer: filler("fingerprint of A"),
    };
    let mut heads = [filler("entry head x"), filler("entry head y")];
    heads.sort_unstable();
    let unsorted = HeaderBody {
        heads: heads.iter().rev().copied().collect(),
        ..good.clone()
    };
    let repeated = HeaderBody {
        heads: vec![heads[0], heads[0]],
        ..good.clone()
    };
    let zero = HeaderBody {
        frontier: Frontier::from([(id("device id a1"), (0, filler("batch a1#0")))]),
        ..good.clone()
    };
    let cases = [
        (
            "heads not sorted",
            header_bytes(1, unsorted.encode()),
            "malformed",
        ),
        (
            "a head repeated",
            header_bytes(1, repeated.encode()),
            "malformed",
        ),
        (
            "a frontier number of 0",
            header_bytes(1, zero.encode()),
            "malformed",
        ),
        (
            "an epoch above 32 bits",
            header_bytes(1, changed(&good, 5, Some(Item::Unsigned(1 << 32)))),
            "malformed",
        ),
        (
            "a body of eight fields",
            header_bytes(1, changed(&good, 8, None)),
            "malformed",
        ),
        (
            "a sync id of 15 bytes",
            header_bytes(1, changed(&good, 0, Some(Item::Bytes(vec![1; 15])))),
            "malformed",
        ),
        (
            "suite 2",
            header_bytes(2, good.encode()),
            "unsupportedSuite",
        ),
    ];
    let cases: Vec<Value> = cases
        .into_iter()
        .map(|(why, header, error)| json!({"why": why, "header": hex(&header), "error": error}))
        .collect();
    json!({
        "id": "snapshot-003",
        "description": "Snapshot headers refused for their form, whatever their signature: each MUST be refused with the error given.",
        "spec": ["sync.md#84-snapshots"],
        "kind": "invalidSnapshots",
        "cases": cases,
    })
}

/// A vector's text with its first fields in the order the other vectors use (`id`,
/// `description`, `spec`, `kind`), the rest after them; nested objects keep serde's order.
#[cfg(not(target_family = "wasm"))]
fn ordered(vector: &Value) -> String {
    let object = vector.as_object().unwrap();
    let first = ["id", "description", "spec", "kind"];
    let keys = first.iter().map(|key| (*key).to_owned()).chain(
        object
            .keys()
            .filter(|key| !first.contains(&key.as_str()))
            .cloned(),
    );
    let fields: Vec<String> = keys
        .map(|key| {
            let value = serde_json::to_string_pretty(&object[&key])
                .unwrap()
                .replace('\n', "\n  ");
            format!("  {}: {value}", Value::from(key))
        })
        .collect();
    format!("{{\n{}\n}}\n", fields.join(",\n"))
}

/// Compares a built vector with its file, or writes the file with `CAIRNDB_WRITE_VECTORS`.
fn check(built: &Value, file: &str, name: &str) {
    #[cfg(not(target_family = "wasm"))]
    if std::env::var_os("CAIRNDB_WRITE_VECTORS").is_some() {
        let path = format!(
            "{}/../../spec/vectors/sync/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = ordered(built);
        std::fs::write(path, text).unwrap();
        return;
    }
    let read: Value = serde_json::from_str(file).unwrap();
    assert_eq!(
        &read, built,
        "{name}: run with CAIRNDB_WRITE_VECTORS to write it again"
    );
}

#[test]
fn snapshot_headers_and_keys_are_built_byte_for_byte() {
    check(&snapshot_001(), SNAPSHOT_001, "snapshot-001");
    // Each header reads back as built.
    let vector: Value = serde_json::from_str(SNAPSHOT_001).unwrap();
    for case in vector["cases"].as_array().unwrap() {
        let bytes = crate::testing::hex(&case["header"]);
        let header = SnapshotHeader::decode(&bytes).unwrap();
        assert_eq!(header.encode(), bytes);
        assert_eq!(hex(header.body_bytes()), case["bodyCbor"].as_str().unwrap());
    }
}

#[test]
fn late_transactions_are_judged_as_the_vector_says() {
    check(&snapshot_002(), SNAPSHOT_002, "snapshot-002");
}

#[test]
fn headers_out_of_form_are_refused_as_the_vector_says() {
    check(&snapshot_003(), SNAPSHOT_003, "snapshot-003");
    let vector: Value = serde_json::from_str(SNAPSHOT_003).unwrap();
    for case in vector["cases"].as_array().unwrap() {
        let bytes = crate::testing::hex(&case["header"]);
        let error = SnapshotHeader::decode(&bytes).expect_err(case["why"].as_str().unwrap());
        assert_eq!(
            error.name(),
            case["error"].as_str().unwrap(),
            "{}",
            case["why"]
        );
    }
}
