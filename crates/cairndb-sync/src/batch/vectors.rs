//! The batch vectors of `spec/vectors/encryption/`: `batch-001` and `batch-002` (kind `batch`:
//! a batch built, signed, padded and sealed, byte for byte, and opened again) and `batch-003`
//! (kind `batchOpen`: taking in a batch, steps 1 to 6 of encryption.md section 9.4). Their
//! transactions are opaque bytes, so step 8 is not run on them.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, PublicKeys, SIGNATURE_LENGTH};
use serde_json::Value;

use super::{Batch, Devices, HeldBatches, Link, Received, check_chain, open};
use crate::device_list::{Cutoff, DeviceId};
use crate::error::Error;
use crate::keys::EpochKeys;
use crate::testing::{Scripted, hex, hex_array, keys_from_seeds};

const BATCH_001: &str = include_str!("../../../../spec/vectors/encryption/batch-001.json");
const BATCH_002: &str = include_str!("../../../../spec/vectors/encryption/batch-002.json");
const BATCH_003: &str = include_str!("../../../../spec/vectors/encryption/batch-003.json");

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

#[test]
fn batches_are_built_and_sealed_byte_for_byte() {
    for text in [BATCH_001, BATCH_002] {
        let vector: Value = serde_json::from_str(text).unwrap();
        let id = vector["id"].as_str().unwrap();
        let keys = keys_from_seeds(&vector["signer"]["seeds"]);
        assert_eq!(
            keys.public_keys().fingerprint(),
            hex_array(&vector["signer"]["keys"]["fingerprint"]),
            "{id}: fingerprint"
        );
        let transactions: Vec<Vec<u8>> = vector["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(hex)
            .collect();
        let batch = Batch::sign(
            hex_array(&vector["syncId"]),
            hex_array(&vector["deviceId"]),
            vector["number"].as_u64().unwrap(),
            hex_array(&vector["previous"]),
            transactions.clone(),
            &keys,
            &Scripted::new(&[&[0; 32]]),
        )
        .unwrap();

        let digests: Vec<Vec<u8>> = vector["digests"]
            .as_array()
            .unwrap()
            .iter()
            .map(hex)
            .collect();
        let signed = batch.signed_message();
        assert_eq!(
            signed,
            hex(&vector["signedMessage"]),
            "{id}: signed message"
        );
        assert!(
            digests
                .iter()
                .all(|digest| signed.windows(32).any(|w| w == digest))
        );
        assert_eq!(batch.hash(), hex_array(&vector["hash"]), "{id}: hash");
        assert_eq!(
            batch.signature(),
            hex(&vector["signature"]),
            "{id}: signature"
        );
        assert_eq!(batch.signature().len(), SIGNATURE_LENGTH);
        assert_eq!(
            batch.body().len(),
            usize::try_from(vector["bodyLength"].as_u64().unwrap()).unwrap(),
            "{id}: body length"
        );
        let plaintext = batch.plaintext(4096);
        assert_eq!(
            plaintext.len(),
            usize::try_from(vector["paddedLength"].as_u64().unwrap()).unwrap(),
            "{id}: padded length"
        );

        let epoch_keys = epoch_keys(&vector);
        let database_key = epoch_keys.of_epoch(epoch(&vector)).next().unwrap();
        let batch_key = epoch_keys.batch_key(database_key, epoch(&vector));
        assert_eq!(
            batch_key.as_bytes(),
            &hex_array::<32>(&vector["batchKey"]),
            "{id}: batch key"
        );
        let object = batch
            .seal(
                epoch(&vector),
                &batch_key,
                4096,
                &Scripted::new(&[&hex(&vector["nonce"])]),
            )
            .unwrap();
        assert_eq!(object[..47], hex(&vector["header"]), "{id}: header");
        assert_eq!(object, hex(&vector["object"]), "{id}: sealed object");
        assert_eq!(
            object.len(),
            usize::try_from(vector["objectLength"].as_u64().unwrap()).unwrap()
        );

        // Opened again, it is the same batch, with the same transactions.
        let devices = OneDevice {
            device_id: hex_array(&vector["deviceId"]),
            keys: keys.public_keys().clone(),
        };
        let Received::Ready(opened) = open(&object, &epoch_keys, &devices).unwrap() else {
            panic!("{id}: the batch waits");
        };
        assert_eq!(opened.batch, batch, "{id}: opened");
        assert_eq!(opened.batch.transactions(), transactions.as_slice());
        assert_eq!(opened.hash, batch.hash());
    }
}

#[test]
fn batches_are_taken_in_or_refused_as_the_vector_says() {
    let vector: Value = serde_json::from_str(BATCH_003).unwrap();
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
    let keys = epoch_keys(&vector);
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
            check_chain(&opened.batch, &opened.hash, before.as_ref(), after.as_ref())
        });
        match case["expect"]["error"].as_str() {
            None => {
                assert_eq!(case["expect"]["accepted"], Value::Bool(true));
                result.unwrap_or_else(|error| panic!("{note}: refused with {error}"));
            }
            Some(name) => {
                let error: Error = result.expect_err(note);
                assert_eq!(error.name(), name, "{note}");
            }
        }
    }
}
