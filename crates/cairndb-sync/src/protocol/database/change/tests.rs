//! Tests of when a change of the devices may be signed (`spec/sync.md` section 7.7).

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::Seeds;

use super::super::tests::two;
use super::*;
use crate::batch::test_transaction;
use crate::protocol::events::NewKeysReason;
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

/// Files that wait to be uploaded hold a leave up, however long, but not one asked with `anyway`.
/// What the caller said of them holds when it is asked again (7.7).
#[test]
fn a_leave_waits_for_uploads_unless_anyway() {
    let (world, mut a, _) = two();
    a.uploads_wait(true);
    a.leave(false, &mut Vec::new()).unwrap();
    answered(&mut a, &[]);
    connected_for(&mut a, &world, 0, 2 * STALLED);
    assert_eq!(waits_for(&a), Some(ChangeWait::Attachments));
    assert!(a.outbox_entries.is_empty());
    a.leave(false, &mut Vec::new()).unwrap();
    assert!(a.waits_for_uploads());
    a.leave(true, &mut Vec::new()).unwrap();
    answered(&mut a, &[]);
    connected_for(&mut a, &world, 3 * STALLED, WAIT_STEP);
    assert_eq!(a.outbox_entries.len(), 1);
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

/// What a removal leaves out is told once the relay stored it, also when the app ended in between.
/// Refused, it is counted again when it is signed again (7.7 step 5).
#[test]
fn what_a_removal_leaves_out_is_told_after_a_restart() {
    for refused in [false, true] {
        let (world, mut a, _) = two();
        let c = world.fingerprint('C');
        a.remove_devices(&[c], true, &mut Vec::new()).unwrap();
        answered(&mut a, &[(world.id('C'), 3)]);
        let mut out = Vec::new();
        a.make_change(0, &world.random, &mut out).unwrap();
        let entry = Entry::decode(&a.outbox_entries[0]).unwrap();
        let kept = out.iter().rev().find_map(|action| match action {
            Action::Change { change, .. } => change.clone(),
            _ => None,
        });
        a.change = Change::default();
        a.resume_change(kept);
        out.clear();
        let batches = a.change.asked.as_ref().unwrap().leaves_out[&c];
        assert!(batches > 0);
        if refused {
            a.change_refused(&entry, ErrorCode::ListChanged, 0, &mut out);
            assert!(a.change.asked.unwrap().leaves_out.is_empty());
            assert_eq!(a.notices, []);
            continue;
        }
        a.change_stored(&entry, &mut out);
        let told = [Notice::BatchesLeftOut { device: c, batches }];
        assert_eq!(a.notices, told);
        let kept = |out: &[Action]| match out.last() {
            Some(Action::KeepNotices { notices, .. }) => notices.clone(),
            _ => panic!("{out:?}"),
        };
        assert_eq!(kept(&out), told);
        a.clear_notices(&mut out);
        assert_eq!(kept(&out), []);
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

/// A device that still recovers was asked to remove two others, and one of them is removed by
/// another device first. Only the other is left to remove; with none left, the request is over,
/// or nothing would be sealed any more.
#[test]
fn a_removal_asked_for_during_a_recovery_ends_when_another_device_made_it() {
    for others in [true, false] {
        let (mut world, mut a, mut b) = two();
        let c = world.fingerprint('C');
        let mut asked = vec![c];
        if others {
            asked.push(b.fingerprint);
        }
        let mut out = Vec::new();
        a.remove_devices(&asked, false, &mut out).unwrap();
        let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        let identity = std::mem::replace(&mut world.identity, spare);
        a.start_identity_session(identity);
        b.remove_now(&[c], &world.random, &mut Vec::new()).unwrap();
        a.on_entries(&[b.outbox_entries[0].clone()], false, 0, &mut out);
        let left = a.pending_change().map(|change| change.devices);
        assert_eq!(left, others.then(|| vec![b.fingerprint]));
    }
}

/// Entries that CairnDB makes on its own, each on its way to the relay when the person asks for a
/// change, or a leave asked for before. Whatever the relay answers, the change stays asked for,
/// and the refusal of such an entry does not hold up a removal or a reset (7.7).
#[test]
fn an_automatic_entry_does_not_end_or_hold_up_what_the_person_asks_for() {
    let automatic = ["removes given-up keys", "adds new keys", "rotates"];
    for (what, kind, code) in automatic.into_iter().flat_map(|what| {
        let kinds = [ChangeKind::Remove, ChangeKind::Reset, ChangeKind::Leave];
        let codes = [
            0,
            ErrorCode::CutoffTooLow.code(),
            ErrorCode::ListChanged.code(),
        ];
        kinds
            .into_iter()
            .flat_map(move |kind| codes.map(|code| (what, kind, code)))
    }) {
        let case = format!("{what}, {kind:?}, {code}");
        let (mut world, mut a, b) = two();
        let earlier = world.fingerprint('C');
        let mut out = Vec::new();
        match what {
            "removes given-up keys" => a
                .sign_removals(&[earlier], &world.random, &mut out)
                .unwrap(),
            "adds new keys" => {
                let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
                a.replace_keys(new, &world.random, &mut out).unwrap();
            }
            _ => {
                let epoch = a.list.state().highest_epoch() + 1;
                let kind = Kind::Rotate;
                let recipients = [b.fingerprint, earlier];
                a.start_epoch(epoch, kind, &recipients, None, &world.random, &mut out)
                    .unwrap();
            }
        }
        match kind {
            ChangeKind::Remove => a.remove_devices(&[b.fingerprint], false, &mut out).unwrap(),
            ChangeKind::Leave => a.leave(false, &mut out).unwrap(),
            ChangeKind::Reset => {
                let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
                let identity = std::mem::replace(&mut world.identity, spare);
                a.reset(identity, &[], false, &mut out).unwrap();
            }
        }
        answered(&mut a, &[]);
        assert!(!a.is_change_signed(), "{case}");
        let (entries, grants) = (a.outbox_entries.len(), a.outbox_grants.len());
        let outcome = Outcome {
            code,
            value: Value::Uint(0),
        };
        let results = vec![outcome; entries + grants];
        a.appended(entries, grants, &results, 0, &mut out);
        let pending = a.pending_change().map(|change| change.kind);
        assert_eq!(pending, Some(kind), "{case}");
        let has_words = a.change.identity.is_some();
        assert_eq!(has_words, kind == ChangeKind::Reset, "{case}");
        if kind != ChangeKind::Leave {
            assert_eq!(a.change.not_before, 0, "{case}");
            assert!(a.change.goal.is_some(), "{case}");
        }
    }
}

/// The relay has no room for a batch sealed under this device's earlier keys. A thief who has them
/// can have filled it, so their removal does not wait (7.7 step 5), at any time after the refusal.
/// The writes in the batch are not lost: they go again under the new keys' id.
#[test]
fn a_removal_does_not_wait_for_a_batch_the_relay_has_no_room_for() {
    for anyway in [false, true] {
        for now in [1, 60_000, 60_001] {
            let (world, _, mut b) = two();
            let (old, old_id) = (b.fingerprint, b.own_ids[0]);
            let mut out = Vec::new();
            b.own_transactions(vec![test_transaction(old_id, 1, 1)], 0);
            b.flush_window();
            b.seal(0, &world.random, &mut out).unwrap();
            let sent = [(old_id, 1)];
            b.batches_go(&sent, &mut out);
            let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
            b.replace_keys(new, &world.random, &mut out).unwrap();
            let outcome = |code: u64| Outcome {
                code,
                value: Value::Uint(0),
            };
            let (entries, grants) = (b.outbox_entries.len(), b.outbox_grants.len());
            b.appended(
                entries,
                grants,
                &vec![outcome(0); entries + grants],
                0,
                &mut out,
            );
            let full = Outcome {
                code: ErrorCode::QuotaExceeded.code(),
                value: Value::Null,
            };
            b.on_put_results(&sent, &[full], 0, &mut out);
            b.reports.core_known = true;
            b.logged_in();

            b.remove_devices(&[old], anyway, &mut out).unwrap();
            answered(&mut b, &[]);
            b.waits_tick(now);
            out.clear();
            b.make_change(now, &world.random, &mut out).unwrap();
            let what = format!("anyway {anyway}, at {now}");
            assert_eq!(b.outbox_entries.len(), 1, "{what}");

            let grants = b.outbox_grants.len();
            b.appended(1, grants, &vec![outcome(0); 1 + grants], now, &mut out);
            b.settle_beyond_cutoffs(&mut out);
            out.extend(b.take_queued());
            let dropped = |action: &Action| matches!(action, Action::OwnBatchesDropped { device_id, from: 1, .. } if *device_id == old_id);
            assert!(out.iter().any(dropped), "{what}: {out:?}");
            let moves = |action: &Action| {
                matches!(
                    action,
                    Action::NewKeysNeeded {
                        reason: NewKeysReason::IdNotOwned,
                        ..
                    }
                )
            };
            assert!(out.iter().any(moves), "{what}: {out:?}");
            assert_eq!(b.notices, [], "{what}: nothing is left out");
        }
    }
}

/// A leave does wait for what the relay has no room for: with it, the writes would be gone.
#[test]
fn a_leave_waits_for_a_batch_the_relay_has_no_room_for() {
    let (world, mut a, _) = two();
    let own = a.own_ids[0];
    a.own_transactions(vec![test_transaction(own, 1, 1)], 0);
    a.seal(0, &world.random, &mut Vec::new()).unwrap();
    a.batch_has_no_room(own, 0);
    a.leave(false, &mut Vec::new()).unwrap();
    answered(&mut a, &[]);
    connected_for(&mut a, &world, 0, 2 * STALLED);
    assert_eq!(waits_for(&a), Some(ChangeWait::OwnWrites));
    assert!(a.outbox_entries.is_empty());
}
