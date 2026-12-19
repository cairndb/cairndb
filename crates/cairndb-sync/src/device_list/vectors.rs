//! The device list vectors `devicelist-001` to `devicelist-035` (`spec/vectors/sync/README.md`,
//! kind `deviceList`). Their entries are abstract: names stand for fingerprints, device ids and
//! batch hashes, signatures are placeholders, and each entry's hash is given, so they run on the
//! rules directly ([`Graph`](super::graph::Graph)). Each step's entries are given in several
//! random orders, and every order must reach the step's `expect`.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::graph::{Action, Node, Signer};
use super::state::State;
use super::testing::{Feed, Random};
use crate::error::Error;

/// The orders each step is tried in.
const ORDERS: u64 = 8;

const VECTORS: [(&str, &str); 35] = [
    (
        "devicelist-001",
        include_str!("../../../../spec/vectors/sync/devicelist-001.json"),
    ),
    (
        "devicelist-002",
        include_str!("../../../../spec/vectors/sync/devicelist-002.json"),
    ),
    (
        "devicelist-003",
        include_str!("../../../../spec/vectors/sync/devicelist-003.json"),
    ),
    (
        "devicelist-004",
        include_str!("../../../../spec/vectors/sync/devicelist-004.json"),
    ),
    (
        "devicelist-005",
        include_str!("../../../../spec/vectors/sync/devicelist-005.json"),
    ),
    (
        "devicelist-006",
        include_str!("../../../../spec/vectors/sync/devicelist-006.json"),
    ),
    (
        "devicelist-007",
        include_str!("../../../../spec/vectors/sync/devicelist-007.json"),
    ),
    (
        "devicelist-008",
        include_str!("../../../../spec/vectors/sync/devicelist-008.json"),
    ),
    (
        "devicelist-009",
        include_str!("../../../../spec/vectors/sync/devicelist-009.json"),
    ),
    (
        "devicelist-010",
        include_str!("../../../../spec/vectors/sync/devicelist-010.json"),
    ),
    (
        "devicelist-011",
        include_str!("../../../../spec/vectors/sync/devicelist-011.json"),
    ),
    (
        "devicelist-012",
        include_str!("../../../../spec/vectors/sync/devicelist-012.json"),
    ),
    (
        "devicelist-013",
        include_str!("../../../../spec/vectors/sync/devicelist-013.json"),
    ),
    (
        "devicelist-014",
        include_str!("../../../../spec/vectors/sync/devicelist-014.json"),
    ),
    (
        "devicelist-015",
        include_str!("../../../../spec/vectors/sync/devicelist-015.json"),
    ),
    (
        "devicelist-016",
        include_str!("../../../../spec/vectors/sync/devicelist-016.json"),
    ),
    (
        "devicelist-017",
        include_str!("../../../../spec/vectors/sync/devicelist-017.json"),
    ),
    (
        "devicelist-018",
        include_str!("../../../../spec/vectors/sync/devicelist-018.json"),
    ),
    (
        "devicelist-019",
        include_str!("../../../../spec/vectors/sync/devicelist-019.json"),
    ),
    (
        "devicelist-020",
        include_str!("../../../../spec/vectors/sync/devicelist-020.json"),
    ),
    (
        "devicelist-021",
        include_str!("../../../../spec/vectors/sync/devicelist-021.json"),
    ),
    (
        "devicelist-022",
        include_str!("../../../../spec/vectors/sync/devicelist-022.json"),
    ),
    (
        "devicelist-023",
        include_str!("../../../../spec/vectors/sync/devicelist-023.json"),
    ),
    (
        "devicelist-024",
        include_str!("../../../../spec/vectors/sync/devicelist-024.json"),
    ),
    (
        "devicelist-025",
        include_str!("../../../../spec/vectors/sync/devicelist-025.json"),
    ),
    (
        "devicelist-026",
        include_str!("../../../../spec/vectors/sync/devicelist-026.json"),
    ),
    (
        "devicelist-027",
        include_str!("../../../../spec/vectors/sync/devicelist-027.json"),
    ),
    (
        "devicelist-028",
        include_str!("../../../../spec/vectors/sync/devicelist-028.json"),
    ),
    (
        "devicelist-029",
        include_str!("../../../../spec/vectors/sync/devicelist-029.json"),
    ),
    (
        "devicelist-030",
        include_str!("../../../../spec/vectors/sync/devicelist-030.json"),
    ),
    (
        "devicelist-031",
        include_str!("../../../../spec/vectors/sync/devicelist-031.json"),
    ),
    (
        "devicelist-032",
        include_str!("../../../../spec/vectors/sync/devicelist-032.json"),
    ),
    (
        "devicelist-033",
        include_str!("../../../../spec/vectors/sync/devicelist-033.json"),
    ),
    (
        "devicelist-034",
        include_str!("../../../../spec/vectors/sync/devicelist-034.json"),
    ),
    (
        "devicelist-035",
        include_str!("../../../../spec/vectors/sync/devicelist-035.json"),
    ),
];

