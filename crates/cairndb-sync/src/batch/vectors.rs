//! The batch vectors of `spec/vectors/encryption/`: `batch-001` and `batch-002` (kind `batch`:
//! a batch built, signed, padded and sealed, byte for byte, and opened again), and `batch-003`
//! and `batch-004` (kind `batchOpen`: taking in a batch, steps 1 to 6 of encryption.md section
//! 9.4; `batch-004` with compressed payloads). Their transactions are opaque bytes, so step 8 is
//! not run on them.
//!
//! The tests build each vector from its inputs and compare it with the file, or write the file
//! ([`check_vector`]). The LZ4 blocks are written here by hand, not by the compressor, whose
//! bytes may change (4.6).

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, PrivateKeys, PublicKeys, SignatureLabel, seal};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::content::{Content, MAX_CONTENT_BYTES, Packing};
use super::{Batch, Devices, HEADER_LENGTH, HeldBatches, Link, Received, check_chain, open};
use crate::device_list::{Cutoff, DeviceId};
use crate::error::Error;
use crate::keys::EpochKeys;
use crate::padded::pad;
use crate::testing::{
    Scripted, check_vector, hex, hex_array, keys_from_seeds, lz4_repeated, lz4_run,
    repeated_transaction, to_hex,
};

const BATCH_001: &str = include_str!("../../../../spec/vectors/encryption/batch-001.json");
const BATCH_002: &str = include_str!("../../../../spec/vectors/encryption/batch-002.json");
const BATCH_003: &str = include_str!("../../../../spec/vectors/encryption/batch-003.json");
const BATCH_004: &str = include_str!("../../../../spec/vectors/encryption/batch-004.json");

/// The padding minimum of every vector.
const MINIMUM: u64 = 4096;

/// A device list of one device id, bound to one device's keys, with no removal.
struct OneDevice {
    device_id: DeviceId,
    keys: PublicKeys,
}

impl Devices for OneDevice {
    fn keys_of(&self, device_id: &DeviceId) -> Option<&PublicKeys> {
        (*device_id == self.device_id).then_some(&self.keys)
    }

    fn cutoff(&self, _: &DeviceId) -> Option<&Cutoff> {
        None
    }

    fn epoch_key_checks(&self, _: u32) -> Vec<[u8; 32]> {
        Vec::new()
    }
}

fn epoch_keys(vector: &Value) -> EpochKeys {
    let mut keys = EpochKeys::new(hex_array(&vector["syncId"]));
    keys.insert(
        epoch(vector),
        Key::from_bytes(hex_array(&vector["databaseKey"])),
    );
    keys
}

fn epoch(vector: &Value) -> u32 {
    u32::try_from(vector["epoch"].as_u64().unwrap()).unwrap()
}

fn batch_key(vector: &Value) -> Key {
    let keys = epoch_keys(vector);
    let database_key = keys.of_epoch(epoch(vector)).next().unwrap();
    keys.batch_key(database_key, epoch(vector))
}

/// The fields of a `batch` vector that say what goes in, in the file's order; then those that
/// come out.
const BATCH_FIELDS: [&str; 21] = [
    "syncId",
    "deviceId",
    "number",
    "epoch",
    "databaseKey",
    "batchKey",
    "signer",
    "previous",
    "transactions",
    "compression",
    "contentLength",
    "payloadDigest",
    "signedMessage",
    "hash",
    "signature",
    "bodyLength",
    "paddedLength",
    "header",
    "nonce",
    "object",
    "objectLength",
];

