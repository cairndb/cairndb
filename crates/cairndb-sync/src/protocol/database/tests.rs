//! Tests of what reports and the lifetime steps do inside one database's sync, with devices
//! A, B and C of the shared test world: a report read out of order, a report that refuses
//! this device's id, a key granted to a device whose report lacks it, and `conflict` bytes
//! that lead to new keys. Whole devices against a relay are in `tests/protocol.rs`.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{PrivateKeys, Seeds, make_grant};

use super::{DatabaseSync, Session, Stored};
use crate::batch::{OwnChain, test_transaction};
use crate::device_list::{DeviceId, Entry};
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::options::SyncOptions;
use crate::protocol::status::Notice;
use crate::testing::{A_ID, SYNC_ID, World};

/// A's and B's syncs of a list where A created the database and added B and C, each holding
/// the grants of epoch 1, and the world that made them. A's and B's keys move into the syncs:
/// the world's keys for A and B are spare ones after this, so the tests read the syncs'.
fn two() -> (World, DatabaseSync, DatabaseSync) {
    let mut world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let entries: Vec<Vec<u8>> = [&create, &add_b, &add_c]
        .iter()
        .map(|entry| entry.encode())
        .collect();
    let grant = |to: char| {
        make_grant(
            &SYNC_ID,
            1,
            &World::epoch_key(1),
            world.device(to).public_keys(),
            world.device('A'),
            &world.random,
        )
        .unwrap()
    };
    let grants = [grant('A'), grant('B')];
    let sync = |world: &mut World, at: usize, ids, grant: &Vec<u8>| {
        let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        let device = std::mem::replace(&mut world.devices[at], spare);
        let stored = Stored {
            sync_id: SYNC_ID,
            identity: world.identity.public_keys().fingerprint(),
            device,
            device_ids: ids,
            entries: entries.clone(),
            grants: vec![grant.clone()],
            batches: Vec::new(),
            version_vector: BTreeMap::new(),
            chains: Vec::new(),
            unacknowledged: Vec::new(),
            created: true,
            admission: None,
            target: None,
            outbox_entries: Vec::new(),
            outbox_grants: Vec::new(),
            report_sequence: 0,
            reports: Vec::new(),
            previous_device: None,
            leaving: false,
            new_keys_needed: None,
            earlier_keys: Vec::new(),
        };
        let mut sync = DatabaseSync::resume(stored, SyncOptions::default()).unwrap();
        sync.session = Session::Open;
        sync.core_state(1, 0, Vec::new());
        sync
    };
    let b_id = world.id('B');
    let a = sync(&mut world, 0, vec![A_ID], &grants[0]);
    let b = sync(&mut world, 1, vec![b_id], &grants[1]);
    (world, a, b)
}

/// The relay's answer for an item it stored.
fn stored() -> crate::protocol::message::Outcome {
    crate::protocol::message::Outcome {
        code: 0,
        value: crate::protocol::message::Value::Uint(0),
    }
}

/// Batch 1 under `id`, signed by `keys` and sealed under epoch 1, as `sync` would read it.
fn sealed_under(world: &World, sync: &DatabaseSync, id: DeviceId, keys: &PrivateKeys) -> Vec<u8> {
    let (batch, _) = OwnChain::new(id)
        .sign_next(
            SYNC_ID,
            vec![test_transaction(id, 1, 2)],
            keys,
            &world.random,
        )
        .unwrap();
    let key = sync.keys.batch_key(&World::epoch_key(1), 1);
    batch.seal(1, &key, 4_096, &world.random).unwrap()
}

/// A report of `sync` at `now`, as it would send it.
fn report(world: &World, sync: &mut DatabaseSync, now: u64) -> Vec<u8> {
    sync.reports.wanted = true;
    sync.reports.last_made = None;
    let mut out = Vec::new();
    sync.make_reports_and_grants(now, &world.random, &mut out)
        .unwrap();
    assert!(matches!(out[..], [Action::ReportSequence { sequence, .. }] if sequence >= now));
    sync.take_report().expect("a report")
}

