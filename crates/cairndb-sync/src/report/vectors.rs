//! The report and stability vectors of `spec/vectors/sync/`: `report-001` (kind `report`: a
//! report's header, content, signed message, plaintext and key, with the placeholder signature)
//! and `stability-001` to `stability-003` (kind `stability`).

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, SIGNATURE_LENGTH};
use serde_json::Value;

use super::{Content, Report, stability};
use crate::keys::EpochKeys;
use crate::padded::unpad;
use crate::testing::{hex, hex_array};

const REPORT_001: &str = include_str!("../../../../spec/vectors/sync/report-001.json");

const STABILITY: [&str; 3] = [
    include_str!("../../../../spec/vectors/sync/stability-001.json"),
    include_str!("../../../../spec/vectors/sync/stability-002.json"),
    include_str!("../../../../spec/vectors/sync/stability-003.json"),
];

fn content(value: &Value) -> Content {
    let items = value.as_array().unwrap();
    let number = |item: &Value| item.as_u64().unwrap();
    let list = |item: &Value| item.as_array().unwrap().clone();
    Content {
        fingerprint: hex_array(&items[0]),
        sequence: number(&items[1]),
        time: number(&items[2]),
        held: items[3]
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, pair)| {
                let id: [u8; 16] = hex_array(&Value::String(id.clone()));
                (id, (number(&pair[0]), hex_array(&pair[1])))
            })
            .collect(),
        heads: list(&items[4]).iter().map(hex_array).collect(),
        schema: number(&items[5]),
        quarantined: number(&items[6]),
        refused: list(&items[7]).iter().map(hex_array).collect(),
        missing: list(&items[8])
            .iter()
            .map(|pair| {
                (
                    u32::try_from(number(&pair[0])).unwrap(),
                    hex_array(&pair[1]),
                )
            })
            .collect(),
        leaving: items[9].as_bool().unwrap(),
    }
}

#[test]
fn a_report_is_built_byte_for_byte() {
    let vector: Value = serde_json::from_str(REPORT_001).unwrap();
    let sync_id = hex_array(&vector["syncId"]);
    let epoch = u32::try_from(vector["epoch"].as_u64().unwrap()).unwrap();
    let content = content(&vector["content"]);
    assert_eq!(content.encode(), hex(&vector["contentCbor"]), "content");
    assert_eq!(
        Content::decode(&content.encode()).unwrap(),
        content,
        "read back"
    );

    let report = Report::with_signature(sync_id, epoch, content, vec![0; SIGNATURE_LENGTH]);
    assert_eq!(
        report.header().to_bytes()[..],
        hex(&vector["header"]),
        "header"
    );
    assert_eq!(
        report.signed_message(),
        hex(&vector["signedMessage"]),
        "signed message"
    );
    let plaintext = report.plaintext(4096);
    assert_eq!(
        plaintext.len(),
        usize::try_from(vector["paddedLength"].as_u64().unwrap()).unwrap(),
        "padded length"
    );
    let unpadded = hex(&vector["plaintext"]);
    assert_eq!(plaintext[..unpadded.len()], unpadded, "plaintext");
    assert_eq!(unpad(&plaintext).map(<[u8]>::len), Some(unpadded.len() - 4));

    let keys = EpochKeys::new(sync_id);
    let key = Key::from_bytes(hex_array(&vector["databaseKey"]));
    assert_eq!(
        keys.report_key(&key, epoch).as_bytes(),
        &hex_array::<32>(&vector["reportKey"]),
        "report key"
    );
}

#[test]
fn stable_batches_are_computed_as_the_vectors_say() {
    for text in STABILITY {
        let vector: Value = serde_json::from_str(text).unwrap();
        let id = vector["id"].as_str().unwrap();
        let names = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect()
        };
        let numbers = |value: &Value| -> BTreeMap<String, u64> {
            value
                .as_object()
                .unwrap()
                .iter()
                .map(|(id, n)| (id.clone(), n.as_u64().unwrap()))
                .collect()
        };
        let own_ids: BTreeMap<String, Vec<String>> = names(&vector["current"])
            .into_iter()
            .map(|device| {
                let own = names(&vector["ownIds"][&device]);
                (device, own)
            })
            .collect();
        let reports: BTreeMap<String, Vec<BTreeMap<String, u64>>> = vector["reports"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(device, list)| {
                (
                    device.clone(),
                    list.as_array().unwrap().iter().map(numbers).collect(),
                )
            })
            .collect();
        let result = stability(&own_ids, &numbers(&vector["removedCutoffs"]), &reports);
        assert_eq!(result.stable, numbers(&vector["expect"]), "{id}");
    }
}
