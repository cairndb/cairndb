//! The snapshot vectors of `spec/vectors/sync/`: `snapshot-001` (kind `snapshot`: headers,
//! their body's CBOR, signed message and encoding with the placeholder signature, and the
//! content's key), `snapshot-002` (kind `lateTransactions`: the late rule), `snapshot-003`
//! (kind `invalidSnapshots`: headers refused for their form) and `snapshot-004` (kind
//! `snapshotContent`: contents in the stream, read or refused).
//!
//! The test builds each vector from its inputs and compares it with the file. With
//! `CAIRNDB_WRITE_VECTORS` set (natively), it writes the files instead.

use std::collections::BTreeMap;
use std::io::Read;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, SIGNATURE_LENGTH};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    ContentForm, ContentReader, Frontier, HeaderBody, SnapshotHeader, is_late, snapshot_key,
};
use crate::cbor::Item;
use crate::compression::Compression;
use crate::device_list::DeviceId;
use crate::error::Error;
use crate::testing::{check_vector, lz4_repeated, lz4_run, repeated_transaction, to_hex};

const SNAPSHOT_001: &str = include_str!("../../../../spec/vectors/sync/snapshot-001.json");
const SNAPSHOT_002: &str = include_str!("../../../../spec/vectors/sync/snapshot-002.json");
const SNAPSHOT_003: &str = include_str!("../../../../spec/vectors/sync/snapshot-003.json");
const SNAPSHOT_004: &str = include_str!("../../../../spec/vectors/sync/snapshot-004.json");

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
        .map(|(id, (number, hash))| (to_hex(id), json!([number, to_hex(hash)])))
        .collect();
    json!([
        to_hex(&body.sync_id),
        to_hex(&body.snapshot_id),
        body.previous
            .map_or(Value::Null, |id| Value::from(to_hex(&id))),
        body.heads.iter().map(|h| to_hex(h)).collect::<Vec<_>>(),
        frontier,
        body.epoch,
        to_hex(&body.address),
        body.size,
        body.content.compression.number(),
        body.content.size,
        to_hex(&body.signer),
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
        content: ContentForm {
            compression: Compression::PLAIN,
            size: 1_040_000,
        },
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
        content: ContentForm {
            compression: Compression::LZ4,
            size: 190_000_000,
        },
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
                "bodyCbor": to_hex(header.body_bytes()),
                "signedMessage": to_hex(&header.signed_message()),
                "header": to_hex(&header.encode()),
                "snapshotKey": to_hex(key.as_bytes()),
            })
        })
        .collect();
    json!({
        "id": "snapshot-001",
        "description": "Two snapshot headers, the first with no previous snapshot, the second after it: each body's CBOR, the signed message, the header with the placeholder signature, and the key of its content under the database key given, as the key of each header's epoch.",
        "spec": ["sync.md#84-snapshots"],
        "kind": "snapshot",
        "syncId": to_hex(&sync_id),
        "databaseKey": to_hex(&database_key),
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
                saw.iter().map(|(id, n)| (to_hex(id), json!(n))).collect();
            json!({ "name": name, "device": to_hex(&device), "first": first, "saw": saw, "late": late })
        })
        .collect();
    let frontier: serde_json::Map<String, Value> = frontier
        .iter()
        .map(|(id, n)| (to_hex(id), json!(n)))
        .collect();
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
        content: ContentForm {
            compression: Compression::PLAIN,
            size: 1_040_000,
        },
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
            "a compression above 8 bits",
            header_bytes(1, changed(&good, 8, Some(Item::Unsigned(256)))),
            "malformed",
        ),
        (
            "a body of ten fields",
            header_bytes(1, changed(&good, 10, None)),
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
        .map(|(why, header, error)| json!({"why": why, "header": to_hex(&header), "error": error}))
        .collect();
    json!({
        "id": "snapshot-003",
        "description": "Snapshot headers refused for their form, whatever their signature: each MUST be refused with the error given.",
        "spec": ["sync.md#84-snapshots"],
        "kind": "invalidSnapshots",
        "cases": cases,
    })
}

