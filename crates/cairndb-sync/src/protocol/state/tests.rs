//! The sync state's encoding: vector `syncstate-001`, a round trip of every part, and the
//! encodings refused.

use std::collections::BTreeMap;

use serde_json::Value;
#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::{RemovedWork, SyncState};
use crate::cbor::Item;
use crate::error::Error;
use crate::protocol::change::{AskedChange, ChangeKind};
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{FrontierBatch, NewKeysReason, SealingHeld};

const VECTOR: &str = include_str!("../../../../../spec/vectors/sync/syncstate-001.json");

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        write!(out, "{b:02x}").unwrap();
        out
    })
}

fn fixed<const N: usize>(value: &Value) -> [u8; N] {
    hex(value.as_str().unwrap()).try_into().unwrap()
}

fn vector(value: &Value) -> BTreeMap<[u8; 16], u64> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, n)| (hex(id).try_into().unwrap(), n.as_u64().unwrap()))
        .collect()
}

fn list<T>(value: Option<&Value>, read: impl Fn(&Value) -> T) -> Vec<T> {
    value.map_or_else(Vec::new, |v| {
        v.as_array().unwrap().iter().map(read).collect()
    })
}

/// The change of devices asked for that a vector case gives.
fn change(value: &Value) -> AskedChange {
    let kind = match value["kind"].as_str().unwrap() {
        "remove" => ChangeKind::Remove,
        "leave" => ChangeKind::Leave,
        "reset" => ChangeKind::Reset,
        other => panic!("change {other}"),
    };
    let anyway = |value: &Value| value["anyway"].as_bool().unwrap();
    let removes = list(value.get("removes"), |v| (fixed(&v["device"]), anyway(v)));
    AskedChange {
        kind,
        anyway: anyway(value),
        removes: removes.into_iter().collect(),
        keep: list(value.get("keep"), fixed),
        known: list(value.get("known"), fixed),
        target: vector(&value["target"]),
        arrived: value["arrived"].as_u64().unwrap(),
        waited: vector(&value["waited"]),
    }
}

/// The state a vector case gives, its parts named as the spec names them.
fn state_of(case: &Value) -> SyncState {
    let part = |name: &str| case.get(name);
    let reason = |name: &str| match name {
        "refused" => NewKeysReason::Refused,
        "batchConflict" => NewKeysReason::BatchConflict,
        "equivocation" => NewKeysReason::Equivocation,
        "keysRefused" => NewKeysReason::KeysRefused,
        "late" => NewKeysReason::Late,
        other => panic!("reason {other}"),
    };
    let code = |name: &str| {
        (1..=31)
            .filter_map(ErrorCode::from_code)
            .find(|code| code.name() == name)
            .unwrap()
    };
    SyncState {
        created: part("created").is_some_and(|v| v.as_bool().unwrap()),
        admission: part("admission").map(|v| hex(v.as_str().unwrap())),
        target: part("target").map(vector),
        added_by: part("addedBy").map(fixed),
        added_before: part("addedBefore").map(|v| v.as_u64().unwrap()),
        paired_adds: list(part("pairedAdds"), fixed),
        outbox_entries: list(part("outboxEntries"), |v| hex(v.as_str().unwrap())),
        outbox_grants: list(part("outboxGrants"), |v| hex(v.as_str().unwrap())),
        change: part("change").map(change),
        new_keys_needed: part("newKeysNeeded").map(|v| reason(v.as_str().unwrap())),
        earlier_keys: list(part("earlierKeys"), |pair| {
            (fixed(&pair[0]), pair[1].as_u64().unwrap())
        }),
        sealing_held: part("sealingHeld").map(|held| SealingHeld {
            entries: list(held.get("entries"), fixed),
            devices: list(held.get("devices"), fixed),
            rotation: held["rotation"].as_bool().unwrap(),
            error: code(held["error"].as_str().unwrap()),
        }),
        started_from: part("startedFrom")
            .map(|from| (fixed(&from["snapshotId"]), vector(&from["versionVector"]))),
        started_broken: part("startedBroken").is_some_and(|v| v.as_bool().unwrap()),
        snapshot_tried: part("snapshotTried").is_some_and(|v| v.as_bool().unwrap()),
        removed_work: part("removedWork").map_or_else(BTreeMap::new, |map| {
            let ids = map.as_object().unwrap().iter();
            ids.map(|(id, work)| {
                let work = RemovedWork {
                    cutoff: work[0].as_u64().unwrap(),
                    bytes: work[1].as_u64().unwrap(),
                };
                (hex(id).try_into().unwrap(), work)
            })
            .collect()
        }),
        recovering: part("recovering").is_some_and(|v| v.as_bool().unwrap()),
        compacted: part("compacted").map_or_else(BTreeMap::new, |map| {
            map.as_object()
                .unwrap()
                .iter()
                .map(|(id, batch)| {
                    let batch = FrontierBatch {
                        number: batch[0].as_u64().unwrap(),
                        last_write: batch[1].as_u64().unwrap(),
                    };
                    (hex(id).try_into().unwrap(), batch)
                })
                .collect()
        }),
    }
}

