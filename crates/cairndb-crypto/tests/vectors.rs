//! The vectors that need only this part of the crate: `derive-001`, `seal-001` and `padding-001`,
//! and the parts of others made with it: the fingerprints of `grant-001`, the slot keys and
//! challenge of `keyfile-001`, the report key and label of the sync vector `report-001`, and the
//! pairing derivations, slot MACs and labelled hashes of `pairing-001` and `pairing-002`. They
//! run natively and in WebAssembly.

mod support;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::RefCell;

use cairndb_crypto::{
    DEFAULT_PADDING_MINIMUM, DeriveLabel, Error, HashLabel, Key, SignatureLabel, derive,
    fingerprint, labelled_hash, open, open_key, padded_length, padme, pairing_mac, seal,
    slot_challenge,
};
use serde_json::Value;
use support::Fixed;

const LABELS: [DeriveLabel; 19] = [
    DeriveLabel::RootFrom16,
    DeriveLabel::IdentityEd25519,
    DeriveLabel::IdentityMldsa65,
    DeriveLabel::IdentityXwing,
    DeriveLabel::BatchKey,
    DeriveLabel::DatabaseKeyCheck,
    DeriveLabel::BackupKey,
    DeriveLabel::ReportKey,
    DeriveLabel::SnapshotKey,
    DeriveLabel::PairingMailbox,
    DeriveLabel::PairingMac,
    DeriveLabel::FilePages,
    DeriveLabel::FileKeyCheck,
    DeriveLabel::KeyFileMac,
    DeriveLabel::SlotKey,
    DeriveLabel::SealEncrypt,
    DeriveLabel::SealCommit,
    DeriveLabel::StreamEncrypt,
    DeriveLabel::StreamCommit,
];

#[test]
fn derive_001() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/derive-001.json"
    ));
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 15);
    for case in cases {
        let name = case["label"].as_str().unwrap();
        let label = LABELS
            .into_iter()
            .find(|label| label.as_str() == name)
            .unwrap();
        let output = derive(&hex(&case["key"]), label, &hex(&case["context"]));
        assert_eq!(output.as_bytes().as_slice(), hex(&case["output"]), "{name}");
    }
}

#[test]
fn seal_001() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/seal-001.json"
    ));
    let made = &vector["seal"];
    let random = Fixed(RefCell::new(hex(&made["nonce"])));
    let sealed = seal(
        &key(&made["key"]),
        &hex(&made["aad"]),
        &hex(&made["plaintext"]),
        &random,
    );
    assert_eq!(sealed.unwrap(), hex(&made["sealed"]));

    let cases = vector["open"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let note = case["note"].as_str().unwrap();
        let opened = open(
            &key(&case["key"]),
            &hex(&case["aad"]),
            &hex(&case["sealed"]),
        );
        let expect = &case["expect"];
        match expect["error"].as_str() {
            None => assert_eq!(opened, Ok(hex(&expect["plaintext"])), "{note}"),
            Some("commitment") => assert_eq!(opened, Err(Error::Commitment), "{note}"),
            Some("tag") => assert_eq!(opened, Err(Error::Tag), "{note}"),
            Some(other) => panic!("unknown error {other} in {note}"),
        }
    }
}

#[test]
fn padding_001() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/padding-001.json"
    ));
    assert_eq!(vector["minimum"].as_u64(), Some(DEFAULT_PADDING_MINIMUM));
    for case in vector["cases"].as_array().unwrap() {
        let length = case["length"].as_u64().unwrap();
        assert_eq!(padme(length), case["padme"].as_u64(), "padme({length})");
        assert_eq!(
            padded_length(length, DEFAULT_PADDING_MINIMUM),
            case["padded"].as_u64(),
            "padded({length})"
        );
    }
    for case in vector["largerMinimum"].as_array().unwrap() {
        let length = case["length"].as_u64().unwrap();
        let minimum = case["minimum"].as_u64().unwrap();
        assert_eq!(
            padded_length(length, minimum),
            case["padded"].as_u64(),
            "{length}, {minimum}"
        );
    }
}

#[test]
fn fingerprints_in_grant_001() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/grant-001.json"
    ));
    for party in ["maker", "recipient"] {
        let keys = &vector[party]["keys"];
        let got = fingerprint(
            &hex(&keys["ed25519PublicKey"]).try_into().unwrap(),
            &hex(&keys["mldsa65PublicKey"]).try_into().unwrap(),
            &hex(&keys["xwingPublicKey"]).try_into().unwrap(),
        );
        assert_eq!(got.as_slice(), hex(&keys["fingerprint"]), "{party}");
    }
}

