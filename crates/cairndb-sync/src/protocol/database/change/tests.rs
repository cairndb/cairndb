//! Tests of when a change of the devices may be signed (`spec/sync.md` section 7.7).

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::Seeds;

use super::super::tests::two;
use super::*;
use crate::batch::test_transaction;
use crate::protocol::message::{Body, Outcome, Value};
use crate::testing::{SYNC_ID, World};

/// Refused since the list moved on, a removal is signed again for the same batches: a device
/// that writes without pause does not hold it up anew each time. Refused for a cut-off that is
/// too low, it needs later ones.
#[test]
fn a_removal_refused_for_an_older_list_keeps_its_target() {
    for (code, keeps) in [
        (ErrorCode::ListChanged, true),
        (ErrorCode::CutoffTooLow, false),
    ] {
        let (world, mut a, _) = two();
        let (c, c_id) = (world.fingerprint('C'), world.id('C'));
        let heads = |number| DatabaseHeads {
            sync_id: SYNC_ID,
            batch_heads: [(c_id, number)].into(),
            entry_heads: Vec::new(),
            reports: 0,
            snapshot: None,
        };
        let mut out = Vec::new();
        a.remove_devices(&[c], false, &mut out).unwrap();
        a.change_heads(&heads(0));
        a.sign_removals(&[c], &world.random, &mut out).unwrap();
        let removal = Entry::decode(&a.outbox_entries[0]).unwrap();
        a.change_refused(&removal, code, 0, &mut out);
        assert!(a.outbox_entries.is_empty());
        a.change_heads(&heads(5));
        assert_eq!(a.is_goal_reached(), keeps, "{code:?}");
    }
}

/// New keys taken while a removal that the old keys signed is on its way (7.9): stored, it ends
/// the request, which would else wait for good; refused, it is asked for still, and the entry
/// adding the new keys, built on it, is made again with other keys.
#[test]
fn a_removal_signed_by_the_replaced_keys_is_this_devices() {
    for code in [0, ErrorCode::ListChanged.code()] {
        let (world, mut a, _) = two();
        let c = world.fingerprint('C');
        let old = a.fingerprint;
        let mut out = Vec::new();
        a.remove_devices(&[c], false, &mut out).unwrap();
        a.sign_removals(&[c], &world.random, &mut out).unwrap();
        let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        a.replace_keys(new, &world.random, &mut out).unwrap();
        assert!(a.is_change_signed());
        let (entries, grants) = (a.outbox_entries.len(), a.outbox_grants.len());
        assert_eq!(entries, 2);
        let outcome = |code| Outcome {
            code,
            value: Value::Uint(0),
        };
        let mut results = vec![outcome(code)];
        let rest = if code == 0 {
            0
        } else {
            ErrorCode::UnknownParent.code()
        };
        results.resize(entries + grants, outcome(rest));
        a.appended(entries, grants, &results, 0, &mut out);
        assert_eq!(a.change.asked.is_none(), code == 0, "{code}");
        assert_eq!(a.list.state().is_current(&c), code != 0);
        if code != 0 {
            assert!(a.outbox_entries.is_empty());
            // The old keys ask for the entry, and the relay does not serve it.
            a.logged_in();
            let asks = |a: &mut DatabaseSync| a.next_request(0).unwrap().0;
            assert!(matches!(asks(&mut a), Body::GetHeads { .. }));
            a.in_flight = false;
            assert!(matches!(asks(&mut a), Body::FetchEntries { .. }));
            a.on_entries(&[], false, 0, &mut out);
            assert_eq!(a.fingerprint, old);
            let queued = a.take_queued();
            let asked = |action: &Action| matches!(action, Action::NewKeysNeeded { .. });
            assert!(queued.iter().any(asked), "{queued:?}");
        }
    }
}

/// The relay stored a removal that the old keys signed, but its answer was lost in a restart
/// after the new keys were added. The answer to the entry sent again ends the request (7.9).
#[test]
fn a_removal_by_earlier_keys_is_over_after_a_restart() {
    let (world, mut a, _) = two();
    let c = world.fingerprint('C');
    let old = a.fingerprint;
    let mut out = Vec::new();
    a.remove_devices(&[c], false, &mut out).unwrap();
    a.sign_removals(&[c], &world.random, &mut out).unwrap();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    a.replace_keys(new, &world.random, &mut out).unwrap();
    a.lifecycle.previous = None;
    a.resume_lifecycle(None, vec![(old, 0)], None);
    assert!(a.is_change_signed());
    let (entries, grants) = (a.outbox_entries.len(), a.outbox_grants.len());
    let stored = Outcome {
        code: 0,
        value: Value::Uint(1),
    };
    let results = vec![stored; entries + grants];
    a.appended(entries, grants, &results, 0, &mut out);
    assert_eq!(a.pending_change(), None);
}

