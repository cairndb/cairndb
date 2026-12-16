//! The pairing vectors of `spec/vectors/sync/`: `pairing-001` (kind `pairingScan`: a scanned
//! code's bytes, mailbox id and MAC key, and the bodies of slots 1 and 2) and `pairing-002` (kind
//! `pairingTyped`: reading a typed code, its mailbox id, the four slots and the comparison code).
//! Each is built from its inputs and compared byte for byte.

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::Key;
use serde_json::Value;

use super::{
    Answer, Facts, ScannedCode, TypedCode, commitment, comparison_code, device_payload,
    open_commitment, open_slot_body, opening, read_device_payload, slot_body,
};
use crate::testing::{hex, hex_array};

const PAIRING_001: &str = include_str!("../../../../spec/vectors/sync/pairing-001.json");
const PAIRING_002: &str = include_str!("../../../../spec/vectors/sync/pairing-002.json");

#[test]
fn a_scanned_code_and_its_slots_in_pairing_001() {
    let vector: Value = serde_json::from_str(PAIRING_001).unwrap();
    let code = ScannedCode::from_secret(
        Key::from_bytes(hex_array(&vector["secret"])),
        hex_array(&vector["syncId"]),
        hex_array(&vector["identity"]),
    );
    assert_eq!(code.encode(), hex(&vector["code"]));
    let read = ScannedCode::read(&hex(&vector["code"])).unwrap();
    assert_eq!(read.encode(), code.encode());
    assert_eq!(code.mailbox().to_vec(), hex(&vector["mailbox"]));
    let mac_key = code.mac_key();
    assert_eq!(mac_key.as_bytes().to_vec(), hex(&vector["macKey"]));

    let slots = vector["slots"].as_array().unwrap();
    for slot in slots {
        let number = u8::try_from(slot["slot"].as_u64().unwrap()).unwrap();
        let payload = hex(&slot["payload"]);
        let body = hex(&slot["body"]);
        assert_eq!(slot_body(&mac_key, number, &payload), body);
        assert_eq!(open_slot_body(&mac_key, number, &body), Some(payload));
        // The MAC binds the slot: a body moved to the other slot is ignored.
        assert_eq!(open_slot_body(&mac_key, 3 - number, &body), None);
        let mut changed = body.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(open_slot_body(&mac_key, number, &changed), None);
    }
    let keys = read_device_payload(&hex(&slots[0]["payload"])).unwrap();
    assert_eq!(device_payload(&keys), hex(&slots[0]["payload"]));
    let answer = Answer::read(&hex(&slots[1]["payload"])).unwrap();
    assert_eq!(answer.encode(), hex(&slots[1]["payload"]));
}

#[test]
fn a_typed_code_and_its_slots_in_pairing_002() {
    let vector: Value = serde_json::from_str(PAIRING_002).unwrap();
    for reading in vector["readings"].as_array().unwrap() {
        let text = reading["text"].as_str().unwrap();
        match reading.get("secret") {
            Some(secret) => {
                let code = TypedCode::read(text).unwrap();
                let number = u64::from_be_bytes(hex_array(secret));
                assert_eq!(code.text(), TypedCode::from_number_for_test(number).text());
            }
            None => {
                assert_eq!(
                    TypedCode::read(text).unwrap_err().name(),
                    reading["error"].as_str().unwrap(),
                    "{text}"
                );
            }
        }
    }
    let code = TypedCode::read(vector["code"].as_str().unwrap()).unwrap();
    assert_eq!(code.text(), vector["code"].as_str().unwrap());
    let secret = u64::from_be_bytes(hex_array(&vector["secret"]));
    assert_eq!(TypedCode::from_number_for_test(secret).text(), code.text());
    assert_eq!(code.mailbox().to_vec(), hex(&vector["mailbox"]));

    let (payload_n, r_n) = (hex(&vector["payloadN"]), hex_array(&vector["rN"]));
    let (payload_e, r_e) = (hex(&vector["payloadE"]), hex_array(&vector["rE"]));
    let commit_n = commitment(&payload_n, &r_n);
    let commit_e = commitment(&payload_e, &r_e);
    assert_eq!(commit_n.to_vec(), hex(&vector["slot1"]));
    assert_eq!(commit_e.to_vec(), hex(&vector["slot2"]));
    assert_eq!(opening(&payload_n, &r_n), hex(&vector["slot3"]));
    assert_eq!(opening(&payload_e, &r_e), hex(&vector["slot4"]));
    assert_eq!(
        open_commitment(&hex(&vector["slot3"]), &commit_n),
        Some((payload_n.clone(), r_n))
    );
    // An opening checked against the other side's commitment fails.
    assert_eq!(open_commitment(&hex(&vector["slot3"]), &commit_e), None);
    assert_eq!(
        comparison_code(&commit_n, &commit_e, &r_n, &r_e),
        vector["comparisonCode"].as_str().unwrap()
    );
    let keys = read_device_payload(&payload_n).unwrap();
    assert_eq!(device_payload(&keys), payload_n);
    let facts = Facts::read(&payload_e).unwrap();
    assert_eq!(facts.encode(), payload_e);
    // Each payload is refused as the other's.
    assert!(Facts::read(&payload_n).is_err());
    assert!(read_device_payload(&payload_e).is_err());
}