#[test]
fn slots_in_keyfile_001() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/keyfile-001.json"
    ));
    let file_id = hex(&vector["fileId"]);
    let file_key = hex(&vector["fileKey"]);
    let check = derive(&file_key, DeriveLabel::FileKeyCheck, &file_id);
    assert_eq!(check.as_bytes().as_slice(), hex(&vector["keyCheck"]));
    let mac_key = derive(&file_key, DeriveLabel::KeyFileMac, &file_id);
    assert_eq!(mac_key.as_bytes().as_slice(), hex(&vector["macKey"]));
    for slot in vector["slots"].as_array().unwrap() {
        let slot_id = hex(&slot["slotId"]);
        let context = [file_id.as_slice(), slot_id.as_slice()].concat();
        let unlock = match slot["kind"].as_u64().unwrap() {
            1 => hex(&slot["wrappingKey"]),
            2 => hex(&slot["argon2id"]),
            _ => {
                let challenge = slot_challenge(
                    &file_id.clone().try_into().unwrap(),
                    &slot_id.clone().try_into().unwrap(),
                );
                assert_eq!(challenge.as_slice(), hex(&slot["challenge"]));
                hex(&slot["response"])
            }
        };
        let slot_key = derive(&unlock, DeriveLabel::SlotKey, &context);
        assert_eq!(slot_key.as_bytes().as_slice(), hex(&slot["slotKey"]));

        // The file key sealed in the slot opens as a key.
        let random = Fixed(RefCell::new(hex(&slot["nonce"])));
        let aad = hex(&slot["aad"]);
        let sealed = seal(&slot_key, &aad, &file_key, &random).unwrap();
        assert_eq!(
            open_key(&slot_key, &aad, &sealed)
                .unwrap()
                .as_bytes()
                .as_slice(),
            file_key
        );
    }
}

#[test]
fn report_key_in_report_001() {
    let vector = vector(include_str!("../../../spec/vectors/sync/report-001.json"));
    let epoch = u32::try_from(vector["epoch"].as_u64().unwrap()).unwrap();
    let context = [hex(&vector["syncId"]), epoch.to_be_bytes().to_vec()].concat();
    let report_key = derive(
        &hex(&vector["databaseKey"]),
        DeriveLabel::ReportKey,
        &context,
    );
    assert_eq!(report_key.as_bytes().as_slice(), hex(&vector["reportKey"]));

    let label = [SignatureLabel::Report.as_str().as_bytes(), &[0]].concat();
    assert!(hex(&vector["signedMessage"]).starts_with(&label));
}

#[test]
fn pairing_in_pairing_001_and_002() {
    let scanned = vector(include_str!("../../../spec/vectors/sync/pairing-001.json"));
    let secret = hex(&scanned["secret"]);
    let mailbox = derive(&secret, DeriveLabel::PairingMailbox, &[]);
    assert_eq!(mailbox.as_bytes()[..16], hex(&scanned["mailbox"]));
    let mac_key = derive(&secret, DeriveLabel::PairingMac, &[]);
    assert_eq!(mac_key.as_bytes().as_slice(), hex(&scanned["macKey"]));
    for slot in scanned["slots"].as_array().unwrap() {
        let number = u8::try_from(slot["slot"].as_u64().unwrap()).unwrap();
        let mac = pairing_mac(&mac_key, number, &hex(&slot["payload"]));
        assert_eq!(mac.as_slice(), hex(&slot["mac"]));
    }

    let typed = vector(include_str!("../../../spec/vectors/sync/pairing-002.json"));
    let mailbox = derive(&hex(&typed["secret"]), DeriveLabel::PairingMailbox, &[]);
    assert_eq!(mailbox.as_bytes()[..16], hex(&typed["mailbox"]));
    let commit_n = labelled_hash(
        HashLabel::PairingCommit,
        &[hex(&typed["payloadN"]), hex(&typed["rN"])].concat(),
    );
    assert_eq!(commit_n.as_slice(), hex(&typed["slot1"]));
    let commit_e = labelled_hash(
        HashLabel::PairingCommit,
        &[hex(&typed["payloadE"]), hex(&typed["rE"])].concat(),
    );
    assert_eq!(commit_e.as_slice(), hex(&typed["slot2"]));
    let code = labelled_hash(
        HashLabel::PairingCode,
        &[
            commit_n.to_vec(),
            commit_e.to_vec(),
            hex(&typed["rN"]),
            hex(&typed["rE"]),
        ]
        .concat(),
    );
    let number = u32::from_be_bytes(code[..4].try_into().unwrap()) % 1_000_000;
    assert_eq!(
        format!("{number:06}"),
        typed["comparisonCode"].as_str().unwrap()
    );
}

fn key(value: &Value) -> Key {
    Key::from_bytes(hex(value).try_into().unwrap())
}

/// Parses a vector file's text.
fn vector(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// The bytes of a vector's hexadecimal string.
fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