/// `sync` is asked for a change; the relay answers that it holds `batches`.
fn answered(sync: &mut DatabaseSync, batches: &[(DeviceId, u64)]) {
    sync.change_heads(&DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: batches.iter().copied().collect(),
        entry_heads: Vec::new(),
        reports: 0,
        snapshot: None,
    });
    sync.heads_due = false;
    sync.entries_due = false;
    sync.list_fetched = true;
}

fn waits_for(sync: &DatabaseSync) -> Option<ChangeWait> {
    sync.pending_change().map(|change| change.waits_for)
}

/// `sync` is connected for `time`, waking when it asks to.
fn connected_for(sync: &mut DatabaseSync, world: &World, start: u64, time: u64) {
    let mut now = start;
    while now <= start + time && sync.outbox_entries.is_empty() {
        sync.make_change(now, &world.random, &mut Vec::new())
            .unwrap();
        now = sync.change_wakes_at().unwrap_or(u64::MAX - 1).max(now + 1);
    }
    sync.change.connection_closed();
}

/// C's last batch never comes, and the app is open for a minute at a time, with a restart in
/// between: the time adds up to 2 minutes, although D's batches go on coming (7.7).
#[test]
fn the_wait_for_a_batch_adds_up_over_short_connections() {
    let (world, mut a, _) = two();
    let (c, c_id, b_id) = (world.fingerprint('C'), world.id('C'), world.id('B'));
    a.remove_devices(&[c], false, &mut Vec::new()).unwrap();
    let mut start = 0;
    for minute in 1..=3 {
        answered(&mut a, &[(c_id, 1), (b_id, minute)]);
        a.processed.insert(b_id, minute);
        assert_eq!(waits_for(&a), Some(ChangeWait::Batches), "{minute}");
        connected_for(&mut a, &world, start, 59_000);
        start += 86_400_000;
        if a.outbox_entries.is_empty() {
            restart(&mut a);
        }
        assert_eq!(a.outbox_entries.is_empty(), minute < 3, "{minute}");
    }
}

/// `sync` restarts with what the app kept of the change.
fn restart(sync: &mut DatabaseSync) {
    let asked = sync.change.asked.take();
    sync.change = Change::default();
    sync.resume_change(asked);
}

/// On a slow link one batch comes every 30 seconds, B's 8 before C's last one. The removal of C
/// waits for that, also over connections and restarts: the time between two batches does not add
/// up while the target still comes (7.7).
#[test]
fn a_removal_waits_while_batches_still_come_on_a_slow_link() {
    for (reconnects, restarts) in [(false, false), (true, false), (true, true)] {
        let (world, mut a, _) = two();
        let (c, c_id, b_id) = (world.fingerprint('C'), world.id('C'), world.id('B'));
        a.remove_devices(&[c], false, &mut Vec::new()).unwrap();
        let heads = [(c_id, 1), (b_id, 8)];
        answered(&mut a, &heads);
        for number in 1..=8 {
            let start = number * 30_000;
            for second in 0..30 {
                a.make_change(start + second * 1_000, &world.random, &mut Vec::new())
                    .unwrap();
            }
            if reconnects {
                a.change.connection_closed();
            }
            if restarts {
                restart(&mut a);
                answered(&mut a, &heads);
            }
            a.processed.insert(b_id, number);
            a.make_change(start + 30_000, &world.random, &mut Vec::new())
                .unwrap();
            assert!(a.outbox_entries.is_empty(), "{number}, {restarts}");
        }
        assert_eq!(waits_for(&a), Some(ChangeWait::Batches));
        connected_for(&mut a, &world, 1_000_000, STALLED + WAIT_STEP);
        assert_eq!(a.outbox_entries.len(), 1, "C's never comes");
    }
}

/// B writes more than comes in each short run of the app, so batches come in every one. What B
/// wrote after the request does not start the wait again: the removal is made (7.7).
#[test]
fn a_device_that_writes_on_does_not_stretch_the_wait_over_restarts() {
    let (world, mut a, _) = two();
    let (c, c_id, b_id) = (world.fingerprint('C'), world.id('C'), world.id('B'));
    a.remove_devices(&[c], false, &mut Vec::new()).unwrap();
    for run in 1..=6 {
        answered(&mut a, &[(c_id, 1), (b_id, 100 * run)]);
        connected_for(&mut a, &world, run * 1_000_000, 1_000);
        a.processed.insert(b_id, 100 * run - 1);
        connected_for(&mut a, &world, run * 1_000_000 + 1_000, 58_000);
        if !a.outbox_entries.is_empty() {
            return;
        }
        restart(&mut a);
    }
    panic!("the removal is not made");
}