#[test]
fn an_older_report_than_one_read_is_a_fork_suspected() {
    let (world, mut a, mut b) = two();
    let older = report(&world, &mut b, 1_000);
    let newer = report(&world, &mut b, 2_000);
    let mut out = Vec::new();
    a.on_reports(std::slice::from_ref(&newer), &mut out);
    assert_eq!(
        out,
        [Action::StoreReport {
            sync_id: SYNC_ID,
            report: newer.clone(),
        }]
    );
    let b_fingerprint = b.fingerprint;
    let b_status = |a: &DatabaseSync| {
        a.status(crate::protocol::State::Syncing)
            .devices
            .into_iter()
            .find(|d| d.fingerprint == b_fingerprint)
            .unwrap()
    };
    assert_eq!(b_status(&a).report_time, Some(2_000));
    // The same report again changes nothing; an older one is a fork the relay shows (8.1).
    a.on_reports(&[newer], &mut out);
    assert_eq!(a.notices, []);
    a.on_reports(&[older], &mut out);
    assert_eq!(
        a.notices,
        [Notice::ForkSuspected {
            device: b_fingerprint
        }]
    );
    assert_eq!(b_status(&a).report_time, Some(2_000));
}

#[test]
fn a_report_that_refuses_this_devices_id_asks_for_new_keys() {
    let (world, mut a, mut b) = two();
    b.core_state(1, 0, vec![A_ID]);
    let refusing = report(&world, &mut b, 1_000);
    a.on_reports(&[refusing], &mut Vec::new());
    assert_eq!(
        a.take_queued(),
        [Action::NewKeysNeeded {
            sync_id: SYNC_ID,
            reason: NewKeysReason::Refused,
        }]
    );
    // Asked once until the keys are given.
    let again = report(&world, &mut b, 2_000);
    a.on_reports(&[again], &mut Vec::new());
    assert_eq!(a.take_queued(), []);
}

#[test]
fn a_key_a_report_lacks_is_granted() {
    let (world, mut a, mut b) = two();
    // A removes C: epoch 2, whose grant B has not fetched.
    let mut out = Vec::new();
    a.remove_devices(&[world.fingerprint('C')], &world.random, &mut out)
        .unwrap();
    let removal = a.outbox_entries[0].clone();
    b.on_entries(&[removal], false, &mut Vec::new());
    assert_eq!(b.missing_keys().len(), 1);
    let lacking = report(&world, &mut b, 1_000);
    a.outbox_grants.clear();
    a.on_reports(&[lacking], &mut Vec::new());
    let mut out = Vec::new();
    a.make_reports_and_grants(1_000, &world.random, &mut out)
        .unwrap();
    assert_eq!(a.outbox_grants.len(), 1, "the grant goes with the outbox");
    let grant = a.outbox_grants[0].clone();
    b.on_grants(&[grant], false, &mut Vec::new());
    assert_eq!(b.missing_keys(), []);
    assert!(
        b.keys.current(&b.list).is_some(),
        "B can seal under epoch 2"
    );
}

#[test]
fn bytes_another_holder_signed_under_an_own_number_lead_to_new_keys() {
    let (world, a, mut b) = two();
    // B seals its batch 1; A's keys seal another batch 1 under B's id: it opens, but B's keys
    // did not sign it.
    let b_id = b.own_ids[0];
    let mut out = Vec::new();
    b.own_transactions(
        vec![test_transaction(b_id, 1, 1)],
        0,
        &world.random,
        &mut out,
    )
    .unwrap();
    let (theirs, _) = OwnChain::new(b_id)
        .sign_next(
            SYNC_ID,
            vec![test_transaction(b_id, 1, 2)],
            a.login_keys(),
            &world.random,
        )
        .unwrap();
    let key = b.keys.batch_key(&World::epoch_key(1), 1);
    let theirs = theirs.seal(1, &key, 4_096, &world.random).unwrap();
    let mut out = Vec::new();
    b.on_conflict_batches(b_id, 1, std::slice::from_ref(&theirs), 0, &mut out);
    assert!(out.contains(&Action::StoreProof {
        sync_id: SYNC_ID,
        device_id: b_id,
        number: 1,
        object: theirs,
    }));
    assert!(b.notices.contains(&Notice::BatchConflict {
        device_id: b_id,
        number: 1
    }));
    // The reason is recorded before the chain goes back, so that a crash between the two
    // never lets a batch be sealed again under a used number.
    let at = |want: fn(&Action) -> bool| out.iter().position(want).expect("given");
    assert!(
        at(|a| matches!(
            a,
            Action::NewKeysNeeded {
                reason: NewKeysReason::BatchConflict,
                ..
            }
        )) < at(|a| matches!(a, Action::OwnBatchesDropped { .. }))
    );
    // New keys: an `addDevice` signed by the old ones, with grants of every key held; B logs
    // in with the old keys until the relay stores it.
    let old = b.fingerprint;
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let new_fingerprint = new.public_keys().fingerprint();
    let mut out = Vec::new();
    b.replace_keys(new, &world.random, &mut out).unwrap();
    let add = Entry::decode(&b.outbox_entries[0]).unwrap();
    assert_eq!(add.body().signer, old);
    assert_eq!(b.outbox_grants.len(), 1);
    assert_eq!(b.login_keys().public_keys().fingerprint(), old);
    assert_eq!(b.fingerprint, new_fingerprint);
    let ok = crate::protocol::message::Outcome {
        code: 0,
        value: crate::protocol::message::Value::Uint(0),
    };
    let mut out = Vec::new();
    b.appended(1, 1, &[ok.clone(), ok], 0, &mut out);
    assert!(out.contains(&Action::ForgetPreviousKeys {
        sync_id: SYNC_ID,
        fingerprint: old,
        sequence: 0,
    }));
    assert_eq!(b.login_keys().public_keys().fingerprint(), new_fingerprint);
    assert_eq!(
        b.session,
        Session::Closed,
        "it logs in again with the new keys"
    );
}