#[test]
fn the_vector_is_written_and_read_byte_for_byte() {
    let vector: Value = serde_json::from_str(VECTOR).unwrap();
    assert_eq!(vector["kind"], "syncState");
    for case in vector["cases"].as_array().unwrap() {
        let name = &case["name"];
        let state = state_of(&case["state"]);
        let bytes = hex(case["cbor"].as_str().unwrap());
        assert_eq!(to_hex(&state.encode()), to_hex(&bytes), "{name}");
        assert_eq!(SyncState::decode(&bytes), Ok(state), "{name}");
    }
}

#[test]
fn every_part_goes_round_and_back() {
    let vector: Value = serde_json::from_str(VECTOR).unwrap();
    let full = state_of(&vector["cases"][2]["state"]);
    // Each part alone, and with the others: none hides another.
    let parts: Vec<SyncState> = vec![
        SyncState {
            created: true,
            ..SyncState::default()
        },
        SyncState {
            target: Some(BTreeMap::new()),
            ..SyncState::default()
        },
        SyncState {
            sealing_held: Some(SealingHeld {
                entries: Vec::new(),
                devices: Vec::new(),
                rotation: true,
                error: ErrorCode::BadSignature,
            }),
            ..SyncState::default()
        },
        SyncState {
            started_from: Some(([1; 16], BTreeMap::new())),
            ..SyncState::default()
        },
        full,
    ];
    for state in parts {
        assert_eq!(
            SyncState::decode(&state.encode()),
            Ok(state.clone()),
            "{state:?}"
        );
    }
    for reason in [
        NewKeysReason::Refused,
        NewKeysReason::BatchConflict,
        NewKeysReason::Equivocation,
        NewKeysReason::KeysRefused,
        NewKeysReason::Late,
    ] {
        let state = SyncState {
            new_keys_needed: Some(reason),
            ..SyncState::default()
        };
        assert_eq!(SyncState::decode(&state.encode()), Ok(state));
    }
}

/// The CBOR of a map of `pairs`.
fn map(pairs: Vec<(u64, Item)>) -> Vec<u8> {
    let pairs = pairs.into_iter();
    Item::Map(
        pairs
            .map(|(key, item)| (Item::Unsigned(key), item))
            .collect(),
    )
    .encode()
}

/// A change asked for has a known kind, its devices in order, and only the lists its kind has.
#[test]
fn a_change_in_another_form_is_refused() {
    let asked = |kind, devices: &[u8], known: &[u8]| {
        let list =
            |ids: &[u8]| Item::Array(ids.iter().map(|&b| Item::Bytes(vec![b; 32])).collect());
        Item::Array(vec![
            Item::Unsigned(kind),
            Item::Bool(false),
            list(devices),
            list(known),
        ])
    };
    for (change, why) in [
        (asked(4, &[], &[]), "an unknown kind of change"),
        (asked(1, &[], &[]), "a removal of no device"),
        (asked(2, &[1], &[]), "a leave that names a device"),
        (asked(1, &[2, 1], &[]), "devices out of order"),
        (asked(3, &[1], &[]), "a reset with no known device"),
    ] {
        let bytes = map(vec![(9, change)]);
        assert_eq!(SyncState::decode(&bytes), Err(Error::Malformed), "{why}");
    }
}

#[test]
fn other_encodings_are_refused() {
    let bytes32 = Item::Bytes(vec![1; 32]);
    for (bytes, why) in [
        (Item::Array(Vec::new()).encode(), "not a map"),
        (
            map(vec![(19, Item::Null)]),
            "a key this version does not know",
        ),
        (
            map(vec![(1, Item::Bool(false))]),
            "created written as false",
        ),
        (
            map(vec![(15, Item::Bool(false))]),
            "startedBroken written as false",
        ),
        (
            map(vec![(18, Item::Bool(false))]),
            "recovering written as false",
        ),
        (
            map(vec![(6, Item::Array(Vec::new()))]),
            "an empty list written",
        ),
        (
            map(vec![(14, Item::Map(Vec::new()))]),
            "an empty frontier written",
        ),
        (
            map(vec![(17, Item::Map(Vec::new()))]),
            "no removed work written",
        ),
        (
            map(vec![(4, Item::Bytes(vec![1; 31]))]),
            "addedBy of 31 bytes",
        ),
        (
            map(vec![(10, Item::Unsigned(7))]),
            "an unknown reason for new keys",
        ),
        (map(vec![(10, Item::Unsigned(0))]), "reason 0"),
        (
            map(vec![(
                12,
                Item::Array(vec![
                    Item::Array(Vec::new()),
                    Item::Array(Vec::new()),
                    Item::Bool(false),
                    Item::Unsigned(99),
                ]),
            )]),
            "an unknown error code",
        ),
        (
            map(vec![(11, Item::Array(vec![Item::Array(vec![bytes32])]))]),
            "an earlier key with no sequence",
        ),
        (
            {
                let mut bytes = map(vec![(1, Item::Bool(true))]);
                bytes.push(0);
                bytes
            },
            "bytes after the map",
        ),
    ] {
        assert_eq!(SyncState::decode(&bytes), Err(Error::Malformed), "{why}");
    }
    // Keys out of order are refused by the reader.
    assert_eq!(
        SyncState::decode(&hex("a20ff501f5")),
        Err(Error::Malformed),
        "keys out of order"
    );
}