#[allow(clippy::too_many_lines, reason = "a list of cases")]
fn snapshot_004() -> Value {
    let (_, once) = repeated_transaction();
    let small = once.repeat(2);
    let block = lz4_repeated(&once, 68);
    let full = 1 << 20;
    let two = [vec![0; full], small.clone()].concat();
    let stored = |length: usize, bytes: &[u8]| {
        [&u32::try_from(length).unwrap().to_be_bytes(), bytes].concat()
    };
    let of = |bytes: &[u8]| stored(bytes.len(), bytes);
    let run = of(&lz4_run(full));
    let digest = |content: &[u8]| json!({ "contentDigest": to_hex(&Sha256::digest(content)) });
    let refused = |error: &str| json!({ "error": error });
    let cases = [
        ("one LZ4 block", 1, small.len(), of(&block), digest(&small)),
        (
            "one block as it is",
            1,
            small.len(),
            of(&small),
            digest(&small),
        ),
        (
            "a full block, 1,048,576 zeros, and a shorter one",
            1,
            two.len(),
            [run.clone(), of(&block)].concat(),
            digest(&two),
        ),
        (
            "not compressed",
            0,
            small.len(),
            small.clone(),
            digest(&small),
        ),
        (
            "not compressed, a byte more than its size",
            0,
            small.len() - 1,
            small.clone(),
            refused("tampered"),
        ),
        (
            "compression 2, which is not known",
            2,
            small.len(),
            of(&block),
            refused("unsupportedSuite"),
        ),
        ("a size of 0", 1, 0, Vec::new(), refused("tampered")),
        (
            "a size one too low",
            1,
            small.len() - 1,
            of(&block),
            refused("tampered"),
        ),
        (
            "a size one too high",
            1,
            small.len() + 1,
            of(&block),
            refused("tampered"),
        ),
        (
            "a block that gives 1,048,576 bytes for 136",
            1,
            small.len(),
            of(&lz4_run(full)),
            refused("tampered"),
        ),
        (
            "a stored length of 0",
            1,
            small.len(),
            of(&[]),
            refused("tampered"),
        ),
        (
            "a stored length above the block's",
            1,
            small.len(),
            of(&[&small[..], &[0]].concat()),
            refused("tampered"),
        ),
        (
            "a stored length past the end",
            1,
            small.len(),
            stored(block.len() + 1, &block),
            refused("tampered"),
        ),
        (
            "a stored length cut off",
            1,
            small.len(),
            vec![0, 0, 0],
            refused("tampered"),
        ),
        (
            "the second block missing",
            1,
            two.len(),
            run.clone(),
            refused("tampered"),
        ),
        (
            "bytes after the last block",
            1,
            small.len(),
            [of(&block), vec![0]].concat(),
            refused("tampered"),
        ),
        (
            "a block after the last",
            1,
            full,
            [run, of(&block)].concat(),
            refused("tampered"),
        ),
        (
            "an offset before the block's first byte",
            1,
            small.len(),
            of(&lz4_repeated(&once, 69)),
            refused("tampered"),
        ),
    ];
    let cases: Vec<Value> = cases
        .into_iter()
        .map(|(name, compression, size, stream, expect)| {
            json!({
                "name": name,
                "compression": compression,
                "contentSize": size,
                "stream": to_hex(&stream),
                "expect": expect,
            })
        })
        .collect();
    json!({
        "id": "snapshot-004",
        "description": "Snapshot contents as the decrypted stream holds them, under the compression and contentSize of the header: each gives the content whose SHA-256 is contentDigest, or MUST be refused with the error given.",
        "spec": ["sync.md#84-snapshots"],
        "kind": "snapshotContent",
        "cases": cases,
    })
}

/// Compares a built vector with its file, or writes the file ([`check_vector`]).
fn check(built: &Value, file: &str, name: &str) {
    check_vector(built, file, &format!("sync/{name}.json"), &[]);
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
        assert_eq!(
            to_hex(header.body_bytes()),
            case["bodyCbor"].as_str().unwrap()
        );
    }
}

#[test]
fn contents_are_read_or_refused_as_the_vector_says() {
    let vector = snapshot_004();
    check(&vector, SNAPSHOT_004, "snapshot-004");
    for case in vector["cases"].as_array().unwrap() {
        let form = ContentForm {
            compression: Compression::from_number(
                u8::try_from(case["compression"].as_u64().unwrap()).unwrap(),
            ),
            size: case["contentSize"].as_u64().unwrap(),
        };
        let stream = crate::testing::hex(&case["stream"]);
        let read = ContentReader::new(form, &stream).and_then(|mut reader| {
            let mut content = Vec::new();
            match reader.read_to_end(&mut content) {
                Ok(_) => Ok(content),
                Err(_) => Err(Error::Tampered),
            }
        });
        let given = match read {
            Ok(content) => json!({ "contentDigest": to_hex(&Sha256::digest(&content)) }),
            Err(error) => json!({ "error": error.name() }),
        };
        assert_eq!(given, case["expect"], "{}", case["name"]);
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