/// A person who leaves anyway leaves, also when the relay never takes this device's writes and
/// the app goes on writing: after 2 minutes, naming the last batch the relay has (7.7).
#[test]
fn a_leave_anyway_does_not_wait_for_good_for_own_writes() {
    let (world, mut a, _) = two();
    let own = a.own_ids[0];
    a.own_transactions(vec![test_transaction(own, 1, 1)], 0);
    a.seal(0, &world.random, &mut Vec::new()).unwrap();
    a.unacked.iter().next().expect("sealed, not stored");
    a.leave(true, &mut Vec::new()).unwrap();
    answered(&mut a, &[]);
    connected_for(&mut a, &world, 0, STALLED - 1);
    assert_eq!(waits_for(&a), Some(ChangeWait::OwnWrites));
    assert!(a.outbox_entries.is_empty());
    a.own_transactions(vec![test_transaction(own, 2, 2)], 0);
    connected_for(&mut a, &world, STALLED, WAIT_STEP);
    let leave = Entry::decode(&a.outbox_entries[0]).unwrap();
    let Kind::RemoveDevice { cutoffs, .. } = &leave.body().kind else {
        panic!("a leave");
    };
    assert_eq!(cutoffs[&own].number, 0);
}

/// `anyway` counts for the devices it was given for: the others of the same removal go on
/// waiting for their batches, whichever was asked first (7.7).
#[test]
fn anyway_counts_for_its_own_devices() {
    for anyway_first in [true, false] {
        let (world, mut a, b) = two();
        let (b, c) = (b.fingerprint, world.fingerprint('C'));
        let mut asked = [(c, true), (b, false)];
        if !anyway_first {
            asked.reverse();
        }
        for (device, anyway) in asked {
            a.remove_devices(&[device], anyway, &mut Vec::new())
                .unwrap();
        }
        answered(&mut a, &[(world.id('B'), 1), (world.id('C'), 1)]);
        assert_eq!(waits_for(&a), Some(ChangeWait::Batches));
        a.make_change(0, &world.random, &mut Vec::new()).unwrap();
        assert_eq!(a.outbox_entries.len(), 1);
        let entry = Entry::decode(&a.outbox_entries[0]).unwrap();
        assert!(matches!(entry.body().kind, Kind::RemoveDevice { device, .. } if device == c));
        assert_eq!(a.outbox_grants.len(), 1, "none for B, which goes next");
        a.change_stored(&entry, &mut Vec::new());
        a.outbox_entries.clear();
        assert_eq!(a.pending_change().unwrap().devices, [b]);
        assert_eq!(waits_for(&a), Some(ChangeWait::Batches));
        a.make_change(1, &world.random, &mut Vec::new()).unwrap();
        assert!(a.outbox_entries.is_empty());
    }
}

/// A reset takes the place of a removal. Not made, or given up, it leaves that removal asked
/// for, also after a restart: nothing is sealed under a key the device to remove holds (7.8).
#[test]
fn a_reset_not_made_brings_the_removal_back() {
    for given_up in [true, false] {
        let (mut world, mut a, b) = two();
        let c = world.fingerprint('C');
        a.remove_devices(&[b.fingerprint], false, &mut Vec::new())
            .unwrap();
        a.remove_devices(&[c], true, &mut Vec::new()).unwrap();
        let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        let identity = std::mem::replace(&mut world.identity, spare);
        let mut out = Vec::new();
        a.reset(identity, &[b.fingerprint], false, &mut out)
            .unwrap();
        let pending = a.pending_change().unwrap();
        assert_eq!(pending.kind, ChangeKind::Reset);
        assert_eq!(
            (pending.devices, pending.keep),
            (vec![], vec![b.fingerprint])
        );
        let Some(Action::Change { change, .. }) = out.pop() else {
            panic!("the change is kept");
        };
        a.change = Change::default();
        a.resume_change(change);
        assert_eq!(waits_for(&a), Some(ChangeWait::Words));
        if given_up {
            a.cancel_change(&mut out).unwrap();
        } else {
            a.reset_not_made("listChanged", &mut out);
        }
        let pending = a.pending_change().unwrap();
        assert_eq!(pending.kind, ChangeKind::Remove);
        assert_eq!(pending.devices, [c], "the reset kept B");
        assert!(a.change.asked.as_ref().unwrap().removes[&c]);
        assert!(!a.may_seal());
        a.cancel_change(&mut out).unwrap();
        assert_eq!(a.pending_change(), None);
    }
}
