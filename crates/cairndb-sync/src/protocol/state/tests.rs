//! The sync state's encoding: vector `syncstate-001`, a round trip of every part, and the
//! encodings refused.

use std::collections::BTreeMap;

use serde_json::Value;
#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::{RelayFaults, RemovedWork, SyncState};
use crate::cbor::Item;
use crate::error::Error;
use crate::protocol::change::{AskedChange, ChangeKind};
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{NewKeysReason, SealingHeld};
use crate::protocol::status::Notice;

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
        leaves_out: value["leavesOut"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(device, n)| (hex(device).try_into().unwrap(), n.as_u64().unwrap()))
            .collect(),
        undoes: list(value.get("undoes"), |v| {
            (fixed(&v["device"]), fixed(&v["by"]))
        }),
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
        "idNotOwned" => NewKeysReason::IdNotOwned,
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
        gave_up_at: list(part("gaveUpAt"), |at| at.as_u64().unwrap()),
        recovering: part("recovering").is_some_and(|v| v.as_bool().unwrap()),
        notices: list(part("notices"), |notice| {
            let device = fixed(&notice["device"]);
            match notice["kind"].as_str().unwrap() {
                "batchesLeftOut" => Notice::BatchesLeftOut {
                    device,
                    batches: notice["batches"].as_u64().unwrap(),
                },
                "removalUndone" => Notice::RemovalUndone {
                    device,
                    by: fixed(&notice["by"]),
                },
                other => panic!("notice {other}"),
            }
        }),
        own_removals: list(part("ownRemovals"), fixed),
        left_ids: part("leftIds").map_or_else(BTreeMap::new, vector),
        relay_faults: part("relayFaults").map_or_else(BTreeMap::new, |map| {
            let ids = map.as_object().unwrap().iter();
            ids.map(|(id, faults)| {
                let faults = RelayFaults {
                    number: faults[0].as_u64().unwrap(),
                    times: faults[1].as_u64().unwrap(),
                };
                (hex(id).try_into().unwrap(), faults)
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
    let full = state_of(&vector["cases"][3]["state"]);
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
        NewKeysReason::IdNotOwned,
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
    let bytes32 = |b: u8| Item::Bytes(vec![b; 32]);
    let list = |ids: &[u8]| Item::Array(ids.iter().map(|&b| bytes32(b)).collect());
    let asked = |kind, removes: &[u8], known: &[u8], left_out: &[u8], undoes: &[[u8; 2]]| {
        let removes = removes.iter().map(|&b| (bytes32(b), Item::Bool(false)));
        let left_out = left_out.iter().map(|&b| (bytes32(b), Item::Unsigned(1)));
        Item::Array(vec![
            Item::Unsigned(kind),
            Item::Bool(false),
            Item::Map(removes.collect()),
            list(&[]),
            list(known),
            Item::Map(Vec::new()),
            Item::Unsigned(0),
            Item::Map(Vec::new()),
            Item::Map(left_out.collect()),
            Item::Array(undoes.iter().map(|pair| list(pair)).collect()),
        ])
    };
    for (change, why) in [
        (asked(1, &[1], &[], &[1], &[]), "a removal"),
        (asked(2, &[], &[], &[], &[]), "a leave"),
        (asked(3, &[1], &[1, 2], &[1], &[[1, 2], [2, 1]]), "a reset"),
    ] {
        let bytes = map(vec![(9, change)]);
        let state = SyncState::decode(&bytes).expect(why);
        assert_eq!(state.encode(), bytes, "{why}");
    }
    for (change, why) in [
        (asked(4, &[], &[], &[], &[]), "an unknown kind of change"),
        (asked(1, &[], &[], &[], &[]), "a removal of no device"),
        (asked(2, &[1], &[], &[], &[]), "a leave that names a device"),
        (asked(2, &[], &[], &[1], &[]), "a leave that leaves out"),
        (asked(3, &[], &[2, 1], &[], &[]), "devices out of order"),
        (asked(3, &[1], &[], &[], &[]), "a reset, no known device"),
        (asked(1, &[1], &[], &[], &[[1, 2]]), "a removal that undoes"),
        (
            asked(3, &[], &[1], &[], &[[2, 1], [1, 2]]),
            "undone removals out of order",
        ),
    ] {
        let bytes = map(vec![(9, change)]);
        assert_eq!(SyncState::decode(&bytes), Err(Error::Malformed), "{why}");
    }
}

/// A state a build before the first release wrote: a part and a reason nothing uses any more.
#[test]
fn parts_no_longer_used_are_read() {
    let old = map(vec![
        (1, Item::Bool(true)),
        (10, Item::Unsigned(5)),
        (14, Item::Map(vec![(Item::Bytes(vec![1; 16]), Item::Null)])),
    ]);
    let state = SyncState::decode(&old).unwrap();
    assert!(state.created);
    assert_eq!(state.new_keys_needed, Some(NewKeysReason::IdNotOwned));
    assert_eq!(SyncState::decode(&state.encode()), Ok(state));
}

/// A change asked for as builds before the first release wrote it, without the last two parts:
/// they are read as empty.
#[test]
fn a_change_without_what_it_leaves_out_is_read() {
    let vector: Value = serde_json::from_str(VECTOR).unwrap();
    for case in 3..=6 {
        let state = state_of(&vector["cases"][case]["state"]);
        let asked = &state.change.expect("a change");
        let Item::Array(mut parts) = asked.item() else {
            panic!("a change is a list");
        };
        parts.truncate(8);
        let old = map(vec![(9, Item::Array(parts.clone()))]);
        let read = SyncState::decode(&old).unwrap().change.unwrap();
        let expected = AskedChange {
            leaves_out: BTreeMap::new(),
            undoes: Vec::new(),
            ..asked.clone()
        };
        assert_eq!(read, expected);
        parts.push(Item::Map(Vec::new()));
        let bytes = map(vec![(9, Item::Array(parts))]);
        assert_eq!(SyncState::decode(&bytes), Err(Error::Malformed), "nine");
    }
}

#[test]
fn other_encodings_are_refused() {
    let bytes32 = Item::Bytes(vec![1; 32]);
    for (bytes, why) in [
        (Item::Array(Vec::new()).encode(), "not a map"),
        (
            map(vec![(22, Item::Null)]),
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
            map(vec![(19, Item::Array(Vec::new()))]),
            "no notice written",
        ),
        (
            map(vec![(
                19,
                Item::Array(vec![Item::Array(vec![
                    Item::Unsigned(3),
                    bytes32.clone(),
                    Item::Unsigned(1),
                ])]),
            )]),
            "an unknown kind of notice",
        ),
        (
            map(vec![(6, Item::Array(Vec::new()))]),
            "an empty list written",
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