#[test]
fn new_keys_the_relay_refuses_bring_the_old_keys_back_and_a_reset_works() {
    let (mut world, _, mut b) = two();
    let old = b.fingerprint;
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    b.replace_keys(new, &world.random, &mut Vec::new()).unwrap();
    let add = Entry::decode(&b.outbox_entries[0]).unwrap().hash();
    let refused = crate::protocol::message::Outcome {
        code: crate::protocol::codes::ErrorCode::InvalidEntry.code(),
        value: crate::protocol::message::Value::Uint(0),
    };
    let ok = crate::protocol::message::Outcome {
        code: 0,
        value: crate::protocol::message::Value::Uint(0),
    };
    let mut out = Vec::new();
    b.appended(1, 1, &[refused, ok], 0, &mut out);
    // The refused entry leaves the list, as the others never hold it; the old keys log in
    // again, but nothing is sealed under their id (another holder uses it) until other keys.
    assert!(out.contains(&Action::ForgetEntries {
        sync_id: SYNC_ID,
        hashes: vec![add],
    }));
    assert!(b.list.entry(&add).is_none());
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::ForgetPreviousKeys { .. }))
    );
    assert_eq!(b.fingerprint, old);
    assert_eq!(b.login_keys().public_keys().fingerprint(), old);
    assert_eq!(
        b.take_queued(),
        [Action::NewKeysNeeded {
            sync_id: SYNC_ID,
            reason: NewKeysReason::KeysRefused,
        }]
    );
    assert!(b.lifecycle.is_new_keys_needed(), "nothing is sealed");
    assert_ne!(b.session, Session::Stopped);
    // The app recovers with a reset (7.8), built on what the relay holds.
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    let mut out = Vec::new();
    b.reset(identity, &[], &world.random, &mut out).unwrap();
    let reset = Entry::decode(b.outbox_entries.back().unwrap()).unwrap();
    assert!(!reset.body().parents.contains(&add));
}