#[test]
fn batches_are_built_and_sealed_byte_for_byte() {
    for (text, name) in [(BATCH_001, "batch-001"), (BATCH_002, "batch-002")] {
        let mut vector: Value = serde_json::from_str(text).unwrap();
        let keys = keys_from_seeds(&vector["signer"]["seeds"]);
        assert_eq!(
            keys.public_keys().fingerprint(),
            hex_array(&vector["signer"]["keys"]["fingerprint"]),
            "{name}: fingerprint"
        );
        let transactions: Vec<Vec<u8>> = vector["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(hex)
            .collect();
        let packing = Packing {
            compress: false,
            padding_minimum: MINIMUM,
        };
        let batch = Batch::sign(
            hex_array(&vector["syncId"]),
            hex_array(&vector["deviceId"]),
            vector["number"].as_u64().unwrap(),
            hex_array(&vector["previous"]),
            Content::pack(transactions.clone(), packing),
            &keys,
            &Scripted::new(&[&[0; 32]]),
        )
        .unwrap();
        let object = batch
            .seal(
                epoch(&vector),
                &batch_key(&vector),
                MINIMUM,
                &Scripted::new(&[&hex(&vector["nonce"])]),
            )
            .unwrap();

        let content: Vec<u8> = transactions.iter().flat_map(|t| framed(t)).collect();
        let fields = vector.as_object_mut().unwrap();
        fields.remove("digests");
        for (field, value) in [
            ("compression", json!(0)),
            ("contentLength", json!(content.len())),
            ("payloadDigest", json!(to_hex(&Sha256::digest(&content)))),
            ("signedMessage", json!(to_hex(&batch.signed_message()))),
            ("hash", json!(to_hex(&batch.hash()))),
            ("signature", json!(to_hex(batch.signature()))),
            ("bodyLength", json!(batch.body().len())),
            ("paddedLength", json!(batch.plaintext(MINIMUM).len())),
            ("header", json!(to_hex(&object[..HEADER_LENGTH]))),
            ("object", json!(to_hex(&object))),
            ("objectLength", json!(object.len())),
        ] {
            fields.insert(field.into(), value);
        }
        check_vector(
            &vector,
            text,
            &format!("encryption/{name}.json"),
            &BATCH_FIELDS,
        );

        // Opened again, it is the same batch, with the same transactions.
        let devices = OneDevice {
            device_id: hex_array(&vector["deviceId"]),
            keys: keys.public_keys().clone(),
        };
        let Received::Ready(opened) = open(&object, &epoch_keys(&vector), &devices).unwrap() else {
            panic!("{name}: the batch waits");
        };
        assert_eq!(opened.batch, batch, "{name}: opened");
        assert_eq!(opened.batch.transactions(), transactions.as_slice());
        assert_eq!(opened.hash, batch.hash());
    }
}

/// A transaction as the content holds it: after its length.
fn framed(transaction: &[u8]) -> Vec<u8> {
    let length = u32::try_from(transaction.len()).unwrap();
    [&length.to_be_bytes(), transaction].concat()
}

/// Batch 2 of the device id of `batch-001`, built field by field, so that any of them can be
/// wrong. It is signed over what it holds.
#[derive(Clone)]
struct Parts {
    sync_id: [u8; 16],
    device_id: DeviceId,
    number: u64,
    epoch: u32,
    previous: [u8; 32],
    body_suite: u16,
    compression: u8,
    content_length: usize,
    payload: Vec<u8>,
}

impl Parts {
    fn new(vector: &Value, compression: u8, content_length: usize, payload: Vec<u8>) -> Self {
        Self {
            sync_id: hex_array(&vector["syncId"]),
            device_id: hex_array(&vector["deviceId"]),
            number: 2,
            epoch: epoch(vector),
            previous: hex_array(&vector["heldPrevious"]),
            body_suite: 1,
            compression,
            content_length,
            payload,
        }
    }

    fn header(&self) -> Vec<u8> {
        [
            &[1, 0, 1][..],
            &self.sync_id,
            &self.device_id,
            &self.number.to_be_bytes(),
            &self.epoch.to_be_bytes(),
        ]
        .concat()
    }

    /// `compression || content length`.
    fn form(&self) -> [u8; 5] {
        let length = u32::try_from(self.content_length).unwrap().to_be_bytes();
        [self.compression, length[0], length[1], length[2], length[3]]
    }

    fn body(&self, keys: &PrivateKeys) -> Vec<u8> {
        let signed = [
            &[0, 1][..],
            &self.sync_id,
            &self.device_id,
            &self.number.to_be_bytes(),
            &self.previous,
            &self.form(),
            &Sha256::digest(&self.payload),
        ]
        .concat();
        let signature = keys
            .sign(SignatureLabel::Batch, &signed, &Scripted::new(&[&[0; 32]]))
            .unwrap();
        [
            &self.body_suite.to_be_bytes()[..],
            &self.previous,
            &signature,
            &self.form(),
            &self.payload,
        ]
        .concat()
    }

    fn sealed(&self, vector: &Value, keys: &PrivateKeys) -> Vec<u8> {
        seal_plaintext(vector, &self.header(), &pad(&self.body(keys), MINIMUM))
    }
}

/// The nonce of every object of `batch-003` and `batch-004`.
const NONCE: [u8; 24] = [0x5e; 24];

fn seal_plaintext(vector: &Value, header: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let nonce = Scripted::new(&[&NONCE]);
    let sealed = seal(&batch_key(vector), header, plaintext, &nonce).unwrap();
    [header, &sealed].concat()
}

fn case(note: &str, object: &[u8], expect: &Value) -> Value {
    json!({ "note": note, "object": to_hex(object), "expect": expect })
}

fn refused(note: &str, object: &[u8], error: &str) -> Value {
    case(note, object, &json!({ "error": error }))
}

/// The keys of device B, which the device id is not bound to.
fn other_keys() -> PrivateKeys {
    keys_from_seeds(&json!({
        "ed25519": to_hex(&[0xb1; 32]),
        "mldsa65": to_hex(&[0xb2; 32]),
        "xwing": to_hex(&[0xb3; 32]),
    }))
}

/// What a `batchOpen` vector gives beside its cases: `batch-001`'s database, device id and
/// signer, and its hash as the batch held.
fn open_vector(id: &str, description: &str, spec: &[&str]) -> Value {
    let first: Value = serde_json::from_str(BATCH_001).unwrap();
    json!({
        "id": id,
        "description": description,
        "spec": spec,
        "kind": "batchOpen",
        "syncId": first["syncId"],
        "deviceId": first["deviceId"],
        "epoch": first["epoch"],
        "databaseKey": first["databaseKey"],
        "boundTo": first["signer"],
        "heldPrevious": first["hash"],
    })
}

const OPEN_FIELDS: [&str; 7] = [
    "syncId",
    "deviceId",
    "epoch",
    "databaseKey",
    "boundTo",
    "heldPrevious",
    "cases",
];

#[allow(clippy::too_many_lines, reason = "a list of cases")]
fn batch_003() -> Value {
    let mut vector = open_vector(
        "batch-003",
        "Taking in batch 2 of the device id of batch-001 (bound to device A), holding batch 1: the valid batch, then batches every device MUST refuse.",
        &["encryption.md#94-taking-in-a-batch"],
    );
    let second: Value = serde_json::from_str(BATCH_002).unwrap();
    let content = framed(&hex(&second["transactions"][0]));
    let a = keys_from_seeds(&vector["boundTo"]["seeds"]);
    let good = Parts::new(&vector, 0, content.len(), content.clone());
    let object = good.sealed(&vector, &a);

    let mut device_id = object.clone();
    device_id[19] ^= 1;
    let mut suite = object.clone();
    suite[2] = 2;
    let mut padding = pad(&good.body(&a), MINIMUM);
    *padding.last_mut().unwrap() = 1;
    let longer = [&content[..], &[0]].concat();
    let number_0 = Parts {
        number: 0,
        ..good.clone()
    };
    let other_sync_id = Parts {
        sync_id: [0x99; 16],
        ..good.clone()
    };
    let other_body_suite = Parts {
        body_suite: 2,
        ..good.clone()
    };
    let other_previous = Parts {
        previous: [0x77; 32],
        ..good.clone()
    };
    vector["cases"] = json!([
        case(
            "the valid batch 2 (batch-002 under another nonce)",
            &object,
            &json!({ "accepted": true })
        ),
        refused(
            "a byte of the header's device id changed: the commitment fails",
            &device_id,
            "tampered"
        ),
        refused("the header names suite 2", &suite, "unsupportedSuite"),
        refused(
            "a padding byte is not zero (sealed correctly)",
            &seal_plaintext(&vector, &good.header(), &padding),
            "tampered"
        ),
        refused(
            "the content has a byte after its transactions",
            &Parts::new(&vector, 0, longer.len(), longer).sealed(&vector, &a),
            "tampered"
        ),
        refused(
            "the payload is a byte longer than the content's length (compression 0)",
            &Parts::new(&vector, 0, content.len() - 1, content.clone()).sealed(&vector, &a),
            "tampered"
        ),
        refused(
            "the content is empty",
            &Parts::new(&vector, 0, 0, Vec::new()).sealed(&vector, &a),
            "tampered"
        ),
        refused(
            "a transaction of 39 bytes",
            &Parts::new(&vector, 0, 43, framed(&[0x86; 39])).sealed(&vector, &a),
            "tampered"
        ),
        refused(
            "the body ends before its payload",
            &seal_plaintext(
                &vector,
                &good.header(),
                &pad(&good.body(&a)[..3411], MINIMUM)
            ),
            "tampered"
        ),
        refused(
            "the body names signature suite 2",
            &other_body_suite.sealed(&vector, &a),
            "unsupportedSuite"
        ),
        refused(
            "signed by device B's keys, but the device id is bound to device A",
            &good.sealed(&vector, &other_keys()),
            "badSignature"
        ),
        refused(
            "validly signed by A, but previous is not batch 1's hash",
            &other_previous.sealed(&vector, &a),
            "tampered"
        ),
        refused(
            "the header names batch 0: batches are numbered from 1, so it is refused before it is opened",
            &number_0.sealed(&vector, &a),
            "tampered"
        ),
        refused(
            "the header names another sync id than the database's: refused before it is opened",
            &other_sync_id.sealed(&vector, &a),
            "tampered"
        ),
    ]);
    vector
}

#[allow(clippy::too_many_lines, reason = "a list of cases")]
fn batch_004() -> Value {
    let mut vector = open_vector(
        "batch-004",
        "Taking in batch 2 of the device id of batch-001, holding batch 1, with a compressed payload (compression 1): two valid batches of the same two transactions, then batches every device MUST refuse. All are signed by device A unless the note says otherwise.",
        &[
            "encryption.md#46-compression",
            "encryption.md#94-taking-in-a-batch",
        ],
    );
    let a = keys_from_seeds(&vector["boundTo"]["seeds"]);
    let (transaction, once) = repeated_transaction();
    let good = lz4_repeated(&once, 68);
    // The same content with the match to its end, and a last sequence without literals.
    let mut to_the_end = good[..73].to_vec();
    to_the_end[72] = 68 - 4 - 15;
    to_the_end.push(0);
    let sealed = |compression, length, payload: &[u8]| {
        Parts::new(&vector, compression, length, payload.to_vec()).sealed(&vector, &a)
    };
    let accepted = json!({
        "accepted": true,
        "transactions": [to_hex(&transaction), to_hex(&transaction)],
    });
    let cases = json!([
        case(
            "a valid compressed payload",
            &sealed(1, 136, &good),
            &accepted
        ),
        case(
            "a block that ends with a match: the rules for a block's end bind the sender only",
            &sealed(1, 136, &to_the_end),
            &accepted
        ),
        refused(
            "compression 2, which is not known",
            &sealed(2, 136, &good),
            "unsupportedSuite"
        ),
        refused(
            "compression 2, signed by device B's keys: the signature is checked first",
            &Parts::new(&vector, 2, 136, good.clone()).sealed(&vector, &other_keys()),
            "badSignature"
        ),
        refused(
            "a block out of form, signed by device B's keys: the signature is checked first",
            &Parts::new(&vector, 1, 136, good[..20].to_vec()).sealed(&vector, &other_keys()),
            "badSignature"
        ),
        refused("a content length of 0", &sealed(1, 0, &good), "tampered"),
        refused(
            "a content length one too low",
            &sealed(1, 135, &good),
            "tampered"
        ),
        refused(
            "a content length one too high",
            &sealed(1, 137, &good),
            "tampered"
        ),
        refused(
            "a content length above 5 MiB, which the block gives",
            &sealed(1, MAX_CONTENT_BYTES + 1, &lz4_run(MAX_CONTENT_BYTES + 1)),
            "tampered"
        ),
        refused(
            "a block that gives 5 MiB for a content length of 136",
            &sealed(1, 136, &lz4_run(MAX_CONTENT_BYTES)),
            "tampered"
        ),
        refused("no payload", &sealed(1, 136, &[]), "tampered"),
        refused(
            "a block cut off inside its literals",
            &sealed(1, 136, &good[..40]),
            "tampered"
        ),
        refused(
            "a block cut off inside an offset",
            &sealed(1, 136, &good[..71]),
            "tampered"
        ),
        refused(
            "a byte after the block",
            &sealed(1, 136, &[&good[..], &[0]].concat()),
            "tampered"
        ),
        refused(
            "an offset of 0",
            &sealed(1, 136, &lz4_repeated(&once, 0)),
            "tampered"
        ),
        refused(
            "an offset before the first byte",
            &sealed(1, 136, &lz4_repeated(&once, 69)),
            "tampered"
        ),
        refused(
            "a content that is not transactions",
            &sealed(1, 300, &lz4_run(300)),
            "tampered"
        ),
    ]);
    vector["cases"] = cases;
    vector
}

#[test]
fn batches_are_taken_in_or_refused_as_the_vectors_say() {
    for (built, text, name) in [
        (batch_003(), BATCH_003, "batch-003"),
        (batch_004(), BATCH_004, "batch-004"),
    ] {
        check_vector(
            &built,
            text,
            &format!("encryption/{name}.json"),
            &OPEN_FIELDS,
        );
        run_open_vector(&built);
    }
}

fn run_open_vector(vector: &Value) {
    let device_id: DeviceId = hex_array(&vector["deviceId"]);
    let devices = OneDevice {
        device_id,
        keys: keys_from_seeds(&vector["boundTo"]["seeds"])
            .public_keys()
            .clone(),
    };
    assert_eq!(
        devices.keys.fingerprint(),
        hex_array(&vector["boundTo"]["keys"]["fingerprint"])
    );
    let keys = epoch_keys(vector);
    // The device holds batch 1; its write numbers are not read here.
    let held: BTreeMap<(DeviceId, u64), Link> = [(
        (device_id, 1),
        Link {
            hash: hex_array(&vector["heldPrevious"]),
            previous: [0; 32],
            first_write: 1,
            last_write: 1,
            quarantined: false,
        },
    )]
    .into();

    for case in vector["cases"].as_array().unwrap() {
        let note = case["note"].as_str().unwrap();
        let result = open(&hex(&case["object"]), &keys, &devices).and_then(|received| {
            let Received::Ready(opened) = received else {
                panic!("{note}: waits");
            };
            let before = held.link(&device_id, opened.header.number - 1);
            let after = held.link(&device_id, opened.header.number + 1);
            check_chain(&opened.batch, &opened.hash, before.as_ref(), after.as_ref())?;
            Ok(opened.batch)
        });
        match case["expect"]["error"].as_str() {
            None => {
                assert_eq!(case["expect"]["accepted"], Value::Bool(true));
                let batch = result.unwrap_or_else(|error| panic!("{note}: refused with {error}"));
                if let Some(transactions) = case["expect"]["transactions"].as_array() {
                    let transactions: Vec<Vec<u8>> = transactions.iter().map(hex).collect();
                    assert_eq!(batch.transactions(), transactions.as_slice(), "{note}");
                }
            }
            Some(name) => {
                let error: Error = result.expect_err(note);
                assert_eq!(error.name(), name, "{note}");
            }
        }
    }
}