#[test]
fn every_device_list_vector() {
    for (id, text) in VECTORS {
        let vector: Value = serde_json::from_str(text).unwrap();
        assert_eq!(vector["id"], id);
        run(id, &vector);
    }
}

fn run(id: &str, vector: &Value) {
    let names = Names::of(vector);
    let entries: BTreeMap<String, (Node, bool)> = vector["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| (text(&entry["name"]), names.node(entry)))
        .collect();
    let snapshots: Vec<(String, Fingerprint)> = vector
        .get("snapshots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| (text(&s["name"]), fingerprint(&text(&s["signer"]))))
        .collect();

    let mut held: Vec<String> = Vec::new();
    for (step, value) in (0_u64..).zip(vector["steps"].as_array().unwrap()) {
        held.extend(value["add"].as_array().unwrap().iter().map(text));
        for order in 0..ORDERS {
            let mut given = held.clone();
            Random::new(order * 1000 + step).shuffle(&mut given);
            let mut feed = Feed::default();
            for name in &given {
                let (node, passes) = entries[name].clone();
                feed.give(node, passes);
            }
            let got = names.expect_of(feed.graph.state(), &feed.refused, &snapshots);
            assert_eq!(
                got, value["expect"],
                "{id} step {step}, entries given in the order {given:?}"
            );
        }
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn fingerprint(name: &str) -> Fingerprint {
    Sha256::digest(format!("device {name}")).into()
}

fn device_id(name: &str) -> DeviceId {
    Sha256::digest(format!("device id {name}"))[..16]
        .try_into()
        .unwrap()
}

fn batch_hash(label: &str) -> Hash {
    Sha256::digest(format!("batch {label}")).into()
}

fn hash(value: &Value) -> Hash {
    let hex = value.as_str().unwrap();
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

/// The names a vector uses, and the bytes that stand for them.
struct Names {
    entries: BTreeMap<Hash, String>,
    entry_hashes: BTreeMap<String, Hash>,
    devices: BTreeMap<Fingerprint, String>,
    ids: BTreeMap<DeviceId, String>,
    batches: BTreeMap<Hash, String>,
}

impl Names {
    fn of(vector: &Value) -> Self {
        let mut names = Self {
            entries: BTreeMap::new(),
            entry_hashes: BTreeMap::new(),
            devices: BTreeMap::new(),
            ids: BTreeMap::new(),
            batches: BTreeMap::new(),
        };
        for entry in vector["entries"].as_array().unwrap() {
            let name = text(&entry["name"]);
            names.entries.insert(hash(&entry["hash"]), name.clone());
            names.entry_hashes.insert(name, hash(&entry["hash"]));
            let keep = entry.get("keep").and_then(Value::as_array);
            let devices = ["signer", "device"]
                .iter()
                .filter_map(|key| entry.get(*key))
                .chain(keep.into_iter().flatten())
                .filter_map(Value::as_str);
            for device in devices {
                names.devices.insert(fingerprint(device), device.to_owned());
            }
            for id in entry
                .get("ids")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                names.ids.insert(device_id(&text(id)), text(id));
            }
            let cutoffs = entry.get("cutoffs").and_then(Value::as_object);
            for (id, cutoff) in cutoffs.into_iter().flatten() {
                names.ids.insert(device_id(id), id.clone());
                if let Some(label) = cutoff[1].as_str() {
                    names.batches.insert(batch_hash(label), label.to_owned());
                }
            }
        }
        names
    }

    /// The node an abstract entry stands for, and whether its identity grant passes.
    fn node(&self, entry: &Value) -> (Node, bool) {
        let ids = || -> Vec<DeviceId> {
            let ids = entry["ids"].as_array().unwrap();
            ids.iter().map(|id| device_id(&text(id))).collect()
        };
        let cutoffs = || -> BTreeMap<DeviceId, LastBatch> {
            let cutoffs = entry["cutoffs"].as_object().unwrap();
            cutoffs
                .iter()
                .map(|(id, cutoff)| {
                    let batch = LastBatch {
                        number: cutoff[0].as_u64().unwrap(),
                        hash: cutoff[1].as_str().map(batch_hash),
                    };
                    (device_id(id), batch)
                })
                .collect()
        };
        let device = || fingerprint(entry["device"].as_str().unwrap());
        let epoch = || entry["epoch"].as_u64().map(|e| u32::try_from(e).unwrap());
        let action = match entry["kind"].as_str().unwrap() {
            "create" => Action::Create {
                device: device(),
                ids: ids(),
            },
            "addDevice" => Action::AddDevice {
                device: device(),
                ids: ids(),
            },
            "removeDevice" => Action::RemoveDevice {
                device: device(),
                cutoffs: cutoffs(),
                epoch: epoch(),
            },
            "rotate" => Action::Rotate {
                epoch: epoch().unwrap(),
            },
            "reset" => Action::Reset {
                keep: entry["keep"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|d| fingerprint(d.as_str().unwrap()))
                    .collect(),
                cutoffs: cutoffs(),
                epoch: epoch().unwrap(),
            },
            kind => panic!("unknown kind {kind}"),
        };
        let mut parents: Vec<Hash> = entry["parents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| self.entry_hashes[p.as_str().unwrap()])
            .collect();
        parents.sort_unstable();
        let signer = match entry["signer"].as_str().unwrap() {
            "identity" => Signer::Identity,
            device => Signer::Device(fingerprint(device)),
        };
        let node = Node {
            hash: hash(&entry["hash"]),
            number: entry["number"].as_u64().unwrap(),
            parents,
            signer,
            action,
        };
        let grant_passes = entry.get("identityGrant").and_then(Value::as_bool) != Some(false);
        (node, grant_passes)
    }

    /// The state, in the vector's `expect` form.
    fn expect_of(
        &self,
        state: &State,
        refused: &BTreeMap<Hash, Error>,
        snapshots: &[(String, Fingerprint)],
    ) -> Value {
        let devices = |set: &BTreeSet<Fingerprint>| -> Vec<String> {
            let mut out: Vec<String> = set.iter().map(|d| self.devices[d].clone()).collect();
            out.sort();
            out
        };
        let entries = |set: &BTreeSet<Hash>| -> Vec<String> {
            let mut out: Vec<String> = set.iter().map(|h| self.entries[h].clone()).collect();
            out.sort();
            out
        };
        let refused: serde_json::Map<String, Value> = refused
            .iter()
            .map(|(hash, error)| (self.entries[hash].clone(), Value::from(error.name())))
            .collect();
        let ids: serde_json::Map<String, Value> = state
            .ids
            .iter()
            .map(|(device, ids)| {
                let mut ids: Vec<String> = ids.iter().map(|id| self.ids[id].clone()).collect();
                ids.sort();
                (self.devices[device].clone(), Value::from(ids))
            })
            .collect();
        let cutoffs: serde_json::Map<String, Value> = state
            .cutoffs
            .iter()
            .map(|(id, cutoff)| {
                let mut labels: Vec<String> = cutoff
                    .hashes
                    .iter()
                    .map(|h| self.batches[h].clone())
                    .collect();
                labels.sort();
                let hash = match labels.as_slice() {
                    [] => Value::Null,
                    [one] => Value::from(one.clone()),
                    _ => Value::from(labels),
                };
                (
                    self.ids[id].clone(),
                    serde_json::json!([cutoff.number, hash]),
                )
            })
            .collect();
        let added_by_removed: serde_json::Map<String, Value> = state
            .added_by_removed
            .iter()
            .map(|(device, added)| (self.devices[device].clone(), Value::from(devices(added))))
            .collect();
        let epoch = state.epoch.map_or(Value::Null, |epoch| {
            serde_json::json!({ "number": epoch.number, "entry": self.entries[&epoch.entry] })
        });
        let heads: Vec<String> = state
            .heads
            .iter()
            .map(|h| self.entries[h].clone())
            .collect();
        let mut expect = serde_json::json!({
            "current": devices(&state.current),
            "removed": devices(&state.removed),
            "void": entries(&state.void),
            "refused": refused,
            "ids": ids,
            "cutoffs": cutoffs,
            "superseded": entries(&state.superseded),
            "untrusted": entries(&state.untrusted),
            "epoch": epoch,
            "needsRotation": state.needs_rotation,
            "needsReset": state.needs_reset,
            "resetAdvised": state.reset_advised,
            "addedByRemoved": added_by_removed,
            "heads": heads,
        });
        if !snapshots.is_empty() {
            // Through the snapshot rules, for a device that holds every batch the frontiers
            // name: an empty frontier and no batch held stand for that.
            let held: BTreeMap<(crate::device_list::DeviceId, u64), crate::batch::Link> =
                BTreeMap::new();
            let frontier = crate::snapshot::Frontier::new();
            let mut counting: Vec<String> = snapshots
                .iter()
                .filter(|(_, signer)| crate::snapshot::counts(signer, &frontier, state, &held))
                .map(|(name, _)| name.clone())
                .collect();
            counting.sort();
            expect["countingSnapshots"] = Value::from(counting);
        }
        expect
    }
}