#[test]
fn a_restart_after_new_keys_for_a_conflict_resumes_and_reports() {
    let (world, _, mut b) = two();
    let old_id = b.own_ids[0];
    let mut out = Vec::new();
    b.own_transactions(
        vec![test_transaction(old_id, 1, 1)],
        0,
        &world.random,
        &mut out,
    )
    .unwrap();
    b.seal(&world.random, &mut out).unwrap();
    assert_eq!(b.unacked.len(), 1, "batch 1 sealed");
    // Another holder of the epoch's key wrote batch 1 under B's id: `batchConflict`.
    let other = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let theirs = sealed_under(&world, &b, old_id, &other);
    let mut out = Vec::new();
    b.on_conflict_batches(old_id, 1, std::slice::from_ref(&theirs), 0, &mut out);
    // The batch the relay never takes is dropped, and the chain goes back to what it holds.
    let dropped = out.iter().find_map(|a| match a {
        Action::OwnBatchesDropped { from, chain, .. } => Some((*from, *chain)),
        _ => None,
    });
    let (from, chain) = dropped.expect("dropped");
    assert_eq!((from, chain.number), (1, 0));
    assert_eq!(b.pending_up(), 0);
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let new_id = crate::device_list::device_id(&SYNC_ID, &new.public_keys().fingerprint());
    b.take_queued();
    let mut made = Vec::new();
    b.replace_keys(new, &world.random, &mut made).unwrap();
    // The grants of every key held, to the new keys: what the caller stores for them.
    let grants: Vec<Vec<u8>> = made
        .iter()
        .filter_map(|a| match a {
            Action::StoreGrant { grant, .. } => Some(grant.clone()),
            _ => None,
        })
        .collect();
    let add = b.outbox_entries[0].clone();
    let mut out = Vec::new();
    b.appended(1, 1, &[stored(), stored()], 0, &mut out);
    let (old, sequence) = out
        .iter()
        .find_map(|a| match a {
            Action::ForgetPreviousKeys {
                fingerprint,
                sequence,
                ..
            } => Some((*fingerprint, *sequence)),
            _ => None,
        })
        .expect("the old keys may go");

    // The caller resumes with both ids (the old one's batches might still wait) and the
    // new keys: it seals only under the new id, asks for no keys, and reports.
    let mut entries: Vec<Vec<u8>> = b.list.entries().map(Entry::encode).collect();
    entries.sort_by_key(|bytes| Entry::decode(bytes).unwrap().body().number);
    assert!(entries.contains(&add));
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let device = std::mem::replace(&mut b.device, spare);
    let mut ids = vec![old_id, new_id];
    ids.sort_unstable();
    let stored = Stored {
        sync_id: SYNC_ID,
        identity: world.identity.public_keys().fingerprint(),
        device,
        device_ids: ids,
        entries,
        grants,
        batches: Vec::new(),
        version_vector: BTreeMap::new(),
        chains: vec![chain],
        unacknowledged: Vec::new(),
        created: true,
        admission: None,
        target: None,
        outbox_entries: Vec::new(),
        outbox_grants: Vec::new(),
        report_sequence: b.reports.sequence,
        reports: Vec::new(),
        previous_device: None,
        leaving: false,
        new_keys_needed: None,
        earlier_keys: vec![(old, sequence)],
    };
    let mut resumed = DatabaseSync::resume(stored, SyncOptions::default()).unwrap();
    resumed.session = Session::Open;
    resumed.core_state(1, 0, Vec::new());
    assert_eq!(resumed.own_ids, [new_id]);
    assert_eq!(resumed.take_queued(), []);
    let status = resumed.status(crate::protocol::State::Syncing);
    let earlier = status
        .devices
        .iter()
        .find(|d| d.fingerprint == old)
        .unwrap();
    assert!(earlier.current && earlier.earlier_keys_of_this_device);
    report(&world, &mut resumed, 10_000);
}

#[test]
fn a_removal_the_relay_refuses_leaves_the_list_and_holds_writes_back() {
    let (world, mut a, b) = two();
    let c = world.fingerprint('C');
    a.remove_devices(&[c], &world.random, &mut Vec::new())
        .unwrap();
    let removal = Entry::decode(&a.outbox_entries[0]).unwrap().hash();
    assert!(!a.list.state().is_current(&c));
    let grants = a.outbox_grants.len();
    let mut results = vec![crate::protocol::message::Outcome {
        code: crate::protocol::codes::ErrorCode::InvalidEntry.code(),
        value: crate::protocol::message::Value::Uint(0),
    }];
    results.extend((0..grants).map(|_| stored()));
    let mut out = Vec::new();
    a.appended(1, grants, &results, 0, &mut out);
    // The removal did not happen: C is current again in A's list, as in everyone else's, and
    // A writes nothing under the epoch key C holds until an entry of its own starting an epoch
    // is stored.
    assert!(a.list.entry(&removal).is_none());
    assert!(a.list.state().is_current(&c));
    assert!(a.lifecycle.is_epoch_refused());
    assert_eq!(
        a.status(crate::protocol::State::Syncing)
            .error
            .map(|e| e.name),
        Some("invalidEntry")
    );
    drop(b);
}
