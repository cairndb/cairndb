//! The order in which entries go again to a relay that lost them (`spec/sync.md` section 7.5).

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::super::DatabaseSync;
use super::super::tests::syncs;
use super::removes_devices;
use crate::device_list::{DeviceList, Entry, Hash, LastBatch};
use crate::protocol::codes::ErrorCode;
use crate::protocol::message::{Body, DatabaseHeads, MAX_APPEND_ENTRIES, Outcome, Value};
use crate::testing::{SYNC_ID, World};

const NONE: LastBatch = LastBatch {
    number: 0,
    hash: None,
};

/// The entries of `held` that no other of them is built on.
fn heads(held: &[Entry]) -> Vec<&Entry> {
    let is_parent = |hash: &Hash| held.iter().any(|e| e.body().parents.contains(hash));
    held.iter().filter(|e| !is_parent(&e.hash())).collect()
}

fn next_number(parents: &[&Entry]) -> u64 {
    parents.iter().map(|e| e.body().number).max().unwrap_or(0) + 1
}

/// What an honest relay took, in its order: A adds devices, then the devices rotate keys at the
/// same time as others do, and A removes one after the other. Every rotation may be signed on a
/// list that is some entries old, also from before a removal.
fn history(world: &World, devices: usize) -> Vec<Entry> {
    let mut held = vec![world.create()];
    for at in 1..devices {
        let last = held.last().unwrap();
        let add = world.add('A', World::at(at), next_number(&[last]), last);
        held.push(add);
    }
    let mut current = devices;
    let mut epochs: BTreeMap<Hash, u32> = held.iter().map(|e| (e.hash(), 1)).collect();
    let mut step = 0_usize;
    while current > 3 {
        step += 1;
        let removes = step.is_multiple_of(13);
        // Up to nine entries old, but never from before the devices were there.
        let age = if removes { 0 } else { step * 7 % 10 };
        let seen = (held.len() - age.min(held.len())).max(devices);
        let parents = heads(&held[..seen]);
        let epoch = parents.iter().map(|e| epochs[&e.hash()]).max().unwrap() + 1;
        let number = next_number(&parents);
        let entry = if removes {
            current -= 1;
            let made = world.remove('A', World::at(current), NONE, epoch, number, parents[0]);
            world.sign(
                world.device('A'),
                number,
                &parents,
                made.body().kind.clone(),
            )
        } else {
            let signer = World::at(step % (current - 1));
            let key = World::epoch_key(epoch);
            let (made, _) = world.rotate(signer, epoch, &key, number, parents[0], &[]);
            world.sign(
                world.device(signer),
                number,
                &parents,
                made.body().kind.clone(),
            )
        };
        epochs.insert(entry.hash(), epoch);
        held.push(entry);
    }
    held
}

/// What the relay with `list` answers to `entry` (6.7).
fn takes(list: &mut DeviceList, entry: &[u8]) -> Outcome {
    let decoded = Entry::decode(entry).unwrap();
    let parents = &decoded.body().parents;
    let code = if parents.iter().any(|hash| list.entry(hash).is_none()) {
        ErrorCode::UnknownParent.code()
    } else if removes_devices(&decoded) && !parents.iter().eq(list.state().heads()) {
        ErrorCode::ListChanged.code()
    } else {
        list.receive(entry).unwrap();
        0
    };
    Outcome {
        code,
        value: Value::Null,
    }
}

fn relay_holds(sync: &mut DatabaseSync, held: &[Entry]) {
    sync.relay = Some(DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: BTreeMap::new(),
        entry_heads: heads(held).iter().map(|e| e.hash()).collect(),
        reports: 0,
        snapshot: None,
    });
}

/// Wherever the backup was made, the relay takes every entry again, over several requests.
#[test]
fn the_relay_takes_every_entry_and_removal_again() {
    let world = World::with_devices(8);
    let held = history(&world, 8);
    assert!(held.len() > MAX_APPEND_ENTRIES + 1);
    let all: Vec<&Entry> = held.iter().collect();
    let restored = [1, 20, 45];
    let mut relays: Vec<DeviceList> = restored.map(|k| world.list(&all[..k])).into();
    let (_, mut a, _) = syncs(world, &all);
    for (kept, relay) in restored.into_iter().zip(&mut relays) {
        relay_holds(&mut a, &held[..kept]);
        a.send_entries_relay_lacks(&mut Vec::new());
        assert_eq!(a.outbox_entries.len(), held.len() - kept);
        while !a.outbox_entries.is_empty() {
            let count = a.outbox_entries.len().min(MAX_APPEND_ENTRIES);
            let sent = a.outbox_entries.iter().take(count);
            let results: Vec<Outcome> = sent.map(|entry| takes(relay, entry)).collect();
            assert!(results.iter().all(|r| r.code == 0), "{kept}: {results:?}");
            a.appended(count, 0, &results, 0, &mut Vec::new());
        }
        assert_eq!(relay.state().heads(), a.list.state().heads(), "{kept}");
        assert!(a.entries_relay_lost().is_empty());
    }
}

/// An entry that A signed before it heard of a removal waits in its outbox while the relay loses
/// the removal: that goes first, whichever number or hash is lower.
#[test]
fn a_lost_removal_goes_before_an_entry_that_waited() {
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let removal = world.remove('B', 'C', NONE, 2, 4, &add_c);
    let waits = world.add('A', 'D', 4, &add_c);
    let all = [&create, &add_b, &add_c, &removal, &waits];
    let (_, mut a, _) = syncs(world, &all);
    a.outbox_entries.push_back(waits.encode());
    relay_holds(&mut a, &[create, add_b, add_c]);
    let Some((Body::AppendEntries { entries, .. }, _)) = a.next_request(0) else {
        panic!("the entries go");
    };
    assert_eq!(entries, [removal.encode(), waits.encode()]);
}
