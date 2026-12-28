//! Tests of what reports and the lifetime steps do inside one database's sync, with devices
//! A, B and C of the shared test world: a report read out of order, a report that refuses
//! this device's id, a key granted to a device whose report lacks it, and `conflict` bytes
//! that lead to new keys. Whole devices against a relay are in `tests/protocol.rs`.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use sha2::{Digest, Sha256};

use cairndb_crypto::{GrantHeader, Key, PrivateKeys, Seeds, make_grant};

use super::{Change, DatabaseSync, EpochKeys, Session, Stored, SyncState, WaitingBatch};
use crate::batch::Link;
use crate::batch::{OwnChain, test_transaction};
use crate::compression::Compression;
use crate::device_list::{DeviceId, Entry, Fingerprint, Hash, KeyBytes, Kind, LastBatch};
use crate::error::Error;
use crate::protocol::change::{AskedChange, ChangeKind, ChangeWait};
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::message::{Body, DatabaseHeads, Outcome, Value};
use crate::protocol::options::{MIN_CATCH_UP_MEMORY, SyncOptions};
use crate::protocol::state::RemovedWork;
use crate::protocol::status::{Notice, State};
use crate::snapshot::{ContentForm, Frontier, HeaderBody, SnapshotHeader};
use crate::testing::{A_ID, SYNC_ID, World};

/// A batch of one write, as a device holds it.
const LINK: Link = Link {
    hash: [7; 32],
    previous: [0; 32],
    first_write: 1,
    last_write: 1,
    quarantined: false,
};

/// A's and B's syncs of a list where A created the database and added B and C, each holding
/// the grants of epoch 1, and the world that made them. A's and B's keys move into the syncs:
/// the world's keys for A and B are spare ones after this, so the tests read the syncs'.
pub(super) fn two() -> (World, DatabaseSync, DatabaseSync) {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    syncs(world, &[&create, &add_b, &add_c])
}

/// A's and B's syncs of a list that holds `entries`, as [`two`] makes them.
pub(super) fn syncs(mut world: World, entries: &[&Entry]) -> (World, DatabaseSync, DatabaseSync) {
    let entries: Vec<Vec<u8>> = entries.iter().map(|entry| entry.encode()).collect();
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
            state: SyncState {
                created: true,
                ..SyncState::default()
            },
            report_sequence: 0,
            reports: Vec::new(),
            previous_device: None,
            excluded: BTreeSet::new(),
            snapshots: Vec::new(),
        };
        let mut sync = DatabaseSync::resume(stored).unwrap();
        sync.session = Session::Open;
        sync.list_fetched = true;
        sync.core_state(1, 0, Vec::new(), BTreeMap::new());
        sync
    };
    let b_id = world.id('B');
    let a = sync(&mut world, 0, vec![A_ID], &grants[0]);
    let b = sync(&mut world, 1, vec![b_id], &grants[1]);
    (world, a, b)
}

/// The relay's answer for an item it stored.
pub(super) fn stored() -> Outcome {
    Outcome {
        code: 0,
        value: Value::Uint(0),
    }
}

/// The relay's answer for an entry it refuses for good.
fn refused() -> Outcome {
    Outcome {
        code: ErrorCode::InvalidEntry.code(),
        value: Value::Uint(0),
    }
}

/// `sync` writes `transaction` at time 0, and seals what it may.
fn write(sync: &mut DatabaseSync, world: &World, transaction: Vec<u8>, out: &mut Vec<Action>) {
    sync.own_transactions(vec![transaction], 0);
    sync.seal(0, &world.random, out).unwrap();
}

/// `sync`'s next request, its reply taken as come.
pub(super) fn next(sync: &mut DatabaseSync) -> Body {
    let (body, _) = sync.next_request(0).expect("a request");
    sync.reply_came();
    body
}

/// `sync` resets with `identity`, keeping `keep` (7.8): it logs in as the identity, the relay
/// serves nothing new, and the reset is made.
fn reset_now(
    sync: &mut DatabaseSync,
    identity: PrivateKeys,
    keep: &[crate::device_list::Fingerprint],
    random: &crate::testing::Counter,
) {
    sync.log_in_to_reset(identity, keep);
    let Body::FetchEntries { .. } = next(sync) else {
        panic!("logged in as the identity, the database fetches first");
    };
    sync.on_entries(&[], false, 0, &mut Vec::new());
    sync.prepare(0, random, &mut Vec::new()).unwrap();
    assert!(!sync.is_reset_pending(), "the reset is made");
}

/// Batch 1 under `id`, signed by `keys` and sealed under epoch 1, as `sync` would read it.
fn sealed_under(world: &World, sync: &DatabaseSync, id: DeviceId, keys: &PrivateKeys) -> Vec<u8> {
    sealed(world, sync, id, keys, 2, 1)
}

/// Batch 1 under `id` of one transaction of `count` writes, signed by `keys` and sealed under
/// `epoch`.
fn sealed(
    world: &World,
    sync: &DatabaseSync,
    id: DeviceId,
    keys: &PrivateKeys,
    count: usize,
    epoch: u32,
) -> Vec<u8> {
    let (batch, _) = OwnChain::new(id)
        .sign_next(
            SYNC_ID,
            vec![test_transaction(id, 1, count)],
            SyncOptions::default().packing(),
            keys,
            &world.random,
        )
        .unwrap();
    let key = sync.keys.batch_key(&World::epoch_key(epoch), epoch);
    batch.seal(epoch, &key, 4_096, &world.random).unwrap()
}

/// A report of `sync` at `now`, as it would send it.
pub(super) fn report(world: &World, sync: &mut DatabaseSync, now: u64) -> Vec<u8> {
    sync.reports.wanted = true;
    sync.reports.last_made = None;
    let mut out = Vec::new();
    sync.make_reports_and_grants(now, &world.random, &mut out)
        .unwrap();
    assert!(matches!(out[..], [Action::ReportSequence { sequence, .. }] if sequence >= now));
    sync.take_report().expect("a report")
}

/// Another device's `refused` forces new keys at most once a day, counted from this device's
/// last change of keys, which is kept across a restart; the kept reports read again at a
/// restart force none (8.1).
#[test]
fn refused_ids_force_new_keys_at_most_once_a_day_across_restarts() {
    const DAY: u64 = 24 * 60 * 60 * 1000;
    let (world, mut a, mut b) = two();
    b.core_state(1, 0, vec![A_ID], BTreeMap::new());
    let earlier = world.fingerprint('C');
    // Keys changed at time 10_000 (the report sequence then), as kept by the caller.
    a.resume_lifecycle(None, vec![(earlier, 10_000)], None);
    let refusing = report(&world, &mut b, 20_000);
    a.restore_reports(std::slice::from_ref(&refusing));
    assert_eq!(a.take_queued(), [], "a restart forces nothing");
    let refusing = report(&world, &mut b, 30_000);
    a.on_reports(&[refusing], 30_000, &mut Vec::new());
    assert_eq!(a.take_queued(), [], "within a day of the last change");
    let refusing = report(&world, &mut b, 10_000 + DAY);
    a.on_reports(&[refusing], 10_000 + DAY, &mut Vec::new());
    assert_eq!(
        a.take_queued(),
        [Action::NewKeysNeeded {
            sync_id: SYNC_ID,
            reason: NewKeysReason::Refused,
        }]
    );
}

/// A last change of keys dated ahead of the clock (the clock was ahead, then set back) holds
/// new keys off for a day from when this run first reads a refusing report, not until the
/// clock catches up, and not never (8.1).
#[test]
fn a_change_of_keys_ahead_of_the_clock_holds_off_a_day() {
    const DAY: u64 = 24 * 60 * 60 * 1000;
    let (world, mut a, mut b) = two();
    b.core_state(1, 0, vec![A_ID], BTreeMap::new());
    a.resume_lifecycle(None, vec![(world.fingerprint('C'), 10 * DAY)], None);
    let refusing = report(&world, &mut b, 1_000);
    a.on_reports(&[refusing], 1_000, &mut Vec::new());
    assert_eq!(a.take_queued(), [], "held off from now");
    let refusing = report(&world, &mut b, DAY);
    a.on_reports(&[refusing], DAY, &mut Vec::new());
    assert_eq!(a.take_queued(), [], "still within the day");
    let refusing = report(&world, &mut b, 1_000 + DAY);
    a.on_reports(&[refusing], 1_000 + DAY, &mut Vec::new());
    assert_eq!(
        a.take_queued(),
        [Action::NewKeysNeeded {
            sync_id: SYNC_ID,
            reason: NewKeysReason::Refused,
        }]
    );
    // Another change of keys in the same run, its sequence still ahead of the clock: the day
    // starts again from when it is first seen.
    a.resume_lifecycle(None, vec![(world.fingerprint('C'), 10 * DAY + 5)], None);
    let refusing = report(&world, &mut b, 2 * DAY);
    a.on_reports(&[refusing], 2 * DAY, &mut Vec::new());
    assert_eq!(a.take_queued(), [], "held off from the new change");
}

/// A relay that refuses `fetchReports` for a while does not make a device look forked: the head a
/// report named was not asked for meanwhile, so it could not come (6.8).
#[test]
fn refused_reports_do_not_count_as_exchanges_for_a_head_not_held() {
    let (_world, mut a, b) = two();
    a.logged_in();
    a.heads_due = false;
    a.grants_due = false;
    a.outbox_entries.clear();
    a.outbox_grants.clear();
    a.want_head([9; 32], b.fingerprint);
    a.entries_due = false;
    a.reports.due = true;
    for now in (1..=5).map(|n| n * 2_000) {
        a.waits_tick(now);
        let (_, requested) = a.next_request(now).unwrap();
        assert!(matches!(requested, super::Requested::Reports));
        a.reply_came();
        a.refused(&requested, ErrorCode::RateLimited, now + 1_000);
        assert!(a.next_request(now).is_none());
    }
    assert_eq!(a.notices, []);
    assert_eq!(a.wanted_heads().count(), 1, "still asked for");
}

/// Reports that only say which batches the device holds are an hour apart; one that another
/// device waits for goes a minute after the last (8.1, "When").
#[test]
fn a_report_goes_within_a_minute_only_when_a_device_waits_for_it() {
    const MINUTE: u64 = 60 * 1000;
    const HOUR: u64 = 60 * MINUTE;
    // When B's next report goes, after one at time 0 and `change`.
    let next = |change: fn(&World, &mut DatabaseSync, &mut DatabaseSync)| {
        let (world, mut a, mut b) = two();
        report(&world, &mut b, 0);
        assert_eq!(b.report_wakes_at(), None, "nothing to report");
        change(&world, &mut a, &mut b);
        // What the exchange asks for is not what this test looks at.
        b.entries_due = false;
        b.grants_due = false;
        b.batches_due = false;
        let at = b.report_wakes_at().expect("a report waits");
        for (now, made) in [(at - 1, false), (at, true)] {
            b.make_reports_and_grants(now, &world.random, &mut Vec::new())
                .unwrap();
            assert_eq!(b.take_report().is_some(), made);
        }
        at
    };
    assert_eq!(next(|_, _, b| b.reports.wanted = true), HOUR);
    assert_eq!(
        next(|_, _, b| b.core_state(2, 0, Vec::new(), BTreeMap::new())),
        MINUTE
    );
    assert_eq!(
        next(|_, _, b| b.core_state(1, 1, Vec::new(), BTreeMap::new())),
        MINUTE
    );
    assert_eq!(
        next(|_, _, b| b.core_state(1, 0, vec![A_ID], BTreeMap::new())),
        MINUTE
    );
    // As many transactions as a snapshot is made for.
    let many = |_: &World, _: &mut DatabaseSync, b: &mut DatabaseSync| {
        b.reports.wanted = true;
        b.snapshot_sizes(A_ID, 1, 10_001, 1);
    };
    assert_eq!(next(many), MINUTE);
    // A removes C: B's list has other heads, and B lacks the new epoch's key.
    let removal = |world: &World, a: &mut DatabaseSync, b: &mut DatabaseSync| {
        a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
            .unwrap();
        b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut Vec::new());
    };
    assert_eq!(next(removal), MINUTE);
    // A waits to leave, and holds a batch B's last report did not name.
    let leaving = |world: &World, a: &mut DatabaseSync, b: &mut DatabaseSync| {
        a.leave(false, &mut Vec::new()).unwrap();
        a.heads_due = false;
        a.processed.insert(A_ID, 1);
        a.held.insert((A_ID, 1), LINK);
        let theirs = report(world, a, 0);
        b.on_reports(&[theirs], 0, &mut Vec::new());
        assert_eq!(b.next_report_at(), None, "B holds nothing new");
        b.processed.insert(A_ID, 1);
        b.held.insert((A_ID, 1), LINK);
        b.reports.wanted = true;
    };
    assert_eq!(next(leaving), MINUTE);
    // An interval below a minute counts for every report.
    let short = |_: &World, _: &mut DatabaseSync, b: &mut DatabaseSync| {
        b.options.report_interval = 10_000;
        b.core_state(2, 0, Vec::new(), BTreeMap::new());
    };
    assert_eq!(next(short), 10_000);
}

/// A device that said it lacks a key, or that took in more of a removed device's batches, says
/// within a minute what it holds now (8.1, "When").
#[test]
fn a_report_goes_within_a_minute_while_a_key_or_a_cut_off_waits_for_it() {
    const MINUTE: u64 = 60 * 1000;
    let (world, mut a, mut b) = two();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut Vec::new());
    report(&world, &mut b, 0);
    b.reports.wanted = true;
    assert_eq!(b.next_report_at(), Some(MINUTE), "it lacks epoch 2's key");
    let grants: Vec<_> = a.outbox_grants.iter().cloned().collect();
    b.on_grants(&grants, false, &mut Vec::new());
    assert_eq!(b.missing_keys(), []);
    report(&world, &mut b, 0);
    b.reports.wanted = true;
    assert_eq!(b.next_report_at(), Some(60 * MINUTE));
    let removed = *b.list.state().cutoffs().keys().next().expect("a cut-off");
    b.processed.insert(removed, 1);
    assert_eq!(b.next_report_at(), Some(MINUTE), "a cut-off waits");
}

/// After a restart a device reports at once what it took in after its last report, and nothing
/// when it took in nothing (8.1, "When").
#[test]
fn after_a_restart_only_what_was_not_reported_is_reported() {
    let hold = |b: &mut DatabaseSync, number: u64| {
        let link = Link {
            hash: [7; 32],
            previous: [0; 32],
            first_write: number,
            last_write: number,
            quarantined: false,
        };
        b.held.insert((A_ID, number), link);
        b.processed.insert(A_ID, number);
    };
    let (world, _, mut b) = two();
    hold(&mut b, 1);
    report(&world, &mut b, 1_000);
    let mut out = Vec::new();
    b.report_stored(&mut out);
    let [Action::StoreReport { report: kept, .. }] = &out[..] else {
        panic!("{out:?}");
    };
    let mut restarted = |holds: u64, reports: &[Vec<u8>]| {
        b.reports = super::report::Reports::default();
        b.core_state(1, 0, Vec::new(), BTreeMap::new());
        hold(&mut b, holds);
        b.restore_reports(reports);
        b.next_report_at()
    };
    let kept = std::slice::from_ref(kept);
    assert_eq!(restarted(1, kept), None);
    assert_eq!(restarted(2, kept), Some(0));
    assert_eq!(restarted(1, &[]), Some(0));
}

/// A report no reply came to, or one to try later, is made again a minute after it, and one
/// refused for good after the interval; the device compares with the last one the relay has
/// (8.1).
#[test]
fn a_report_lost_or_refused_is_made_again() {
    const HOUR: u64 = 60 * 60 * 1000;
    let (world, _, mut b) = two();
    let hold = |b: &mut DatabaseSync, number: u64| {
        let link = Link {
            hash: [7; 32],
            previous: [0; 32],
            first_write: number,
            last_write: number,
            quarantined: false,
        };
        b.held.insert((A_ID, number), link);
        b.processed.insert(A_ID, number);
        b.reports.wanted = true;
    };
    hold(&mut b, 1);
    report(&world, &mut b, 1_000);
    b.report_stored(&mut Vec::new());
    assert_eq!(b.next_report_at(), None);
    let claimed = |b: &DatabaseSync| b.reports.own.as_ref().unwrap().held[&A_ID].0;

    hold(&mut b, 2);
    let mut now = 2 * HOUR;
    report(&world, &mut b, now);
    assert_eq!(claimed(&b), 2);
    b.connection_closed();
    assert_eq!(claimed(&b), 1, "the last one the relay has");
    assert_eq!(b.next_report_at(), Some(now + 60_000));
    b.connection_closed();
    assert_eq!(b.next_report_at(), Some(now + 60_000));

    b.logged_in();
    b.heads_due = false;
    b.grants_due = false;
    now += 60_000;
    report(&world, &mut b, now);
    let until = now + 5_000;
    b.refused(&super::Requested::Report, ErrorCode::RateLimited, until);
    assert_eq!(b.next_report_at(), Some(now + 60_000));
    assert!(b.next_request(until - 1).is_none(), "it waits as told");

    now += 60_000;
    report(&world, &mut b, now);
    b.report_refused(ErrorCode::Conflict);
    assert_eq!(b.next_report_at(), Some(now + HOUR));
    assert_eq!(claimed(&b), 1);

    now += HOUR;
    report(&world, &mut b, now);
    b.report_stored(&mut Vec::new());
    assert_eq!((claimed(&b), b.next_report_at()), (2, None));
}

/// Nothing is sealed in a session before the entries the relay's first heads name are fetched:
/// they may remove a device, or start an epoch (7.5).
#[test]
fn nothing_is_sealed_before_the_list_is_fetched() {
    let (world, _, mut b) = two();
    let b_id = b.own_ids[0];
    b.connection_closed();
    b.logged_in();
    b.own_transactions(vec![test_transaction(b_id, 1, 1)], 0);
    let seal = |b: &mut DatabaseSync| {
        b.seal(0, &world.random, &mut Vec::new()).unwrap();
        b.unacked.len()
    };
    let heads = |entry_heads: Vec<crate::device_list::Hash>| DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: BTreeMap::new(),
        entry_heads,
        reports: 0,
        snapshot: None,
    };
    assert_eq!(seal(&mut b), 0);
    b.on_heads(heads(vec![[9; 32]]), true);
    assert_eq!(seal(&mut b), 0);
    b.on_entries(&[], true, 0, &mut Vec::new());
    assert_eq!(seal(&mut b), 0, "more to come");
    b.on_entries(&[], false, 0, &mut Vec::new());
    assert_eq!(seal(&mut b), 1);

    // Stopped, then logged in again on the same connection (`syncNow`): a session anew.
    b.unacked.clear();
    b.stop(ErrorCode::QuotaExceeded);
    b.logged_in();
    b.own_transactions(vec![test_transaction(b_id, 2, 2)], 0);
    b.flush_window();
    assert_eq!(seal(&mut b), 0, "the list may have changed since");
}

/// A device that lacks the current epoch's key can seal nothing: its report, which names the
/// missing key, goes while its writes wait, and says no more of batches than its last one did,
/// since the writes that wait may not have seen the rest (6.5, "Grants", and 8.1).
#[test]
fn a_device_without_the_current_key_reports_while_its_writes_wait() {
    let (world, mut a, mut b) = two();
    report(&world, &mut b, 0);
    let b_id = b.own_ids[0];
    b.own_transactions(vec![test_transaction(b_id, 1, 1)], 0);
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut Vec::new());
    // A batch the waiting write has not seen.
    let link = Link {
        hash: [7; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 1,
        quarantined: false,
    };
    b.held.insert((A_ID, 1), link);
    b.processed.insert(A_ID, 1);
    b.entries_due = false;
    b.grants_due = false;
    b.batches_due = false;
    b.heads_due = false;
    b.seal(60_000, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(b.pending_up(), 1);
    assert_eq!(b.status(State::Syncing).state, State::Waiting);
    b.make_reports_and_grants(60_000, &world.random, &mut Vec::new())
        .unwrap();
    assert!(b.take_report().is_some(), "it does not wait for the write");
    let own = b.reports.own.as_ref().unwrap();
    assert_eq!(own.missing.len(), 1);
    assert!(own.held.is_empty(), "{:?}", own.held);
    assert!(own.heads.iter().eq(b.list.state().heads()));
}

/// An exchange of `sync` in which the relay has nothing for it, up to the entries it appends.
fn exchange(world: &World, sync: &mut DatabaseSync, now: u64) {
    sync.waits_tick(now);
    sync.prepare(now, &world.random, &mut Vec::new()).unwrap();
    while let Some((_, requested)) = sync.next_request(now) {
        sync.reply_came();
        match requested {
            super::Requested::Report => sync.report_stored(&mut Vec::new()),
            super::Requested::Append { .. } => return,
            _ => {
                sync.entries_due = false;
                sync.grants_due = false;
            }
        }
        sync.prepare(now, &world.random, &mut Vec::new()).unwrap();
    }
}

/// A and B both lack the key of an epoch whose maker gave it to nobody, and start one of their
/// own at the same time: both then seal under the same of the two (6.5).
#[test]
fn two_devices_left_without_the_current_key_end_with_the_same() {
    let (world, mut a, mut b) = two();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut Vec::new());
    a.outbox_entries.clear();
    a.outbox_grants.clear();
    a.cancel_change(&mut Vec::new()).unwrap();
    a.keys = EpochKeys::new(SYNC_ID);
    for sync in [&mut a, &mut b] {
        sync.core_state(1, 0, Vec::new(), BTreeMap::new());
        for minute in 0..=2 {
            assert!(sync.lacks_the_current_key());
            exchange(&world, sync, minute * 60_000);
        }
        sync.prepare(120_000, &world.random, &mut Vec::new())
            .unwrap();
        assert_eq!(sync.outbox_entries.len(), 1, "a rotate");
    }
    let sent = |sync: &DatabaseSync| (sync.outbox_entries.clone(), sync.outbox_grants.clone());
    let (from_a, from_b) = (sent(&a), sent(&b));
    for (sync, (mut entries, grants)) in [(&mut a, from_b), (&mut b, from_a)] {
        let own = sync.fingerprint;
        let grants: Vec<_> = grants
            .into_iter()
            .filter(|grant| cairndb_crypto::GrantHeader::read(grant).unwrap().recipient == own)
            .collect();
        sync.on_entries(entries.make_contiguous(), false, 120_000, &mut Vec::new());
        sync.on_grants(&grants, false, &mut Vec::new());
    }
    assert_eq!(a.list.state().epoch(), b.list.state().epoch());
    let key = |sync: &DatabaseSync| {
        let (epoch, key) = sync.keys.current(&sync.list).expect("the current key");
        (epoch, sync.keys.batch_key(key, epoch).as_bytes().to_vec())
    };
    assert_eq!(key(&a).0, 3);
    assert_eq!(key(&a), key(&b));
}

/// A device that no other gives the current epoch's key asks once a minute, and after three
/// exchanges adds a `rotate`, which needs no old key; a removed device never does, and one
/// left without a key again waits an hour before the next (6.5).
#[test]
fn a_device_left_without_the_current_key_starts_an_epoch() {
    const MINUTE: u64 = 60 * 1000;
    let (world, mut a, mut b) = two();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut Vec::new());
    b.own_transactions(vec![test_transaction(b.own_ids[0], 1, 1)], 0);
    b.core_state(1, 0, Vec::new(), BTreeMap::new());
    exchange(&world, &mut b, 0);
    for minute in 1..=2 {
        assert_eq!(b.keyless_wakes_at(), Some(minute * MINUTE));
        assert!(b.outbox_entries.is_empty(), "minute {minute}");
        exchange(&world, &mut b, minute * MINUTE - 1);
        exchange(&world, &mut b, minute * MINUTE);
    }
    b.prepare(2 * MINUTE, &world.random, &mut Vec::new())
        .unwrap();
    let rotate = Entry::decode(&b.outbox_entries[0]).unwrap();
    assert!(matches!(rotate.body().kind, Kind::Rotate(_)));
    assert_eq!(rotate.body().epoch(), Some(3));
    assert!(!b.lacks_the_current_key());
    assert_eq!(b.outbox_grants.len(), 2, "to A and to itself");
    // Without the key again within the hour, it waits.
    b.keys = EpochKeys::new(SYNC_ID);
    b.reports.keyless_exchanges = 3;
    assert!(!b.is_left_without_a_key(61 * MINUTE));
    assert!(b.is_left_without_a_key(62 * MINUTE));
}

/// A device that always has a newer transaction to send still reports: what it held when it had
/// sealed every transaction, once the relay has those batches (8.1).
#[test]
fn a_device_that_writes_without_pause_reports() {
    let (world, mut a, _) = two();
    a.options.batch_window = 0;
    a.gatherer = crate::batch::Gatherer::new(a.options.gather()).unwrap();
    a.reports.wanted = true;
    a.gatherer.add(test_transaction(A_ID, 1, 1), 0);
    a.seal(0, &world.random, &mut Vec::new()).unwrap();
    let made = |a: &mut DatabaseSync| {
        a.in_flight = false;
        a.make_reports_and_grants(0, &world.random, &mut Vec::new())
            .unwrap();
        a.take_report().is_some()
    };
    assert!(!made(&mut a), "the relay does not have batch 1");
    // The next transaction is there before the relay's answer, and is sealed with it.
    a.gatherer.add(test_transaction(A_ID, 2, 1), 0);
    a.on_put_results(&[(A_ID, 1)], &[stored()], 0, &mut Vec::new());
    a.seal(0, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(a.unacked.len(), 1);
    assert!(made(&mut a));
    assert_eq!(a.reports.own.as_ref().unwrap().held[&A_ID].0, 1);
}

/// A relay that sends a device its own report back changes nothing (5.2).
#[test]
fn a_device_ignores_its_own_report() {
    let (world, mut a, _) = two();
    let own = report(&world, &mut a, 1_000);
    let mut out = Vec::new();
    a.on_reports(&[own], 2_000, &mut out);
    assert_eq!((out, a.notices), (Vec::new(), Vec::new()));
}

#[test]
fn an_older_report_than_one_read_is_a_fork_suspected() {
    let (world, mut a, mut b) = two();
    let older = report(&world, &mut b, 1_000);
    let newer = report(&world, &mut b, 2_000);
    let mut out = Vec::new();
    a.on_reports(std::slice::from_ref(&newer), 0, &mut out);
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
    a.on_reports(&[newer], 0, &mut out);
    assert_eq!(a.notices, []);
    a.on_reports(&[older], 0, &mut out);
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
    b.core_state(1, 0, vec![A_ID], BTreeMap::new());
    let refusing = report(&world, &mut b, 1_000);
    a.on_reports(&[refusing], 0, &mut Vec::new());
    assert_eq!(
        a.take_queued(),
        [Action::NewKeysNeeded {
            sync_id: SYNC_ID,
            reason: NewKeysReason::Refused,
        }]
    );
    // Asked once until the keys are given.
    let again = report(&world, &mut b, 2_000);
    a.on_reports(&[again], 0, &mut Vec::new());
    assert_eq!(a.take_queued(), []);
}

#[test]
fn a_key_a_report_lacks_is_granted() {
    let (world, mut a, mut b) = two();
    // A removes C: epoch 2, whose grant B has not fetched.
    let mut out = Vec::new();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut out)
        .unwrap();
    let removal = a.outbox_entries[0].clone();
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    assert_eq!(b.missing_keys().len(), 1);
    let lacking = report(&world, &mut b, 1_000);
    a.outbox_grants.clear();
    a.on_reports(&[lacking], 0, &mut Vec::new());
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
    write(&mut b, &world, test_transaction(b_id, 1, 1), &mut out);
    let (theirs, _) = OwnChain::new(b_id)
        .sign_next(
            SYNC_ID,
            vec![test_transaction(b_id, 1, 2)],
            SyncOptions::default().packing(),
            a.login_keys(),
            &world.random,
        )
        .unwrap();
    let key = b.keys.batch_key(&World::epoch_key(1), 1);
    let theirs = theirs.seal(1, &key, 4_096, &world.random).unwrap();
    let mut out = Vec::new();
    b.claim_held(0);
    b.on_conflict_batches(b_id, 1, std::slice::from_ref(&theirs), false, 0, &mut out);
    assert!(
        b.reports.claim.is_none(),
        "no report names the batch given up"
    );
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
    // The old keys go, with a cut-off below that number: a relay that has B's batch all the same
    // cannot make its writes count twice. After a restart too.
    assert_eq!(b.given_up_keys(), [old]);
    assert_eq!(b.relay_faults[&b_id].number, 1);
}

/// Two batches that B's keys signed under one number are no such case: B takes new keys, and the
/// old ones stay for the app to remove, since a copy of the files may hold the other batch.
#[test]
fn two_histories_of_the_own_keys_give_no_number_up() {
    let (world, _, mut b) = two();
    let b_id = b.own_ids[0];
    let mut out = Vec::new();
    write(&mut b, &world, test_transaction(b_id, 1, 1), &mut out);
    let theirs = sealed_under(&world, &b, b_id, b.login_keys());
    b.on_conflict_batches(b_id, 1, &[theirs], false, 0, &mut out);
    let told = Notice::Equivocation {
        device_id: b_id,
        number: 1,
    };
    assert_eq!(b.notices, [told]);
    assert_eq!(b.given_up(&b_id), None);
}

#[test]
fn new_keys_the_relay_refuses_bring_the_old_keys_back_and_a_reset_works() {
    let (mut world, _, mut b) = two();
    let old = b.fingerprint;
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    b.replace_keys(new, &world.random, &mut Vec::new()).unwrap();
    let add = Entry::decode(&b.outbox_entries[0]).unwrap().hash();
    b.appended(1, 1, &[refused(), stored()], 0, &mut Vec::new());
    // The old keys log in and ask for the entry; the relay does not serve it, so the refusal
    // stands.
    b.logged_in();
    assert!(matches!(next(&mut b), Body::GetHeads { .. }));
    assert!(matches!(next(&mut b), Body::FetchEntries { want, .. } if want.first() == Some(&add)));
    let mut out = Vec::new();
    b.on_entries(&[], false, 0, &mut out);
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
    reset_now(&mut b, identity, &[], &world.random);
    let reset = Entry::decode(b.outbox_entries.back().unwrap()).unwrap();
    assert!(!reset.body().parents.contains(&add));
}

/// B seals batches 1 (writes 1 to 2) and 2 (write 3) under its id; the relay holds another
/// batch 2, signed by another holder of the epoch's key. Batch 2 is dropped, and the chain goes
/// back whole to batch 1: its number, hash and last write, as the file keeps it once the batch
/// is forgotten. A restart that kept both batches unacknowledged drops it the same way.
#[test]
fn a_dropped_own_batch_takes_the_chain_back_to_its_last_write() {
    let (world, a, mut b) = two();
    let id = b.own_ids[0];
    let mut out = Vec::new();
    b.unsealed
        .extend([(1, 2), (3, 1)].map(|(first, count)| vec![test_transaction(id, first, count)]));
    b.seal(0, &world.random, &mut out).unwrap();
    let recorded: Vec<(OwnChain, Vec<u8>)> = out
        .iter()
        .filter_map(|action| match action {
            Action::RecordOwnBatch { chain, object, .. } => Some((*chain, object.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(recorded.len(), 2, "two batches sealed");
    let (first, _) = recorded[0];
    assert_eq!((first.number, first.last_write), (1, 2));
    // Another batch 2 under B's id, chained to B's batch 1 and signed by A's keys.
    let (theirs, _) = first
        .sign_next(
            SYNC_ID,
            vec![test_transaction(id, 3, 1)],
            SyncOptions::default().packing(),
            &a.device,
            &world.random,
        )
        .unwrap();
    let key = b.keys.batch_key(&World::epoch_key(1), 1);
    let theirs = theirs.seal(1, &key, 4_096, &world.random).unwrap();
    let dropped = |out: &[Action]| {
        out.iter()
            .find_map(|a| match a {
                Action::OwnBatchesDropped { from, chain, .. } => Some((*from, *chain)),
                _ => None,
            })
            .expect("dropped")
    };

    let mut out = Vec::new();
    b.on_conflict_batches(id, 2, std::slice::from_ref(&theirs), false, 0, &mut out);
    let (from, chain) = dropped(&out);
    assert_eq!(from, 2);
    assert_eq!(chain, first, "the chain is batch 1's, last write included");
    assert_eq!(b.chains[&id], first);

    // After a restart: the file holds both batches, unacknowledged, and the chain at batch 2.
    let entries: Vec<Vec<u8>> = b.list.entries().map(Entry::encode).collect();
    let grant = make_grant(
        &SYNC_ID,
        1,
        &World::epoch_key(1),
        b.device.public_keys(),
        &a.device,
        &world.random,
    )
    .unwrap();
    let mut device = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    std::mem::swap(&mut device, &mut b.device);
    let stored = Stored {
        sync_id: SYNC_ID,
        identity: b.list.identity(),
        device,
        device_ids: b.own_ids.clone(),
        entries,
        grants: vec![grant],
        batches: Vec::new(),
        version_vector: BTreeMap::from([(id, 3)]),
        chains: vec![recorded[1].0],
        unacknowledged: recorded
            .iter()
            .map(|(_, object)| super::super::events::Unacknowledged {
                object: object.clone(),
                transactions: 1,
                before: None,
                sent: false,
            })
            .collect(),
        state: SyncState {
            created: true,
            ..SyncState::default()
        },
        report_sequence: 0,
        reports: Vec::new(),
        previous_device: None,
        excluded: BTreeSet::new(),
        snapshots: Vec::new(),
    };
    let mut restarted = DatabaseSync::resume(stored).unwrap();
    restarted.core_state(1, 0, Vec::new(), BTreeMap::new());
    let mut out = Vec::new();
    restarted.on_conflict_batches(id, 2, std::slice::from_ref(&theirs), false, 0, &mut out);
    assert_eq!(dropped(&out), (2, first), "the same after a restart");
    assert_eq!(restarted.chains[&id], first);
}

/// B sealed batch 1 under its id and then took new keys, and the relay holds another batch 1
/// under the old id. Nothing is sealed under the new id before the relay answered for the old
/// batch: a write there saw it, and would wait on every device for good once it is dropped.
/// Then new keys are asked for again, since what was dropped moves only with a change of keys:
/// at once, or when the change under way ends.
#[test]
fn nothing_is_sealed_after_an_earlier_batch_the_relay_may_refuse() {
    for ends_first in [false, true] {
        let (world, _, mut b) = two();
        let old_id = b.own_ids[0];
        let mut out = Vec::new();
        write(&mut b, &world, test_transaction(old_id, 1, 1), &mut out);
        let other = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        let theirs = sealed_under(&world, &b, old_id, &other);
        let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        b.replace_keys(new, &world.random, &mut out).unwrap();
        let new_id = b.own_ids[0];
        let stored = Outcome {
            code: 0,
            value: Value::Null,
        };
        let ask = |b: &mut DatabaseSync| {
            b.take_queued()
                .iter()
                .any(|a| matches!(a, Action::NewKeysNeeded { .. }))
        };
        let mut out = Vec::new();
        if ends_first {
            b.appended(1, 1, &[stored.clone(), stored.clone()], 0, &mut out);
            assert!(b.lifecycle.is_settled());
            write(&mut b, &world, test_transaction(new_id, 1, 1), &mut out);
            assert!(b.has_unsealed(), "it waits for the batch before it");
        }
        b.on_conflict_batches(old_id, 1, std::slice::from_ref(&theirs), false, 0, &mut out);
        if !ends_first {
            b.appended(1, 1, &[stored.clone(), stored], 0, &mut out);
        }
        let asked = |a: &Action| matches!(a, Action::NewKeysNeeded { .. });
        assert!(out.iter().any(asked) || ask(&mut b), "{ends_first}");
        assert!(!b.may_seal());
    }
}

/// The cut-off of B's earlier keys excludes batch 1, which B sealed under them and the relay never
/// took. Its writes move with new keys, unless they could reach the others twice: it was sent and
/// no answer came, the relay shows a batch 1, or another copy of the files may hold it too. Then
/// the app is told.
#[test]
fn an_own_batch_above_a_cut_off_moves_or_is_told_of() {
    let beyond = Outcome {
        code: ErrorCode::BeyondCutoff.code(),
        value: Value::Uint(0),
    };
    let too_large = Outcome {
        code: ErrorCode::TooLarge.code(),
        value: Value::Uint(0),
    };
    // Whether it was sent, and the relay's answer to that.
    for (there, copied, sent, answer) in [
        (None, false, false, None),
        (Some(1), false, false, None),
        (None, true, false, None),
        (None, false, true, None),
        (None, false, true, Some(beyond)),
        // Stored all the same: it is told of, since it counts nowhere.
        (None, false, true, Some(stored())),
        // The operator lowered a limit.
        (None, false, true, Some(too_large)),
    ] {
        let (world, _, mut b) = two();
        let (old, old_id) = (b.fingerprint, b.own_ids[0]);
        let mut out = Vec::new();
        write(&mut b, &world, test_transaction(old_id, 1, 1), &mut out);
        let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
        b.replace_keys(new, &world.random, &mut out).unwrap();
        b.appended(1, 1, &[stored(), stored()], 0, &mut out);
        b.remove_now(&[old], &world.random, &mut out).unwrap();
        b.relay = Some(DatabaseHeads {
            sync_id: SYNC_ID,
            batch_heads: there.map(|there| (old_id, there)).into_iter().collect(),
            entry_heads: Vec::new(),
            reports: 0,
            snapshot: None,
        });
        if copied {
            b.ids_copied(vec![(old_id, 1)]);
        }
        let moves = there.is_none()
            && !copied
            && (!sent || answer.as_ref().is_some_and(|answer| answer.code != 0));
        if sent {
            b.batches_go(&[(old_id, 1)], &mut out);
            b.settle_unreachable(&mut out);
            assert_eq!(b.unacked.len(), 1, "the answer can still come");
            if let Some(answer) = answer {
                b.on_put_results(&[(old_id, 1)], &[answer], 0, &mut out);
            }
            b.batches_lost();
        }
        b.appended(1, 0, &[stored()], 0, &mut out);
        b.take_queued();
        b.settle_unreachable(&mut out);
        assert!(b.unacked.is_empty());
        let has = |wanted: fn(&Action) -> bool| out.iter().any(wanted);
        assert_eq!(has(|a| matches!(a, Action::NewKeysNeeded { .. })), moves);
        assert_eq!(
            has(|a| matches!(a, Action::OwnBatchesDropped { from: 1, .. })),
            moves
        );
        let told = Notice::BatchesLeftOut {
            device: old,
            batches: 1,
        };
        assert_eq!(
            b.notices.contains(&told),
            !moves,
            "{there:?} {copied} {sent}"
        );
        assert_eq!(has(|a| matches!(a, Action::KeepNotices { .. })), !moves);
    }
}

/// B sealed `count` batches of one write under its keys, which the relay has unless `lost`. Then it
/// took new keys, which A knows. Gives also B's earlier keys and id.
fn moved(count: usize, lost: bool) -> (World, DatabaseSync, DatabaseSync, Fingerprint, DeviceId) {
    let (world, mut a, mut b) = two();
    let (old, old_id) = (b.fingerprint, b.own_ids[0]);
    let mut out = Vec::new();
    for write_number in 1..=count as u64 {
        let transaction = test_transaction(old_id, write_number, 1);
        b.own_transactions(vec![transaction], 0);
        b.flush_window();
        b.seal(0, &world.random, &mut out).unwrap();
        if !lost {
            b.on_put_results(&[(old_id, write_number)], &[stored()], 0, &mut out);
        }
    }
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    b.replace_keys(new, &world.random, &mut out).unwrap();
    a.on_entries(&[b.outbox_entries[0].clone()], false, 0, &mut out);
    b.appended(1, 1, &[stored(), stored()], 0, &mut out);
    (world, a, b, old, old_id)
}

/// Another device's cut-off comes while an entry of this device is on its way. What it leaves out
/// is told once that is answered, also after a restart in between, and what this device's own
/// removal leaves out is not told again.
#[test]
fn what_a_cut_off_leaves_out_is_told_after_an_own_entry_is_answered() {
    for (own_removal, code, restarts) in [
        (false, 0, false),
        (false, 0, true),
        (false, ErrorCode::InvalidEntry.code(), false),
        (true, 0, false),
        (true, 0, true),
        (true, ErrorCode::ListChanged.code(), false),
    ] {
        let case = format!("own removal {own_removal}, {code}, restarts {restarts}");
        let (world, mut a, mut b, old, _) = moved(2, false);
        let mut out = Vec::new();
        if own_removal {
            b.remove_now(&[old], &world.random, &mut out).unwrap();
        } else {
            let (epoch, to) = (b.list.state().highest_epoch() + 1, [a.fingerprint]);
            b.start_epoch(epoch, Kind::Rotate, &to, None, &world.random, &mut out)
                .unwrap();
        }
        // A holds none of the batches: its cut-off is 0.
        a.remove_now(&[old], &world.random, &mut Vec::new())
            .unwrap();
        b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut out);
        assert_eq!(b.notices, [], "{case}");
        if restarts {
            b.resume_own_cutoffs();
        }
        let grants = b.outbox_grants.len();
        let mut results = vec![Outcome {
            code,
            value: Value::Uint(0),
        }];
        results.resize(1 + grants, stored());
        b.appended(1, grants, &results, 0, &mut out);
        let told = Notice::BatchesLeftOut {
            device: old,
            batches: 2,
        };
        assert!(b.notices.contains(&told), "{case}: {:?}", b.notices);
        b.clear_notices(&mut out);
        b.after_list_change();
        let is_told = |notice: &Notice| matches!(notice, Notice::BatchesLeftOut { .. });
        assert!(!b.notices.iter().any(is_told), "{case}: told once");
    }
}

/// B sent three batches of its earlier keys and heard no answer, and the relay's heads show them.
/// Gives those heads and the batches.
fn unanswered() -> (DatabaseSync, DeviceId, DatabaseHeads, Vec<Vec<u8>>) {
    let (world, _, mut b) = two();
    let old_id = b.own_ids[0];
    let mut out = Vec::new();
    let writes = [1, 2, 3].map(|first| vec![test_transaction(old_id, first, 1)]);
    b.unsealed = writes.into();
    b.seal(0, &world.random, &mut out).unwrap();
    b.own_ids = vec![[9; 16]];
    let own = b.unacked.iter().map(|batch| batch.object().to_vec());
    let own = own.collect();
    b.batches_go(&[(old_id, 1), (old_id, 2), (old_id, 3)], &mut out);
    b.batches_lost();
    let heads = DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: [(old_id, 3)].into(),
        entry_heads: b.list.state().heads().iter().copied().collect(),
        reports: 0,
        snapshot: None,
    };
    (b, old_id, heads, own)
}

/// Own batches that the relay's heads show are fetched, from the first. Those that come as this
/// device signed them are stored, up to the first that is missing or another's. For the rest the
/// next answer to the batches decides.
#[test]
fn own_batches_the_relay_shows_are_looked_at() {
    // What comes for each number: the own batch, or other bytes. Whether there is more. Then
    // how many are stored, and whether the rest is asked for.
    type Reply = &'static [(usize, bool)];
    let cases: [(Reply, bool, usize, bool); 9] = [
        (&[(1, true), (2, true), (3, true)], false, 3, false),
        (&[(1, true), (2, true)], true, 2, true),
        (&[(1, true), (2, true)], false, 2, false),
        (&[(1, false), (2, true), (3, true)], false, 0, false),
        (&[(1, true), (2, false), (3, true)], true, 1, false),
        (&[(1, true), (3, true)], true, 1, false),
        (&[(2, true), (3, true)], false, 0, false),
        (&[(1, false)], true, 0, false),
        (&[], true, 0, false),
    ];
    for (reply, more, stored, asks_on) in cases {
        let what = format!("{reply:?}, more {more}");
        let (mut b, old_id, heads, own) = unanswered();
        b.on_heads(heads, true);
        assert_eq!(b.next_look(), Some((old_id, 1)), "{what}");
        let reply: Vec<Vec<u8>> = reply
            .iter()
            .map(|&(number, is_own)| {
                let mut object = own[number - 1].clone();
                if !is_own {
                    *object.last_mut().unwrap() ^= 1;
                }
                object
            })
            .collect();
        let mut out = Vec::new();
        b.on_conflict_batches(old_id, 1, &reply, more, 0, &mut out);
        assert_eq!(b.unacked.len(), 3 - stored, "{what}");
        let next = asks_on.then_some((old_id, stored as u64 + 1));
        assert_eq!(b.next_look(), next, "{what}");
        assert_eq!(b.is_looked_for(&old_id), asks_on, "{what}");
        assert_eq!(b.notices, [], "{what}");
        assert_eq!(b.take_queued(), [], "{what}");
        assert!(b.relay_faults.is_empty(), "{what}");
    }
}

/// The fetch may fail three times. A refusal is one: also the one of a relay that deleted the first
/// of the batches, since a snapshot covers them.
#[test]
fn own_batches_the_relay_shows_are_not_looked_for_without_end() {
    let (mut b, old_id, heads, _) = unanswered();
    let asked = super::Requested::Conflict(old_id, 1);
    for refused in [true, false, true] {
        b.on_heads(heads.clone(), true);
        assert!(b.is_looked_for(&old_id));
        if refused {
            b.refused(&asked, ErrorCode::SnapshotRequired, 0);
        } else {
            b.cut_off(&asked);
        }
    }
    b.on_heads(heads, true);
    assert!(!b.is_looked_for(&old_id));
}

/// The relay refused the first batch each time, so what its heads show there is another's: that
/// batch is not looked at, nor are those after it.
#[test]
fn own_batches_after_one_the_relay_refused_are_not_looked_at() {
    let (mut b, _, heads, _) = unanswered();
    b.unacked[0].set_refused();
    b.on_heads(heads, true);
    assert_eq!(b.next_look(), None);
}

/// A batch under an own id that comes before those it follows is left. The next request asks for
/// them at once, unless it leaves the id out: then the same batch would come again without end.
#[test]
fn a_batch_that_comes_too_early_is_not_asked_for_without_end() {
    for is_refused in [false, true] {
        let (mut b, old_id, _, own) = unanswered();
        b.fetch_from(old_id, 1);
        b.held.clear();
        if is_refused {
            b.refused.insert(old_id);
        }
        let mut out = Vec::new();
        b.on_batches(vec![own[2].clone()], false, 0, &mut out);
        assert!(b.held.is_empty(), "refused before: {is_refused}");
        assert_eq!(b.batches_due, !is_refused);
    }
}

/// The header of a snapshot that C made, with `frontier`.
fn snapshot_of_c(sync: &DatabaseSync, frontier: Frontier) -> Vec<u8> {
    let world = World::new();
    let body = HeaderBody {
        sync_id: SYNC_ID,
        snapshot_id: [5; 16],
        previous: None,
        heads: sync.list.state().heads().iter().copied().collect(),
        frontier,
        epoch: 1,
        address: [3; 32],
        size: 10,
        content: ContentForm {
            compression: Compression::LZ4,
            size: 30,
        },
        signer: world.fingerprint('C'),
    };
    let header = SnapshotHeader::sign(body, world.device('C'), &world.random);
    header.unwrap().encode()
}

/// The relay deleted the first two batches, as a snapshot covers them, and holds another's bytes
/// under the third number. Its answers say so: `gap` for those, and `conflict`. The third is judged,
/// and the first two are stored only if a snapshot shows them: another copy may have sent others.
#[test]
fn a_batch_refused_beside_deleted_ones_is_not_taken_for_stored() {
    let (mut b, old_id, _, _) = unanswered();
    let mut out = Vec::new();
    let sent = [1, 2, 3].map(|number| (old_id, number));
    b.batches_go(&sent, &mut out);
    let refusal = |code: ErrorCode, value| Outcome {
        code: code.code(),
        value,
    };
    let results = [
        refusal(ErrorCode::Gap, Value::Uint(4)),
        refusal(ErrorCode::Gap, Value::Uint(4)),
        refusal(ErrorCode::Conflict, Value::Bytes(vec![0; 32])),
    ];
    let waits = |b: &DatabaseSync| -> Vec<u64> {
        let own = b.unacked.iter();
        own.map(super::send::OwnBatch::number).collect()
    };
    for times in 1..=3 {
        b.on_put_results(&sent, &results, 0, &mut out);
        assert_eq!(waits(&b), [1, 2, 3]);
        let told = Notice::RelayFault {
            device_id: old_id,
            number: 1,
        };
        assert_eq!(b.notices.contains(&told), times == 3, "{times}");
    }
    let shown = b.own_hash(old_id, 2).unwrap();
    let header = snapshot_of_c(&b, [(old_id, (2, shown))].into());
    b.on_snapshot(Some(header), 0, &mut out);
    b.on_put_results(&sent, &results, 0, &mut out);
    assert_eq!(waits(&b), [3]);
    assert!(b.conflicts.contains(&(old_id, 3)));
}

/// This device removed the keys of an id left to another copy, and another device removed them too:
/// what the other's entry counts is not known here, so the writes stay and the app is told.
#[test]
fn an_id_that_another_device_removed_too_does_not_move() {
    for others_too in [false, true] {
        let (world, mut a, mut b) = two();
        let (gone, id) = (world.fingerprint('C'), world.id('C'));
        let mut out = Vec::new();
        a.remove_now(&[gone], &world.random, &mut out).unwrap();
        b.remove_now(&[gone], &world.random, &mut out).unwrap();
        let (own, others) = (b.outbox_entries[0].clone(), a.outbox_entries[0].clone());
        let grants = b.outbox_grants.len();
        if others_too {
            b.on_entries(&[others], false, 0, &mut out);
        }
        b.appended(1, grants, &vec![stored(); 1 + grants], 0, &mut out);
        let own = Entry::decode(&own).unwrap().hash();
        let left = b.left_id(id, 1, &[own]).unwrap();
        assert_eq!((left.device_id, left.may_move), (id, !others_too));
        assert_eq!(b.left_id(id, 1, &[]), None);
    }
}

/// B's own removal of its earlier keys leaves out a batch, which the change tells: the removal
/// stored, it is not told a second time.
#[test]
fn what_an_own_removal_leaves_out_is_not_told_twice() {
    let (world, _, mut b, old, old_id) = moved(2, false);
    let mut out = Vec::new();
    // A batch given up: the cut-off is below it.
    let faults = super::RelayFaults {
        number: 2,
        times: 3,
    };
    b.relay_faults.insert(old_id, faults);
    b.remove_now(&[old], &world.random, &mut out).unwrap();
    assert!(b.list.state().cutoffs()[&old_id].number < 2);
    let grants = b.outbox_grants.len();
    b.appended(1, grants, &vec![stored(); 1 + grants], 0, &mut out);
    b.after_list_change();
    assert_eq!(b.notices, []);
}

/// The relay refuses a `putBatches` as a whole, or stops the database for it. It took none, but
/// may have taken one of an earlier time: a cut-off below the batch is decided about, and what is
/// in it is told of.
#[test]
fn a_put_refused_as_a_whole_does_not_hold_up_what_a_cut_off_leaves_out() {
    for stops in [false, true] {
        let (world, mut a, mut b, old, old_id) = moved(1, true);
        let mut out = Vec::new();
        let sent = vec![(old_id, 1)];
        b.batches_go(&sent, &mut out);
        if stops {
            b.stop(ErrorCode::QuotaExceeded);
        } else {
            b.refused(&super::Requested::Put(sent), ErrorCode::RateLimited, 1000);
        }
        a.remove_now(&[old], &world.random, &mut Vec::new())
            .unwrap();
        b.on_entries(&[a.outbox_entries[0].clone()], false, 0, &mut out);
        b.settle_unreachable(&mut out);
        assert!(b.unacked.is_empty(), "stops {stops}");
        let told = Notice::BatchesLeftOut {
            device: old,
            batches: 1,
        };
        assert!(b.notices.contains(&told), "stops {stops}");
    }
}

/// A thief who put junk under B's numbers used up what B gives up in a day. Its removal ends
/// that: B gives the next number up at once, and does not wait an hour to ask for it (7.5). The
/// removal of B's own earlier keys does not.
#[test]
fn the_removal_of_another_device_lets_numbers_be_given_up_again() {
    for by_other in [false, true] {
        let (world, mut a, mut b, old, old_id) = moved(1, true);
        let mut out = Vec::new();
        b.gave_up_at = vec![10, 20, 30];
        let junk = [vec![0x5a; 200]];
        for _ in 0..3 {
            b.on_conflict_batches(old_id, 1, &junk, false, 1000, &mut out);
        }
        assert!(b.blocked.contains_key(&old_id), "it waits an hour");
        let mut removes = |b: &mut DatabaseSync, device| {
            let mut out = Vec::new();
            let by = if by_other { &mut a } else { &mut *b };
            by.remove_now(&[device], &world.random, &mut out).unwrap();
            let entry = by.outbox_entries.pop_back().unwrap();
            if by_other {
                b.on_entries(&[entry], false, 0, &mut out);
            } else {
                b.outbox_entries.push_back(entry);
                assert!(!b.gave_up_at.is_empty(), "the relay may refuse it");
                let grants = b.outbox_grants.len();
                b.appended(1, grants, &vec![stored(); 1 + grants], 0, &mut out);
            }
            out.extend(b.take_queued());
            out
        };
        let gone = Action::GaveUpAt {
            sync_id: SYNC_ID,
            times: Vec::new(),
        };
        let c = world.fingerprint('C');
        let kept = removes(&mut b, c);
        assert!(kept.contains(&gone), "by the other device: {by_other}");
        assert_eq!(b.gave_up_at, [] as [u64; 0]);
        assert_eq!(b.blocked.get(&old_id), None);
        b.gave_up_at = vec![10];
        removes(&mut b, old);
        assert_eq!(b.gave_up_at, [10], "keys of its own are no thief");
    }
}

/// An earlier id's batches that the relay will not take, against what this device's list or chain
/// says, hold nothing back for good.
#[test]
fn an_earlier_id_the_relay_contradicts_holds_nothing_back() {
    let (world, _, mut b) = two();
    let old_id = b.own_ids[0];
    let mut out = Vec::new();
    write(&mut b, &world, test_transaction(old_id, 1, 1), &mut out);
    b.own_ids = vec![[9; 16]];
    assert!(!b.may_seal());
    b.blocked.insert(old_id, u64::MAX);
    assert!(
        !b.may_seal(),
        "refused for its size: what is written now saw it"
    );
    b.holds_nothing_back.insert(old_id);
    assert!(b.may_seal());
    b.conflicts.insert((old_id, 1));
    assert!(!b.may_seal(), "the relay's bytes are being fetched");
}

/// A relay that says `beyondCutoff` of an earlier id, with no such cut-off in the list, holds the
/// new id back for three tries only.
#[test]
fn a_cut_off_nobody_made_does_not_hold_the_new_id_back_for_good() {
    let (world, _, mut b) = two();
    let old_id = b.own_ids[0];
    let mut out = Vec::new();
    write(&mut b, &world, test_transaction(old_id, 1, 1), &mut out);
    b.own_ids = vec![[9; 16]];
    let beyond = [Outcome {
        code: ErrorCode::BeyondCutoff.code(),
        value: Value::Uint(0),
    }];
    let mut now = 0;
    for tries in 1..=3 {
        assert!(!b.may_seal(), "{tries}");
        b.on_put_results(&[(old_id, 1)], &beyond, now, &mut out);
        now += b.options.retry_later;
        b.waits_tick(now);
    }
    assert!(b.may_seal());
    assert_eq!(b.unacked.len(), 1, "it is sent again in the next session");
}

/// A relay fills the notices with faults of its own. What a change of devices did is told all
/// the same, however much of it there is, and so is what concerns the database.
#[test]
fn a_flood_of_notices_leaves_room_for_what_a_change_did() {
    let (_, _, mut b) = two();
    let device_id = b.own_ids[0];
    for number in 1..200 {
        b.notice(Notice::RelayFault { device_id, number });
    }
    assert_eq!(b.notices.len(), super::MAX_NOTICES);
    let told = |device: u8| {
        let device = [device; 32];
        let undone = Notice::RemovalUndone {
            device,
            by: [0; 32],
        };
        [Notice::BatchesLeftOut { device, batches: 1 }, undone]
    };
    for device in 0..50 {
        for notice in told(device) {
            b.notice(notice);
        }
    }
    b.notice(Notice::ResetAdvised);
    for number in 200..300 {
        b.notice(Notice::RelayFault { device_id, number });
    }
    let all = (0..50).flat_map(told);
    assert!(all.into_iter().all(|notice| b.notices.contains(&notice)));
    assert!(b.notices.contains(&Notice::ResetAdvised));
    assert_eq!(b.notices.len(), super::MAX_NOTICES + 100);
    assert_eq!(b.kept_notices().len(), 100);
}

#[test]
fn a_restart_after_new_keys_for_a_conflict_resumes_and_reports() {
    let (world, _, mut b) = two();
    let old_id = b.own_ids[0];
    let mut out = Vec::new();
    write(&mut b, &world, test_transaction(old_id, 1, 1), &mut out);
    assert_eq!(b.unacked.len(), 1, "batch 1 sealed");
    // Another holder of the epoch's key wrote batch 1 under B's id: `batchConflict`.
    let other = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let theirs = sealed_under(&world, &b, old_id, &other);
    let mut out = Vec::new();
    b.on_conflict_batches(old_id, 1, std::slice::from_ref(&theirs), false, 0, &mut out);
    // The batch the relay never takes is dropped, and the chain goes back to what it holds.
    let dropped = out.iter().find_map(|a| match a {
        Action::OwnBatchesDropped { from, chain, .. } => Some((*from, *chain)),
        _ => None,
    });
    let (from, chain) = dropped.expect("dropped");
    assert_eq!((from, chain.number, chain.last_write), (1, 0, 0));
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
    // The core still has a cut-off that a reset took away: the app ended before it was told.
    let lifted = [7; 16];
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
        state: SyncState {
            created: true,
            earlier_keys: vec![(old, sequence)],
            ..SyncState::default()
        },
        report_sequence: b.reports.sequence,
        reports: Vec::new(),
        previous_device: None,
        excluded: BTreeSet::from([lifted]),
        snapshots: Vec::new(),
    };
    let mut resumed = DatabaseSync::resume(stored).unwrap();
    resumed.session = Session::Open;
    resumed.list_fetched = true;
    resumed.core_state(1, 0, Vec::new(), BTreeMap::new());
    assert_eq!(resumed.own_ids, [new_id]);
    let told = Action::Cutoff {
        sync_id: SYNC_ID,
        device_id: lifted,
        last_write: None,
    };
    assert_eq!(resumed.take_queued(), [told]);
    let status = resumed.status(crate::protocol::State::Syncing);
    let earlier = status
        .devices
        .iter()
        .find(|d| d.fingerprint == old)
        .unwrap();
    assert!(earlier.current && earlier.earlier_keys_of_this_device);
    report(&world, &mut resumed, 10_000);
}

/// The relay refuses A's removal of C: the entry leaves A's list, and the removal stays asked
/// for. Nothing is sealed under the key C holds until the removal, made again, is stored (7.7).
#[test]
fn a_refused_removal_stays_asked_for_and_holds_writes_back() {
    let (world, mut a, _) = two();
    let c = world.fingerprint('C');
    a.remove_now(&[c], &world.random, &mut Vec::new()).unwrap();
    let removal = Entry::decode(&a.outbox_entries[0]).unwrap().hash();
    assert!(!a.list.state().is_current(&c));
    // C's id has a cut-off now: the core is told (6.6).
    let cutoff = |last_write| Action::Cutoff {
        sync_id: SYNC_ID,
        device_id: world.id('C'),
        last_write,
    };
    assert!(a.take_queued().contains(&cutoff(Some(0))));
    let grants = a.outbox_grants.len();
    let mut results = vec![refused()];
    results.extend((0..grants).map(|_| stored()));
    let mut out = Vec::new();
    a.appended(1, grants, &results, 0, &mut out);
    assert!(a.list.entry(&removal).is_none());
    assert!(a.list.state().is_current(&c));
    assert!(
        a.take_queued().contains(&cutoff(None)),
        "C's work is taken back"
    );
    let status = a.status(State::UpToDate);
    assert_eq!(status.error.map(|e| e.name), Some("invalidEntry"));
    assert_eq!(status.state, State::Waiting);
    assert_eq!(status.change.unwrap().devices, [c]);
    write(
        &mut a,
        &world,
        test_transaction(A_ID, 1, 1),
        &mut Vec::new(),
    );
    assert!(a.unacked.is_empty(), "sealed under a key C holds");

    // The relay answers with what it holds, and the removal is made again after the wait.
    a.heads_due = false;
    a.on_heads(heads_of(&a, &[], 0), true);
    a.on_entries(&[], false, 0, &mut Vec::new());
    a.prepare(29_999, &world.random, &mut Vec::new()).unwrap();
    assert!(a.outbox_entries.is_empty());
    a.prepare(30_000, &world.random, &mut Vec::new()).unwrap();
    let grants = a.outbox_grants.len();
    let mut out = Vec::new();
    a.appended(1, grants, &vec![stored(); 1 + grants], 0, &mut out);
    assert!(out.contains(&Action::Change {
        sync_id: SYNC_ID,
        change: None,
    }));
    a.seal(0, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(a.unacked.len(), 1);
    assert_eq!(a.status(State::UpToDate).change, None);
}

/// Nothing is sealed under the key of an epoch this device started until the relay stores
/// the entry; when the relay refuses it, the key is forgotten and granted to no one, even to
/// the device the refused removal named, whose report says it lacks it (7.9).
#[test]
fn the_key_of_a_refused_own_epoch_is_never_used() {
    let (world, mut a, b) = two();
    let c = world.fingerprint('C');
    let a_id = a.own_ids[0];
    a.remove_now(&[c], &world.random, &mut Vec::new()).unwrap();
    let removal = Entry::decode(&a.outbox_entries[0]).unwrap();
    let (epoch, check) = (
        removal.body().epoch().unwrap(),
        *removal.body().key_check_and_grant().unwrap().0,
    );
    assert!(a.keys.holds_check(epoch, &check));
    write(
        &mut a,
        &world,
        test_transaction(a_id, 1, 1),
        &mut Vec::new(),
    );
    assert!(
        a.unacked.is_empty(),
        "nothing sealed before the relay stores the removal"
    );
    let grants = a.outbox_grants.len();
    let mut results = vec![refused()];
    results.extend((0..grants).map(|_| stored()));
    a.appended(1, grants, &results, 0, &mut Vec::new());
    assert!(
        !a.keys.holds_check(epoch, &check),
        "the refused epoch's key is gone"
    );
    // C's report says it lacks a key: neither that one nor any other goes to C.
    a.reports.owed.insert((c, epoch, check));
    let epoch_1 = cairndb_crypto::database_key_check(&World::epoch_key(1), &SYNC_ID, 1);
    a.reports.owed.insert((c, 1, epoch_1));
    a.give_owed_grants(&world.random, &mut Vec::new()).unwrap();
    assert!(a.outbox_grants.is_empty());
    drop(b);
}

/// Two removals asked for one after the other are one change, and a restart keeps it: nothing
/// is sealed until the relay stored both (7.7).
#[test]
fn removals_asked_for_add_up_and_survive_a_restart() {
    let (world, mut a, b) = two();
    let c = world.fingerprint('C');
    let mut out = Vec::new();
    a.remove_devices(&[c], false, &mut out).unwrap();
    a.remove_devices(&[b.fingerprint], false, &mut out).unwrap();
    let Some(Action::Change { change, .. }) = out.pop() else {
        panic!("the change is kept");
    };
    a.change = Change::default();
    a.resume_change(change);
    let mut both = vec![b.fingerprint, c];
    both.sort_unstable();
    let pending = a.status(State::UpToDate).change.unwrap();
    assert_eq!(pending.devices, both);
    assert_eq!(pending.waits_for, ChangeWait::Relay);
    write(
        &mut a,
        &world,
        test_transaction(A_ID, 1, 1),
        &mut Vec::new(),
    );
    assert!(a.unacked.is_empty());

    a.heads_due = false;
    a.on_heads(heads_of(&a, &[], 0), true);
    a.on_entries(&[], false, 0, &mut Vec::new());
    a.prepare(0, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(a.outbox_entries.len(), 2, "one for each");
    let refused_change = a.remove_devices(&[a.fingerprint], false, &mut Vec::new());
    assert_eq!(refused_change, Err(Error::InvalidValue));
    let grants = a.outbox_grants.len();
    let mut out = Vec::new();
    a.appended(2, grants, &vec![stored(); 2 + grants], 0, &mut out);
    assert_eq!(a.status(State::UpToDate).change, None);
    a.seal(0, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(a.unacked.len(), 1);
}

/// The last write a cut-off accepts counts only batches proven on its chain: a batch held but
/// quarantined (9.4 step 7) holds it below that batch's first write, and the core is told
/// again whenever the number changes (6.6).
#[test]
fn a_cutoff_accepts_only_batches_proven_on_its_chain() {
    let (world, mut a, b) = two();
    let c = world.fingerprint('C');
    let c_id = world.id('C');
    let link = |quarantined| Link {
        hash: [1; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 5,
        quarantined,
    };
    a.held.insert((c_id, 1), link(false));
    a.processed.insert(c_id, 1);
    a.remove_now(&[c], &world.random, &mut Vec::new()).unwrap();
    let cutoff = |last_write| Action::Cutoff {
        sync_id: SYNC_ID,
        device_id: c_id,
        last_write: Some(last_write),
    };
    assert!(
        a.take_queued().contains(&cutoff(5)),
        "batch 1 is the cut-off's"
    );
    a.held.insert((c_id, 1), link(true));
    let mut out = Vec::new();
    a.give_cutoffs(false, &mut out);
    assert_eq!(out, [cutoff(0)], "a quarantined batch is not proven");
    a.held.insert((c_id, 1), link(false));
    out.clear();
    a.give_cutoffs(false, &mut out);
    assert_eq!(out, [cutoff(5)], "given again once proven");
    out.clear();
    a.give_cutoffs(false, &mut out);
    assert_eq!(out, [], "nothing changed");
    // Batch 1 held under another hash than the one the removal named: the chain splits at or
    // below it, nothing is accepted, and it is a possible equivocation.
    let mut other = link(false);
    other.hash = [2; 32];
    a.held.insert((c_id, 1), other);
    a.give_cutoffs(false, &mut out);
    assert_eq!(out, [cutoff(0)]);
    assert!(a.notices.contains(&Notice::Equivocation {
        device_id: c_id,
        number: 1
    }));
    drop(b);
}

/// The relay refuses the entry adding new keys, but serves it when the old keys ask for it: it
/// stored it, so the new keys stay and the old ones may go (7.9).
#[test]
fn a_refusal_of_new_keys_the_relay_contradicts_keeps_them() {
    let (world, _, mut b) = two();
    let old = b.fingerprint;
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let new_fingerprint = new.public_keys().fingerprint();
    b.replace_keys(new, &world.random, &mut Vec::new()).unwrap();
    let add_bytes = b.outbox_entries[0].clone();
    let add = Entry::decode(&add_bytes).unwrap().hash();
    let mut out = Vec::new();
    b.appended(1, 1, &[refused(), stored()], 0, &mut out);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::ForgetEntries { .. }))
    );
    assert_eq!(
        b.take_queued(),
        [],
        "no keys are asked for on the relay's word"
    );
    assert!(b.list.entry(&add).is_some());
    assert_eq!(b.login_keys().public_keys().fingerprint(), old);
    assert_eq!(b.session, Session::Closed);
    b.logged_in();
    assert!(matches!(next(&mut b), Body::GetHeads { .. }));
    assert!(matches!(next(&mut b), Body::FetchEntries { want, .. } if want.first() == Some(&add)));
    let mut out = Vec::new();
    b.on_entries(&[add_bytes], false, 0, &mut out);
    assert!(out.contains(&Action::ForgetPreviousKeys {
        sync_id: SYNC_ID,
        fingerprint: old,
        sequence: 0,
    }));
    assert_eq!(b.login_keys().public_keys().fingerprint(), new_fingerprint);
    assert_eq!(b.take_queued(), []);
}

/// After a restart the new keys' login is refused with `notDevice`, but the relay serves the
/// entry adding them to the old keys: both keys are kept until it is known.
#[test]
fn a_new_keys_login_the_relay_refuses_is_checked_before_keys_are_dropped() {
    let (world, _, mut b) = two();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    b.replace_keys(new, &world.random, &mut Vec::new()).unwrap();
    let add_bytes = b.outbox_entries[0].clone();
    // A restart once the entry left the outbox: the answer is not known.
    b.outbox_entries.clear();
    b.outbox_grants.clear();
    b.lifecycle.previous.as_mut().unwrap().add = None;
    assert!(b.is_confirming_keys());
    let mut out = Vec::new();
    b.new_keys_login_refused(&mut out);
    assert_eq!(out, []);
    assert!(!b.is_confirming_keys(), "the old keys log in next");
    b.logged_in();
    assert!(matches!(next(&mut b), Body::GetHeads { .. }));
    assert!(matches!(next(&mut b), Body::FetchEntries { .. }));
    // The relay's first answer is not the last page: nothing is decided yet.
    let mut out = Vec::new();
    b.on_entries(&[], true, 0, &mut out);
    assert_eq!(out, []);
    assert!(matches!(next(&mut b), Body::FetchEntries { .. }));
    b.on_entries(&[add_bytes], false, 0, &mut out);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::ForgetPreviousKeys { .. }))
    );
}

/// Removing B and C at once: neither gets the key of either new epoch.
#[test]
fn a_removal_of_several_devices_grants_none_of_them() {
    let (world, mut a, b) = two();
    let c = world.fingerprint('C');
    a.remove_now(&[b.fingerprint, c], &world.random, &mut Vec::new())
        .unwrap();
    assert_eq!(a.outbox_entries.len(), 2);
    let recipients: Vec<_> = a
        .outbox_grants
        .iter()
        .map(|grant| cairndb_crypto::GrantHeader::read(grant).unwrap().recipient)
        .collect();
    assert_eq!(recipients, [a.fingerprint, a.fingerprint]);
}

/// A report sealed under epoch 1 and not sent yet is made again once A starts epoch 2.
#[test]
fn a_report_sealed_before_an_own_new_epoch_is_made_again() {
    let (world, mut a, _) = two();
    a.reports.wanted = true;
    a.make_reports_and_grants(1_000, &world.random, &mut Vec::new())
        .unwrap();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    assert_eq!(a.take_report(), None);
    assert!(a.reports.wanted);
}

/// B and C remove each other unseen: B is removed only by a removal that is not trusted, so
/// its cut-off is `[0, null]` without any device having chosen it. A reset names what A holds
/// of B instead (6.4 steps 8 and 9).
#[test]
fn a_reset_names_what_it_holds_where_no_trusted_removal_set_a_cut_off() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let zero = LastBatch {
        number: 0,
        hash: None,
    };
    let b_removes_c = world.remove('B', 'C', zero, 2, 4, &add_c);
    let c_removes_b = world.remove('C', 'B', zero, 2, 4, &add_c);
    let b_id = world.id('B');
    let (mut world, mut a, _) = syncs(
        world,
        &[&create, &add_b, &add_c, &b_removes_c, &c_removes_b],
    );
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    let state = a.list.state();
    assert!(!state.is_current(&world.fingerprint('C')));
    assert_eq!(state.cutoffs()[&b_id].number, 0);
    let held = Link {
        hash: [7; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 1,
        quarantined: false,
    };
    a.held.insert((b_id, 1), held);
    // Batch 2 is quarantined: nothing proves it is B's, so it is not named.
    let off_chain = Link {
        hash: [8; 32],
        previous: [9; 32],
        first_write: 2,
        last_write: 2,
        quarantined: true,
    };
    a.held.insert((b_id, 2), off_chain);
    a.processed.insert(b_id, 2);
    reset_now(&mut a, identity, &[], &world.random);
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(
        cutoffs[&b_id],
        LastBatch {
            number: 1,
            hash: Some([7; 32]),
        }
    );
}

/// C is this device's earlier keys, which a copy of its files has too (7.9): a thief can have
/// removed B with them. The reset does not keep them, so that removal does not count.
#[test]
fn a_reset_does_not_count_a_removal_signed_with_this_devices_earlier_keys() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let c_removes_b = world.remove('C', 'B', NOTHING_HELD, 2, 4, &add_c);
    let b_id = world.id('B');
    let (mut world, mut a, _) = syncs(world, &[&create, &add_b, &add_c, &c_removes_b]);
    a.resume_lifecycle(None, vec![(world.fingerprint('C'), 0)], None);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    assert_eq!(a.list.state().cutoffs()[&b_id].number, 0);
    let held = Link {
        hash: [7; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 1,
        quarantined: false,
    };
    a.held.insert((b_id, 1), held);
    a.processed.insert(b_id, 1);
    reset_now(&mut a, identity, &[], &world.random);
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(cutoffs[&b_id].number, 1);
}

/// A removes B without seeing B add C, so C's add does not stand and C is removed: no
/// removal names C, and a reset keeps C's `[0, null]`, so nothing C signed comes back, whatever
/// A holds of it (`spec/sync.md` 6.4 step 4, 7.8 step 3).
#[test]
fn a_reset_keeps_the_cutoff_of_a_device_whose_add_never_stood() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('B', 'C', 3, &add_b);
    let zero = LastBatch {
        number: 0,
        hash: None,
    };
    // A did not see B add C.
    let a_removes_b = world.remove('A', 'B', zero, 2, 3, &add_b);
    // B, removed, also removes C unseen: a removal that is not trusted does not make C's add
    // stand.
    let b_removes_c = world.remove('B', 'C', zero, 2, 4, &add_c);
    let c_id = world.id('C');
    let (mut world, mut a, _) = syncs(
        world,
        &[&create, &add_b, &add_c, &a_removes_b, &b_removes_c],
    );
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    assert_eq!(a.list.state().cutoffs()[&c_id].number, 0);
    let held = Link {
        hash: [7; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 1,
        quarantined: false,
    };
    a.held.insert((c_id, 1), held);
    a.processed.insert(c_id, 1);
    reset_now(&mut a, identity, &[], &world.random);
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(cutoffs[&c_id], zero);
}

/// A removes B after seeing B add C, so C's add stands; B, removed, then removes C unseen.
/// That removal is not trusted, and the reset keeps neither B nor C, so it vouches for no
/// removal of C: it names what A took in of C (6.4 steps 4 and 8, 7.8 step 3).
#[test]
fn a_reset_names_a_device_its_removed_adder_removed() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('B', 'C', 3, &add_b);
    let zero = LastBatch {
        number: 0,
        hash: None,
    };
    let a_removes_b = world.remove('A', 'B', zero, 2, 4, &add_c);
    let b_removes_c = world.remove('B', 'C', zero, 2, 4, &add_c);
    let c_id = world.id('C');
    let (mut world, mut a, _) = syncs(
        world,
        &[&create, &add_b, &add_c, &a_removes_b, &b_removes_c],
    );
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    assert_eq!(a.list.state().cutoffs()[&c_id].number, 0);
    let held = Link {
        hash: [7; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 1,
        quarantined: false,
    };
    a.held.insert((c_id, 1), held);
    a.processed.insert(c_id, 1);
    reset_now(&mut a, identity, &[], &world.random);
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(
        cutoffs[&c_id],
        LastBatch {
            number: 1,
            hash: Some([7; 32]),
        }
    );
}

/// B removes C naming batch 1. A device C added there, unseen, removes C too, naming nothing: C's
/// cut-off falls to `[0, null]`. A reset names the batch of the trusted removal again, not what A
/// holds of C (7.8 step 3).
#[test]
fn a_reset_names_the_cutoff_a_trusted_removal_named() {
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let first = LastBatch {
        number: 1,
        hash: Some([7; 32]),
    };
    let add_c = world.add('A', 'C', 3, &add_b);
    let b_removes_c = world.remove('B', 'C', first, 2, 4, &add_c);
    let add_d = world.add('C', 'D', 4, &add_c);
    let d_removes_c = world.remove('D', 'C', NOTHING_HELD, 2, 5, &add_d);
    let c_id = world.id('C');
    let (mut world, mut a, b) = syncs(
        world,
        &[&create, &add_b, &add_c, &b_removes_c, &add_d, &d_removes_c],
    );
    assert_eq!(a.list.state().cutoffs()[&c_id].number, 0);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    for number in 1..=3 {
        let held = Link {
            hash: [number; 32],
            previous: [number - 1; 32],
            first_write: u64::from(number),
            last_write: u64::from(number),
            quarantined: false,
        };
        a.held.insert((c_id, u64::from(number)), held);
    }
    a.processed.insert(c_id, 3);
    let keep = [b.fingerprint];
    reset_now(&mut a, identity, &keep, &world.random);
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(cutoffs[&c_id], first);
}

/// A removed device adds a diamond of devices 30 levels deep: each level's two devices are
/// each added by both devices of the level before. No add of them stands, so all are removed,
/// and a reset works it out at once (6.4 step 4).
/// Native only: making 63 devices' keys is slow in WebAssembly.
#[cfg(not(target_family = "wasm"))]
#[test]
fn a_reset_works_out_a_deep_diamond_of_adds_at_once() {
    const LEVELS: usize = 30;
    let world = World::with_devices(3 + 2 * LEVELS);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_x = world.add('A', 'C', 3, &add_b);
    let mut entries = vec![create.clone(), add_b.clone(), add_x.clone()];
    // The add of each device of the level before, to sign after.
    let mut before: Vec<(char, Entry)> = vec![('C', add_x.clone())];
    for level in 0..LEVELS {
        let number = 4 + u64::try_from(level).unwrap();
        let pair = [World::at(3 + 2 * level), World::at(4 + 2 * level)];
        let mut next = Vec::new();
        for &device in &pair {
            for (signer, parent) in &before {
                let add = world.add_after(*signer, device, number, &[parent]);
                if !next.iter().any(|(d, _): &(char, Entry)| *d == device) {
                    next.push((device, add.clone()));
                }
                entries.push(add);
            }
        }
        before = next;
    }
    // A removes X without seeing any of its adds.
    let zero = LastBatch {
        number: 0,
        hash: None,
    };
    entries.push(world.remove('A', 'C', zero, 2, 4, &add_x));
    let deepest = world.id(World::at(2 + 2 * LEVELS));
    let refs: Vec<&Entry> = entries.iter().collect();
    let (mut world, mut a, _) = syncs(world, &refs);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    assert!(
        !a.list
            .state()
            .is_current(&a.list.state().removed().iter().next().copied().unwrap())
    );
    let started = std::time::Instant::now();
    reset_now(&mut a, identity, &[], &world.random);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(cutoffs[&deepest], zero);
}

/// A reset `z` keeps A and B and removes W. Unseen by `z`, A adds X, X adds Y, and A removes
/// X without seeing Y's add: Y's add does not stand. X, removed, also signs a removal of Y
/// that is not trusted. `z` does not know Y, so it is no removal point of Y (6.4 step 3) and
/// does not vouch for Y: a later reset keeps Y's `[0, null]`.
#[test]
fn a_reset_is_a_removal_point_only_of_devices_it_knows() {
    let world = World::with_devices(6);
    let (dev_w, dev_x, dev_y) = ('D', 'E', 'F');
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_w = world.add('A', dev_w, 3, &add_b);
    let reset_z = world.reset_keeping(&['A', 'B'], dev_w, 2, 4, &add_w);
    let add_x = world.add('A', dev_x, 3, &add_b);
    let add_y = world.add(dev_x, dev_y, 4, &add_x);
    let zero = LastBatch {
        number: 0,
        hash: None,
    };
    let a_removes_x = world.remove('A', dev_x, zero, 2, 4, &add_x);
    let x_removes_y = world.remove(dev_x, dev_y, zero, 2, 5, &add_y);
    let y_id = world.id(dev_y);
    let (mut world, mut a, _) = syncs(
        world,
        &[
            &create,
            &add_b,
            &add_w,
            &reset_z,
            &add_x,
            &add_y,
            &a_removes_x,
            &x_removes_y,
        ],
    );
    assert_eq!(a.list.state().cutoffs()[&y_id].number, 0);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    let held = Link {
        hash: [7; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 1,
        quarantined: false,
    };
    a.held.insert((y_id, 1), held);
    a.processed.insert(y_id, 1);
    reset_now(&mut a, identity, &[], &world.random);
    let reset = Entry::decode(a.outbox_entries.back().unwrap()).unwrap();
    let Kind::Reset { cutoffs, .. } = &reset.body().kind else {
        panic!("a reset");
    };
    assert_eq!(cutoffs[&y_id], zero);
}

/// A second batch under a number already held, validly signed by the id's keys: the keys
/// signed two batches there, and the second is kept as proof (6.6).
#[test]
fn a_second_signed_batch_at_a_held_number_is_an_equivocation() {
    let (world, mut a, b) = two();
    let b_id = b.own_ids[0];
    let first = sealed(&world, &a, b_id, b.login_keys(), 1, 1);
    let second = sealed(&world, &a, b_id, b.login_keys(), 2, 1);
    a.on_batches(vec![first.clone()], false, 0, &mut Vec::new());
    assert!(a.held.contains_key(&(b_id, 1)));
    let mut out = Vec::new();
    a.on_batches(vec![first, second.clone()], false, 0, &mut out);
    assert_eq!(
        out,
        [Action::StoreProof {
            sync_id: SYNC_ID,
            device_id: b_id,
            number: 1,
            object: second,
        }]
    );
    assert_eq!(
        a.notices,
        [Notice::Equivocation {
            device_id: b_id,
            number: 1
        }]
    );
}

/// The relay's bytes after `conflict` name epoch 2, which no entry starts: the device fetches
/// entries once, then counts them as the relay's fault and keeps its keys (7.5 step 1).
#[test]
fn conflict_bytes_under_an_epoch_no_entry_starts_are_a_relay_fault() {
    let (world, _, mut b) = two();
    let b_id = b.own_ids[0];
    write(
        &mut b,
        &world,
        test_transaction(b_id, 1, 1),
        &mut Vec::new(),
    );
    let theirs = sealed(&world, &b, b_id, b.login_keys(), 2, 2);
    b.on_conflict_batches(
        b_id,
        1,
        std::slice::from_ref(&theirs),
        false,
        0,
        &mut Vec::new(),
    );
    assert_eq!(b.notices, [], "it waits for entries first");
    assert!(b.entries_due);
    b.end_conflict_waits();
    assert!(b.conflicts.contains(&(b_id, 1)), "asked again");
    b.on_conflict_batches(b_id, 1, &[theirs], false, 0, &mut Vec::new());
    assert_eq!(
        b.notices,
        [Notice::RelayFault {
            device_id: b_id,
            number: 1
        }]
    );
    assert_eq!(b.take_queued(), [], "no new keys for a relay's fault");
}

/// A relay that shows bytes that mean nothing under an own number again and again brings about new
/// keys three times a day at most (7.5). This device goes on asking for that batch, once an hour.
#[test]
fn a_relay_brings_about_new_keys_a_few_times_a_day_only() {
    let day = 24 * 60 * 60 * 1000;
    let (world, _, mut b) = two();
    let b_id = b.own_ids[0];
    let mut out = Vec::new();
    write(&mut b, &world, test_transaction(b_id, 1, 1), &mut out);
    let header = crate::batch::Header {
        suite: 1,
        sync_id: SYNC_ID,
        device_id: b_id,
        number: 1,
        epoch: 1,
    };
    let mut junk = header.to_bytes().to_vec();
    junk.extend([0x5a; 200]);
    let gives_up = |b: &mut DatabaseSync, now| {
        let mut out = Vec::new();
        b.on_conflict_batches(b_id, 1, std::slice::from_ref(&junk), false, now, &mut out);
        out.extend(b.take_queued());
        out.iter()
            .any(|a| matches!(a, Action::NewKeysNeeded { .. }))
    };
    // One of these times is ahead of the clock, which was put back: it does not count.
    b.gave_up_at = vec![10, 20, 30, 9 * day];
    for tries in 0..5 {
        assert!(!gives_up(&mut b, 1000), "{tries}");
    }
    let retry = b.error.as_ref().and_then(|error| error.retry_at);
    assert_eq!(retry, Some(1000 + 60 * 60 * 1000));
    assert!(gives_up(&mut b, day + 10), "the first is a day ago");
    assert_eq!(b.gave_up_at, [20, 30, day + 10]);
}

/// The relay's bytes after `conflict` name epoch 2, which A's removal of C starts and whose
/// grant B has not fetched: B waits for it, and once it comes, judges them (7.5 step 1).
#[test]
fn conflict_bytes_wait_for_their_epochs_grant() {
    let (world, mut a, mut b) = two();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    // B sealed its batch 1 under epoch 1, then learns of epoch 2.
    let b_id = b.own_ids[0];
    write(
        &mut b,
        &world,
        test_transaction(b_id, 1, 1),
        &mut Vec::new(),
    );
    assert_eq!(b.unacked.len(), 1);
    let removal = a.outbox_entries[0].clone();
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    // A's keys wrote batch 1 under B's id, under epoch 2's key.
    let a_key = a.keys.current(&a.list).unwrap().1.clone();
    let (batch, _) = OwnChain::new(b_id)
        .sign_next(
            SYNC_ID,
            vec![test_transaction(b_id, 1, 2)],
            SyncOptions::default().packing(),
            a.login_keys(),
            &world.random,
        )
        .unwrap();
    let theirs = batch
        .seal(2, &a.keys.batch_key(&a_key, 2), 4_096, &world.random)
        .unwrap();
    for _ in 0..2 {
        b.on_conflict_batches(
            b_id,
            1,
            std::slice::from_ref(&theirs),
            false,
            0,
            &mut Vec::new(),
        );
        assert_eq!(b.notices, []);
        b.end_conflict_waits();
    }
    let grant = a
        .outbox_grants
        .iter()
        .find(|g| cairndb_crypto::GrantHeader::read(g).unwrap().recipient == b.fingerprint)
        .unwrap()
        .clone();
    b.on_grants(&[grant], false, &mut Vec::new());
    b.on_conflict_batches(b_id, 1, &[theirs], false, 0, &mut Vec::new());
    assert!(b.notices.contains(&Notice::BatchConflict {
        device_id: b_id,
        number: 1
    }));
}

/// A batch waiting for a key longer than `waitingBatchAge` is dropped and fetched again.
#[test]
fn a_batch_waits_for_its_key_no_longer_than_the_age_limit() {
    let (world, mut a, b) = two();
    let b_id = b.own_ids[0];
    let waiting = sealed(&world, &a, b_id, b.login_keys(), 1, 2);
    a.on_batches(vec![waiting], false, 1_000, &mut Vec::new());
    assert_eq!(a.waiting.len(), 1);
    assert_eq!(a.fetched.get(&b_id), Some(&1));
    let age = a.options.waiting_batch_age;
    assert_eq!(a.wakes_at(true, true), Some(1_000 + age));
    a.drop_old_waiting(1_000 + age - 1);
    assert_eq!(a.waiting.len(), 1);
    a.drop_old_waiting(1_000 + age);
    assert_eq!(a.waiting.len(), 0);
    assert_eq!(a.fetched.get(&b_id), Some(&0), "fetched again");
}

/// The relay answers `unknownDevice`: the entries it lacks go first, and the relay's refusal
/// of another device's entry does not take it out of this device's list.
#[test]
fn entries_the_relay_lacks_are_sent_before_the_batches_again() {
    let (world, mut a, _) = two();
    let a_id = a.own_ids[0];
    write(
        &mut a,
        &world,
        test_transaction(a_id, 1, 1),
        &mut Vec::new(),
    );
    let create = a
        .list
        .entries()
        .find(|e| e.body().parents.is_empty())
        .map(Entry::hash)
        .unwrap();
    a.relay = Some(crate::protocol::message::DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: BTreeMap::new(),
        entry_heads: vec![create],
        reports: 0,
        snapshot: None,
    });
    let unknown = Outcome {
        code: ErrorCode::UnknownDevice.code(),
        value: Value::Null,
    };
    a.on_put_results(&[(a_id, 1)], &[unknown], 0, &mut Vec::new());
    assert_eq!(a.outbox_entries.len(), 2, "the two adds");
    let first = Entry::decode(&a.outbox_entries[0]).unwrap().hash();
    let held = a.list.entries().count();
    a.appended(2, 0, &[refused(), stored()], 0, &mut Vec::new());
    assert_eq!(a.list.entries().count(), held);
    assert!(a.list.entry(&first).is_some());
}

/// A report whose `held` names so many device ids that its sealed form would pass 64 KiB is
/// not made: the app is told `tooLarge`, and sync goes on (8.1).
#[test]
fn a_report_too_large_to_send_is_not_made() {
    let (world, mut a, _) = two();
    for n in 0..1_200_u16 {
        let mut id = [0x50; 16];
        id[..2].copy_from_slice(&n.to_be_bytes());
        a.processed.insert(id, 1);
        let link = Link {
            hash: [3; 32],
            previous: [0; 32],
            first_write: 1,
            last_write: 1,
            quarantined: false,
        };
        a.held.insert((id, 1), link);
    }
    a.reports.wanted = true;
    let mut out = Vec::new();
    a.make_reports_and_grants(1_000, &world.random, &mut out)
        .unwrap();
    assert_eq!(out, []);
    assert_eq!(a.take_report(), None);
    assert_eq!(
        a.status(crate::protocol::State::Syncing)
            .error
            .map(|e| e.name),
        Some("tooLarge")
    );
    assert_ne!(a.session, Session::Stopped);
}

/// The relay refuses B's reset, as A removed C meanwhile: the reset and its grants are given up,
/// and another is made from the list the relay holds, in the same session (7.8).
#[test]
fn a_refused_reset_is_made_again_on_the_newest_list() {
    let (mut world, mut a, mut b) = two();
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    reset_now(&mut b, identity, &[a.fingerprint], &world.random);
    assert!(b.status(State::Syncing).pending_entries > 0);
    let first = Entry::decode(b.outbox_entries.back().unwrap()).unwrap();
    let grants = b.outbox_grants.len();
    assert_ne!(grants, 0);
    let changed = Outcome {
        code: ErrorCode::ListChanged.code(),
        value: Value::Null,
    };
    let mut results = vec![stored(); 1 + grants];
    results[0] = changed;
    let mut out = Vec::new();
    b.appended(1, grants, &results, 0, &mut out);
    assert!(b.list.entry(&first.hash()).is_none());
    assert!(b.outbox_entries.is_empty() && b.outbox_grants.is_empty());
    assert!(b.lifecycle.is_identity_session());
    let status = b.status(State::Syncing);
    assert_eq!(status.error, None);
    assert_eq!(status.change.unwrap().kind, ChangeKind::Reset);

    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let removal = Entry::decode(&a.outbox_entries[0]).unwrap();
    let Body::FetchEntries { .. } = next(&mut b) else {
        panic!("the identity fetches first");
    };
    b.on_entries(&[removal.encode()], false, 0, &mut Vec::new());
    b.prepare(0, &world.random, &mut Vec::new()).unwrap();
    let reset = Entry::decode(&b.outbox_entries[0]).unwrap();
    assert_eq!(reset.body().parents, [removal.hash()]);
    let grants = b.outbox_grants.len();
    let mut out = Vec::new();
    b.appended(1, grants, &vec![stored(); 1 + grants], 0, &mut out);
    assert!(!b.lifecycle.is_identity_session());
    assert_eq!(b.status(State::Syncing).change, None);
}

/// Only a current device resets, and it keeps only current ones: a removed device is paired
/// again as a new one (7.8).
#[test]
fn a_reset_by_or_for_a_removed_device_is_refused() {
    let (world, mut a, mut b) = two();
    let c = world.fingerprint('C');
    let reset = |sync: &mut DatabaseSync, keep: &[_]| {
        // The world's keys are the same each time it is made.
        sync.reset(World::new().identity, keep, false, &mut Vec::new())
    };
    assert_eq!(reset(&mut a, &[[9; 32]]), Err(Error::InvalidValue));
    a.remove_now(&[c, b.fingerprint], &world.random, &mut Vec::new())
        .unwrap();
    assert_eq!(reset(&mut a, &[c]), Err(Error::DeviceRemoved));
    let removals = a.outbox_entries.make_contiguous().to_vec();
    b.on_entries(&removals, false, 0, &mut Vec::new());
    assert_eq!(reset(&mut b, &[]), Err(Error::DeviceRemoved));
    assert_eq!(b.session, Session::Stopped);
}

/// B resets keeping A and C; meanwhile A removed C. The reset is made without C: a reset keeps
/// no removed device (6.3).
#[test]
fn a_reset_leaves_out_a_chosen_device_removed_meanwhile() {
    let (mut world, mut a, mut b) = two();
    let c = world.fingerprint('C');
    a.remove_now(&[c], &world.random, &mut Vec::new()).unwrap();
    let removal = a.outbox_entries[0].clone();
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    b.log_in_to_reset(identity, &[a.fingerprint, c]);
    next(&mut b);
    b.on_entries(std::slice::from_ref(&removal), false, 0, &mut Vec::new());
    b.prepare(0, &world.random, &mut Vec::new()).unwrap();
    let reset = Entry::decode(&b.outbox_entries[0]).unwrap();
    assert!(matches!(&reset.body().kind, Kind::Reset { keep, .. } if keep.len() == 2));
    let state = b.list.state();
    assert!(state.is_current(&a.fingerprint) && !state.is_current(&c));
}

/// B's list is stale: it holds only the create and B's add. Meanwhile A added tablet C; C was
/// stolen, added the thief's D, and removed B and A. The person resets from B keeping A: the
/// fetched list shows B removed, so no reset is signed, and the thief's devices are never kept.
/// Pushes from the relay afterwards never make the identity sign anything.
#[test]
#[allow(clippy::too_many_lines)] // the thief's history is built in place
fn a_reset_never_keeps_a_thiefs_devices() {
    use crate::device_list::{Body as EntryBody, EpochStart};
    use cairndb_crypto::database_key_check;
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let add_d = world.add('C', 'D', 4, &add_c);
    let rm_b = world.remove(
        'C',
        'B',
        LastBatch {
            number: 0,
            hash: None,
        },
        2,
        5,
        &add_d,
    );
    let rm_a = {
        let kind = Kind::RemoveDevice {
            device: world.fingerprint('A'),
            cutoffs: [(
                A_ID,
                LastBatch {
                    number: 0,
                    hash: None,
                },
            )]
            .into(),
            epoch: Some(EpochStart {
                epoch: 3,
                key_check: database_key_check(&World::epoch_key(3), &SYNC_ID, 3),
                identity_grant: make_grant(
                    &SYNC_ID,
                    3,
                    &World::epoch_key(3),
                    world.identity.public_keys(),
                    world.device('C'),
                    &world.random,
                )
                .unwrap(),
            }),
        };
        let body = EntryBody {
            sync_id: SYNC_ID,
            number: 6,
            parents: vec![rm_b.hash()],
            signer: world.fingerprint('C'),
            kind,
        };
        Entry::sign(body, world.device('C'), &world.random).unwrap()
    };
    let (fa, fc, fd) = (
        world.fingerprint('A'),
        world.fingerprint('C'),
        world.fingerprint('D'),
    );
    let rm_b2 = world.remove(
        'C',
        'B',
        LastBatch {
            number: 0,
            hash: None,
        },
        2,
        4,
        &add_c,
    );
    let (mut world, a, mut b) = syncs(world, &[&create, &add_b]);
    assert_eq!(a.fingerprint, fa);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    let identity_fingerprint = identity.public_keys().fingerprint();
    b.log_in_to_reset(identity, &[fa]);
    let Body::FetchEntries { .. } = next(&mut b) else {
        panic!("fetch first");
    };
    let served: Vec<Vec<u8>> = [&add_c, &add_d, &rm_b, &rm_a]
        .iter()
        .map(|e| e.encode())
        .collect();
    b.on_entries(&served, false, 0, &mut Vec::new());
    b.prepare(0, &world.random, &mut Vec::new()).unwrap();
    let signed_by_identity = |b: &DatabaseSync| {
        b.outbox_entries
            .iter()
            .filter(|bytes| Entry::decode(bytes).unwrap().body().signer == identity_fingerprint)
            .count()
    };
    assert_eq!(
        signed_by_identity(&b),
        0,
        "B itself was removed: nothing is signed"
    );
    assert!(b.notices.contains(&Notice::ResetNotMade {
        reason: "deviceRemoved"
    }));
    assert!(
        !b.lifecycle.is_identity_session(),
        "the identity's keys are gone"
    );
    for entry in b.list.entries() {
        if let Kind::Reset { keep, .. } = &entry.body().kind {
            assert!(!keep.contains(&fc) && !keep.contains(&fd));
        }
    }

    // A pushed `heads` and a forked removal of B by the thief: still nothing signed.
    b.entries_due = true;
    if let Some((Body::FetchEntries { .. }, _)) = b.next_request(0) {
        b.reply_came();
        b.on_entries(&[rm_b2.encode()], false, 0, &mut Vec::new());
    }
    b.prepare(0, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(signed_by_identity(&b), 0);
}

/// B's list is stale: it holds only the create and B's add. Meanwhile A added C. The person resets from B keeping A, who is still current; but C is
/// current and the person was never shown it: nothing is signed, and the app is told.
#[test]
fn a_reset_does_not_cut_off_a_device_the_person_was_never_shown() {
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let (mut world, a, mut b) = syncs(world, &[&create, &add_b]);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    b.log_in_to_reset(identity, &[a.fingerprint]);
    next(&mut b);
    b.on_entries(&[add_c.encode()], false, 0, &mut Vec::new());
    assert!(b.list.state().is_current(&a.fingerprint));
    b.prepare(0, &world.random, &mut Vec::new()).unwrap();
    assert_eq!(b.outbox_entries.len(), 0, "nothing signed");
    assert!(b.notices.contains(&Notice::ResetNotMade {
        reason: "listChanged"
    }));
    assert!(!b.lifecycle.is_identity_session());
}

/// B makes its reset and restarts before it is sent. The entry is signed, so B sends it as
/// itself, without the recovery words, and goes on syncing. The relay refuses it for good, with
/// its grants: they are not sent again, and another reset needs the words.
#[test]
fn a_reset_signed_before_a_restart_is_sent_without_the_words() {
    let (mut world, a, mut b) = two();
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    reset_now(&mut b, identity, &[a.fingerprint], &world.random);
    assert_ne!(b.outbox_grants.len(), 0);
    // The restart loses the identity's keys.
    let identity = b.lifecycle.take_identity().unwrap();

    let entries: Vec<Vec<u8>> = b.list.entries().map(Entry::encode).collect();
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let device = std::mem::replace(&mut b.device, spare);
    let stored = Stored {
        sync_id: SYNC_ID,
        identity: b.list.identity(),
        device,
        device_ids: b.own_ids.clone(),
        entries,
        grants: Vec::new(),
        batches: Vec::new(),
        version_vector: BTreeMap::new(),
        chains: Vec::new(),
        unacknowledged: Vec::new(),
        state: SyncState {
            created: true,
            change: Some(AskedChange {
                keep: vec![a.fingerprint],
                known: b.list.state().known_device_ids().keys().copied().collect(),
                ..AskedChange::new(ChangeKind::Reset, false)
            }),
            outbox_entries: b.outbox_entries.iter().cloned().collect(),
            outbox_grants: b.outbox_grants.iter().cloned().collect(),
            ..SyncState::default()
        },
        report_sequence: b.reports.sequence,
        reports: Vec::new(),
        previous_device: None,
        excluded: BTreeSet::new(),
        snapshots: Vec::new(),
    };
    let mut b = DatabaseSync::resume(stored).unwrap();
    b.core_state(1, 0, Vec::new(), BTreeMap::new());
    let wait = |b: &DatabaseSync| b.status(State::Syncing).change.map(|c| c.waits_for);
    let asked = |action: &Action| matches!(action, Action::IdentityNeeded { .. });
    assert_eq!(wait(&b), Some(ChangeWait::Connection));
    assert!(!b.take_queued().iter().any(asked));
    assert!(b.wants_login(0));
    assert_eq!(b.login_keys().public_keys().fingerprint(), b.fingerprint);
    b.session = Session::Open;
    b.list_fetched = true;
    b.heads_due = false;
    assert_eq!(wait(&b), Some(ChangeWait::Relay));
    b.prepare(0, &world.random, &mut Vec::new()).unwrap();
    let Body::AppendEntries {
        entries, grants, ..
    } = next(&mut b)
    else {
        panic!("the reset goes");
    };
    let fix = Outcome {
        code: ErrorCode::UnknownEpoch.code(),
        value: Value::Null,
    };
    let mut results = vec![fix; entries.len() + grants.len()];
    results[0] = refused();
    b.appended(entries.len(), grants.len(), &results, 0, &mut Vec::new());
    assert_eq!(b.outbox_entries.len(), 0);
    assert_eq!(b.outbox_grants.len(), 0, "the reset's grants are dropped");
    assert_eq!(wait(&b), Some(ChangeWait::Words));
    assert!(b.take_queued().iter().any(asked));
    b.give_identity(identity).unwrap();
    assert_eq!(wait(&b), Some(ChangeWait::Relay), "tried again");
    b.cancel_change(&mut Vec::new()).unwrap();
    assert_eq!(wait(&b), None);
}

/// Once its one reset is made, a relay's pushes and new entries never make the identity sign a
/// second one.
#[test]
fn pushes_never_make_a_second_identity_entry() {
    let (mut world, mut a, mut b) = two();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let removal = a.outbox_entries[0].clone();
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    reset_now(&mut b, identity, &[a.fingerprint], &world.random);
    assert_eq!(b.outbox_entries.len(), 1);
    // The relay pushes heads and serves A's removal, which the reset did not see.
    for _ in 0..3 {
        b.entries_due = true;
        let Body::FetchEntries { .. } = next(&mut b) else {
            panic!("a fetch");
        };
        b.on_entries(std::slice::from_ref(&removal), false, 0, &mut Vec::new());
        b.prepare(0, &world.random, &mut Vec::new()).unwrap();
        assert_eq!(b.outbox_entries.len(), 1, "still the one reset");
    }
}

/// B adds D, and A, which has not seen that, removes B: D is removed with it. C's removal of B
/// saw D's add, so D is current after all: it goes on (6.4). Only a store that checks nothing
/// holds such a list.
#[test]
fn a_device_whose_add_stands_after_all_goes_on() {
    let world = World::new();
    let create = world.create();
    let add_c = world.add('A', 'C', 2, &create);
    let add_b = world.add('C', 'B', 3, &add_c);
    let a_removes_c = world.remove('A', 'C', NOTHING_HELD, 2, 3, &add_c);
    let b_removes_c = world.remove('A', 'C', NOTHING_HELD, 2, 4, &add_b);
    let (_, _, mut b) = syncs(world, &[&create, &add_c, &add_b]);
    b.on_entries(&[a_removes_c.encode()], false, 0, &mut Vec::new());
    assert_eq!(b.session, Session::Stopped);
    assert!(b.notices.contains(&Notice::DeviceRemoved));
    b.sync_now();
    assert_eq!(
        b.session,
        Session::Closed,
        "asked by the app, it looks again"
    );
    b.on_entries(&[b_removes_c.encode()], false, 0, &mut Vec::new());
    assert!(b.list.state().is_current(&b.fingerprint));
    assert!(b.notices.contains(&Notice::Reinstated));
}

/// B joins after pairing, and the relay serves every entry but the one adding B: B stays
/// joining, says `notDevice`, and asks again later. Once the entry the partner named comes, B
/// joins; another entry adding B's keys would not do when the partner named one (9.1 step 3).
#[test]
fn a_joining_device_waits_for_the_entry_that_adds_it() {
    let mut world = World::new();
    let create = world.create();
    let add_c = world.add('A', 'C', 2, &create);
    let add_b = world.add('A', 'B', 3, &add_c);
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let device = std::mem::replace(&mut world.devices[1], spare);
    let joining = |added_by| super::Joining {
        sync_id: SYNC_ID,
        identity: world.identity.public_keys().fingerprint(),
        device: PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap()),
        target: BTreeMap::new(),
        added_by,
        added_before: None,
    };
    let joining_state = crate::protocol::State::Joining;
    let mut b = DatabaseSync::join(super::Joining {
        device,
        ..joining(Some(add_b.hash()))
    });
    b.session = Session::Open;
    b.list_fetched = true;
    b.on_entries(
        &[create.encode(), add_c.encode()],
        false,
        1_000,
        &mut Vec::new(),
    );
    let status = b.status(crate::protocol::State::Syncing);
    assert_eq!(status.state, joining_state);
    let error = status.error.unwrap();
    assert_eq!((error.name, error.retry_at), ("notDevice", Some(6_000)));
    // Each time again: 10 s, 20 s, 40 s, then 60 s.
    let mut waits = Vec::new();
    for _ in 0..5 {
        b.not_added_yet(crate::protocol::ErrorCode::NotDevice, 0);
        waits.push(
            b.status(crate::protocol::State::Syncing)
                .error
                .unwrap()
                .retry_at,
        );
    }
    let expected = [10_000, 20_000, 40_000, 60_000, 60_000].map(Some);
    assert_eq!(waits, expected);
    b.on_entries(&[add_b.encode()], false, 61_000, &mut Vec::new());
    let status = b.status(crate::protocol::State::Syncing);
    assert_ne!(status.state, joining_state);
    assert_eq!(status.error, None);

    // The partner named an entry that is not the one the relay serves.
    let mut other = DatabaseSync::join(joining(Some([3; 32])));
    other.session = Session::Open;
    let entries = [create.encode(), add_c.encode(), add_b.encode()];
    other.on_entries(&entries, false, 1_000, &mut Vec::new());
    let status = other.status(crate::protocol::State::Syncing);
    assert_eq!(status.state, joining_state);
}

/// A joining device that is not added yet asks again after `joinRetry.first`, doubling up to
/// `joinRetry.max`, when the app sets them.
#[test]
fn a_joining_device_asks_again_by_its_options() {
    let world = World::new();
    let options = SyncOptions {
        join_retry: super::super::Backoff {
            first: 6_000,
            max: 15_000,
        },
        ..SyncOptions::default()
    };
    let joining = super::Joining {
        sync_id: SYNC_ID,
        identity: world.identity.public_keys().fingerprint(),
        device: PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap()),
        target: BTreeMap::new(),
        added_by: None,
        added_before: None,
    };
    let mut b = DatabaseSync::join(joining);
    b.use_options(options);
    let mut waits = Vec::new();
    for _ in 0..4 {
        b.not_added_yet(crate::protocol::ErrorCode::NotDevice, 0);
        let error = b.status(crate::protocol::State::Syncing).error.unwrap();
        waits.push(error.retry_at);
    }
    assert_eq!(waits, [6_000, 12_000, 15_000, 15_000].map(Some));
}

/// B stored that it was joining, but it had caught up and held the entry adding it before the
/// restart: it resumes as joined.
#[test]
fn a_joining_device_that_caught_up_before_a_restart_resumes_joined() {
    let mut world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let entries = vec![create.encode(), add_b.encode()];
    let b_id = world.id('B');
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let device = std::mem::replace(&mut world.devices[1], spare);
    let stored = {
        Stored {
            sync_id: SYNC_ID,
            identity: world.identity.public_keys().fingerprint(),
            device,
            device_ids: vec![b_id],
            entries: entries.clone(),
            grants: Vec::new(),
            batches: Vec::new(),
            version_vector: BTreeMap::new(),
            chains: Vec::new(),
            unacknowledged: Vec::new(),
            state: SyncState {
                created: true,
                target: Some(BTreeMap::new()),
                added_by: Some(add_b.hash()),
                ..SyncState::default()
            },
            report_sequence: 0,
            reports: Vec::new(),
            previous_device: None,
            excluded: BTreeSet::new(),
            snapshots: Vec::new(),
        }
    };
    let sync = DatabaseSync::resume(stored).unwrap();
    let state = sync.status(crate::protocol::State::Syncing).state;
    assert_ne!(state, crate::protocol::State::Joining);
}

/// A batch dropped from memory before the core took it in is fetched and stored again: the
/// second `StoreBatch` names the same batch with the same link, so the caller's upsert keeps one
/// row, as it was (`spec/storage.md` section 15.1).
#[test]
fn a_batch_stored_twice_after_a_memory_trim_is_the_same_row() {
    let (world, mut a, b) = two();
    let b_id = b.own_ids[0];
    let batch = sealed(&world, &a, b_id, b.login_keys(), 1, 1);
    let stores = |out: &[Action]| -> Vec<Action> {
        out.iter()
            .filter(|action| matches!(action, Action::StoreBatch { .. }))
            .cloned()
            .collect()
    };
    let mut first = Vec::new();
    a.on_batches(vec![batch.clone()], false, 0, &mut first);
    let first = stores(&first);
    assert_eq!(first.len(), 1);
    // The memory runs short before the core holds the transactions: dropped, fetched again.
    a.drop_held_back(0);
    assert!(!a.held.contains_key(&(b_id, 1)));
    let mut again = Vec::new();
    a.on_batches(vec![batch], false, 0, &mut again);
    let again = stores(&again);
    assert_eq!(again, first, "the same batch, number and link");
    // The caller's table, keyed by device id and number, written as an upsert.
    let mut table = BTreeMap::new();
    for action in first.iter().chain(&again) {
        if let Action::StoreBatch {
            device_id,
            number,
            link,
            ..
        } = action
        {
            table.insert((*device_id, *number), *link);
        }
    }
    assert_eq!(table.len(), 1);
}

/// A hold kept across a close of the connection wakes the caller only once the connection is
/// open again: while it waits or connects, a hold that has passed would wake it at once, over
/// and over, with nothing to do.
#[test]
fn a_hold_kept_across_a_close_wakes_only_an_open_connection() {
    let (_world, mut a, _b) = two();
    a.connection_closed();
    a.session = Session::Closed;
    a.hold = 5_000;
    assert_eq!(a.wakes_at(false, true), None);
    assert_eq!(a.wakes_at(true, true), Some(5_000));
}

/// A batch stored, let go of when memory ran short, and fetched again as another batch signed
/// at the same number: the second is kept as proof, shown once, and never stored over the first
/// (6.6).
#[test]
fn a_second_batch_fetched_again_after_a_memory_trim_is_an_equivocation() {
    let (world, mut a, b) = two();
    let b_id = b.own_ids[0];
    let first = sealed(&world, &a, b_id, b.login_keys(), 1, 1);
    let second = sealed(&world, &a, b_id, b.login_keys(), 2, 1);
    a.on_batches(vec![first], false, 0, &mut Vec::new());
    a.drop_held_back(0);
    for _ in 0..2 {
        let mut out = Vec::new();
        a.on_batches(vec![second.clone()], false, 0, &mut out);
        assert!(
            !out.iter()
                .any(|action| matches!(action, Action::StoreBatch { .. })),
            "{out:?}"
        );
    }
    assert_eq!(
        a.notices,
        [Notice::Equivocation {
            device_id: b_id,
            number: 1
        }]
    );
}

/// After a restart, a batch stored but not yet in the core is fetched again; another batch
/// signed at its number is a second signing, as before the restart (6.6).
#[test]
fn a_second_batch_after_a_restart_is_an_equivocation() {
    let (world, mut a, b) = two();
    let b_id = b.own_ids[0];
    let first = sealed(&world, &a, b_id, b.login_keys(), 1, 1);
    let second = sealed(&world, &a, b_id, b.login_keys(), 2, 1);
    a.on_batches(vec![first], false, 0, &mut Vec::new());
    let link = a.held[&(b_id, 1)];
    // What a resume finds: the stored row, and a core that does not hold its transactions.
    a.held.clear();
    a.pending.clear();
    a.processed.clear();
    a.fetched.clear();
    a.restore_held(vec![(b_id, 1, link)]);
    assert!(!a.held.contains_key(&(b_id, 1)), "fetched again");
    let mut out = Vec::new();
    a.on_batches(vec![second], false, 0, &mut out);
    assert!(
        !out.iter()
            .any(|action| matches!(action, Action::StoreBatch { .. })),
        "{out:?}"
    );
    assert_eq!(
        a.notices,
        [Notice::Equivocation {
            device_id: b_id,
            number: 1
        }]
    );
}

/// `a` lacks 20 void keys: two reports, a minute apart, name them all; more follow, only one
/// each report interval.
fn each_is_asked_for_in_turn(a: &mut DatabaseSync, world: &World) {
    let first = a.missing_keys();
    a.reports.core_known = true;
    let mut named = BTreeSet::new();
    let mut made = Vec::new();
    let interval = a.options.report_interval;
    for now in (0..5 * interval).step_by(1_000) {
        let before = a.reports.sequence;
        a.make_reports_and_grants(now, &world.random, &mut Vec::new())
            .unwrap();
        if a.reports.sequence != before {
            made.push(now);
            named.extend(a.reports.own.as_ref().unwrap().missing.clone());
            a.take_report();
            a.report_stored(&mut Vec::new());
            if made.len() == 1 {
                assert_eq!(named.iter().copied().collect::<Vec<_>>(), first);
            }
        }
    }
    assert_eq!(named.len(), 20, "{made:?}");
    assert!(made[1] - made[0] <= 60_000, "{made:?}");
    assert!((4..=6).contains(&made.len()), "{made:?}");
}

/// C, which A removed, signs 20 epochs on the entries from before, all void (6.5): their keys
/// are asked for, reported and kept only once a batch waits to be opened with one, at most 16 a
/// report, and never seal anything. B, which did not know of the removal, sealed under one.
#[test]
fn many_void_epochs_of_a_removed_device_cost_the_others_nothing() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let (world, mut a, mut b) = syncs(world, &[&create, &add_b, &add_c]);
    let to = [a.device.public_keys(), b.device.public_keys()];
    let void: Vec<(Entry, Vec<Vec<u8>>)> = (0..20)
        .map(|n| world.rotate('C', 2, &Key::from_bytes([100 + n; 32]), 4, &add_c, &to))
        .collect();
    let entries: Vec<Vec<u8>> = void.iter().map(|(entry, _)| entry.encode()).collect();
    let grants: Vec<Vec<u8>> = void.iter().map(|(_, grants)| grants[0].clone()).collect();

    let b_id = b.own_ids[0];
    // B takes one of them as the current epoch, and writes under it.
    b.on_entries(&entries[19..20], false, 0, &mut Vec::new());
    b.on_grants(&[void[19].1[1].clone()], false, &mut Vec::new());
    let mut out = Vec::new();
    write(&mut b, &world, test_transaction(b_id, 1, 1), &mut out);
    let batch = out
        .iter()
        .find_map(|action| match action {
            Action::RecordOwnBatch { object, .. } => Some(object.clone()),
            _ => None,
        })
        .expect("sealed under the void epoch");

    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    // The relay has them.
    let removal = std::mem::take(&mut a.outbox_entries).pop_front().unwrap();
    a.outbox_grants.clear();
    a.change = Change::default();
    a.heads_due = false;
    let key = |sync: &DatabaseSync| {
        let (epoch, key) = sync.keys.current(&sync.list).expect("a current key");
        cairndb_crypto::database_key_check(key, &SYNC_ID, epoch)
    };
    let current = key(&a);
    a.on_entries(&entries, false, 0, &mut Vec::new());
    assert_eq!(a.list.state().void().len(), 20);
    let mut out = Vec::new();
    a.on_grants(&grants, false, &mut out);
    assert_eq!(out, [], "no grant is kept");
    assert!(!a.lacks_a_key(), "none is asked for");
    assert_eq!(a.missing_keys(), []);
    assert_eq!(a.keys.of_epoch(2).count(), 1);

    // B's batch waits for one of them.
    a.on_batches(vec![batch], false, 0, &mut Vec::new());
    assert_eq!(a.status(State::Syncing).state, State::Waiting);
    assert_eq!(a.missing_keys().len(), 16);
    assert_eq!(a.all_missing_keys().len(), 20);
    each_is_asked_for_in_turn(&mut a, &world);
    let have = (0..5)
        .find_map(|_| match next(&mut a) {
            Body::FetchGrants { have, .. } => Some(have),
            _ => None,
        })
        .expect("the grants are asked for again");
    let seen: Vec<_> = grants
        .iter()
        .map(|g| Hash::from(Sha256::digest(g)))
        .collect();
    assert!(!have.iter().any(|hash| seen.contains(hash)));
    a.on_grants(&grants, false, &mut Vec::new());
    assert!(a.held.contains_key(&(b_id, 1)), "taken in");
    assert_eq!(a.missing_keys(), [], "and nothing is asked for any more");
    assert_eq!(key(&a), current, "A seals under its own epoch");
    assert_eq!(a.keys.newest(&a.list).unwrap().0, 2);

    // B learns of the removal: it seals under A's epoch, and can still give the void key.
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    assert!(
        b.keys.current(&b.list).is_none(),
        "A's grant is not here yet"
    );
    assert_eq!(
        b.keys.newest(&b.list).unwrap().0,
        1,
        "a void key seals nothing"
    );
}

/// A few kilobytes of batches can decompress to far more. A device opens no more of a reply, or
/// of the batches that waited, once what it holds passed `catchUpMemory`, and fetches the rest
/// again as the core takes in what it holds (7.6).
#[test]
fn batches_that_decompress_to_much_are_opened_a_few_at_a_time() {
    const COUNT: u64 = 12;
    const SIZE: usize = 2 << 20;
    let (world, a, mut b) = two();
    b.options.catch_up_memory = MIN_CATCH_UP_MEMORY;
    let key = a.keys.batch_key(&World::epoch_key(1), 1);
    let mut chain = OwnChain::new(A_ID);
    let batches: Vec<Vec<u8>> = (1..=COUNT)
        .map(|number| {
            let mut transaction = test_transaction(A_ID, number, 1);
            transaction.resize(SIZE, 0);
            let packing = SyncOptions::default().packing();
            let (batch, next) = chain
                .sign_next(
                    SYNC_ID,
                    vec![transaction],
                    packing,
                    &a.device,
                    &world.random,
                )
                .unwrap();
            chain = next;
            batch.seal(1, &key, 4_096, &world.random).unwrap()
        })
        .collect();
    let sealed: usize = batches.iter().map(Vec::len).sum();
    assert!(sealed < 200_000, "{sealed} bytes for {COUNT} times 2 MiB");
    let handed = |out: &[Action]| -> usize {
        out.iter()
            .filter_map(|action| match action {
                Action::Apply { transactions, .. } => {
                    Some(transactions.iter().map(Vec::len).sum::<usize>())
                }
                _ => None,
            })
            .sum()
    };

    let mut exchanges = 0;
    while b.processed.get(&A_ID) != Some(&COUNT) {
        exchanges += 1;
        assert!(exchanges < 10, "each reply gets on");
        let fetched = usize::try_from(b.fetched.get(&A_ID).copied().unwrap_or(0)).unwrap();
        let mut out = Vec::new();
        b.on_batches(batches[fetched..].to_vec(), false, 0, &mut out);
        assert!(
            handed(&out) <= MIN_CATCH_UP_MEMORY + SIZE,
            "{}",
            handed(&out)
        );
        assert!(b.memory_used() <= MIN_CATCH_UP_MEMORY);
        let fetched = b.fetched[&A_ID];
        assert!(fetched == COUNT || b.batches_due, "the rest is asked for");
        b.applied(BTreeMap::from([(A_ID, fetched)]), &[], &mut Vec::new());
    }

    // The same batches, waiting for a key that then comes.
    let (_, _, mut c) = two();
    c.options.catch_up_memory = MIN_CATCH_UP_MEMORY;
    for (object, number) in batches.iter().zip(1..) {
        c.waiting.push(WaitingBatch {
            object: object.clone(),
            device_id: A_ID,
            number,
            key_of: Some(1),
            since: 0,
        });
    }
    c.fetched.insert(A_ID, COUNT);
    let mut out = Vec::new();
    c.retry_waiting(&mut out);
    assert!(handed(&out) <= MIN_CATCH_UP_MEMORY + SIZE);
    assert!(handed(&out) >= SIZE);
    assert!(c.waiting.is_empty() && c.batches_due);
    assert!(c.fetched[&A_ID] < COUNT, "the rest is fetched again");
}

/// A device far behind, whose batches decompress to far more than `catchUpMemory`, catches up,
/// and asks for no more at once than it can take in once it saw how much they decompress to:
/// few batches come twice (7.6).
#[test]
fn a_device_far_behind_catches_up_without_fetching_much_again() {
    const COUNT: usize = 60;
    const SIZE: usize = 1 << 20;
    let (world, a, mut b) = two();
    b.options.catch_up_memory = MIN_CATCH_UP_MEMORY;
    let key = a.keys.batch_key(&World::epoch_key(1), 1);
    let mut chain = OwnChain::new(A_ID);
    let batches: Vec<Vec<u8>> = (1..=COUNT as u64)
        .map(|number| {
            let mut transaction = test_transaction(A_ID, number, 1);
            transaction.resize(SIZE, 0);
            let packing = SyncOptions::default().packing();
            let (batch, next) = chain
                .sign_next(
                    SYNC_ID,
                    vec![transaction],
                    packing,
                    &a.device,
                    &world.random,
                )
                .unwrap();
            chain = next;
            batch.seal(1, &key, 4_096, &world.random).unwrap()
        })
        .collect();

    let mut sent = [0; COUNT];
    let mut replies = 0;
    while b.processed.get(&A_ID) != Some(&(COUNT as u64)) {
        replies += 1;
        assert!(replies < COUNT, "each reply gets on");
        let Some((
            Body::FetchBatches {
                since, max_bytes, ..
            },
            _,
        )) = b.fetch_batches()
        else {
            panic!("the rest is asked for");
        };
        // As the relay answers: at least one batch, and until the next would pass `maxBytes`.
        let from = usize::try_from(since.get(&A_ID).copied().unwrap_or(0)).unwrap();
        let mut size = 0;
        let mut to = from;
        while to < COUNT && (to == from || size + batches[to].len() as u64 <= max_bytes) {
            size += batches[to].len() as u64;
            sent[to] += 1;
            to += 1;
        }
        b.on_batches(batches[from..to].to_vec(), to < COUNT, 0, &mut Vec::new());
        let fetched = b.fetched[&A_ID];
        b.applied(BTreeMap::from([(A_ID, fetched)]), &[], &mut Vec::new());
    }
    let most = sent.iter().max().unwrap();
    let all: usize = sent.iter().sum();
    println!("{all} batches sent for {COUNT}, at most {most} times each, in {replies} replies");
    // The first reply shows how much they decompress to: what it held too much comes again.
    assert!(*most <= 2, "a batch was sent {most} times");
}

/// `count` batches of the removed device C, the first of them numbered 1, each of one
/// transaction of `size` bytes that compress to little.
fn work_of_c(world: &World, a: &DatabaseSync, count: u64, size: usize) -> Vec<Vec<u8>> {
    work_of(world, a, 'C', count, size)
}

/// As [`work_of_c`], of the device `name`.
fn work_of(world: &World, a: &DatabaseSync, name: char, count: u64, size: usize) -> Vec<Vec<u8>> {
    let id = world.id(name);
    let key = a.keys.batch_key(&World::epoch_key(1), 1);
    let mut chain = OwnChain::new(id);
    (1..=count)
        .map(|number| {
            let mut transaction = test_transaction(id, number, 1);
            transaction.resize(size, 0);
            let packing = SyncOptions::default().packing();
            let device = world.device(name);
            let (batch, next) = chain
                .sign_next(SYNC_ID, vec![transaction], packing, device, &world.random)
                .unwrap();
            chain = next;
            batch.seal(1, &key, 4_096, &world.random).unwrap()
        })
        .collect()
}

/// The bytes of transactions that `out` gives to the core's quarantine.
fn quarantined(out: &[Action]) -> usize {
    out.iter()
        .filter_map(|action| match action {
            Action::Quarantine { transactions, .. } => {
                Some(transactions.iter().map(Vec::len).sum::<usize>())
            }
            _ => None,
        })
        .sum()
}

/// What a removed device sent above its cut-off, or what waits below it for the batch after,
/// goes to the core's quarantine at once: it counts for `catchUpMemory` too, in a reply and
/// among the batches that waited (7.6).
#[test]
fn quarantined_batches_are_opened_a_few_at_a_time() {
    const COUNT: u64 = 12;
    const SIZE: usize = 2 << 20;
    const MOST: usize = MIN_CATCH_UP_MEMORY + SIZE;
    let (world, mut a, _) = two();
    a.options.catch_up_memory = MIN_CATCH_UP_MEMORY;
    let c_id = world.id('C');
    let batches = work_of_c(&world, &a, COUNT, SIZE);
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    a.take_queued();

    let mut out = Vec::new();
    a.on_batches(batches.clone(), false, 0, &mut out);
    assert!((SIZE..=MOST).contains(&quarantined(&out)));
    assert!(a.batches_due, "the rest is asked for");

    // The same batches, waiting for a key that then comes.
    a.held.clear();
    a.removed_work.clear();
    a.batches_due = false;
    for (object, number) in batches.iter().zip(1..) {
        a.waiting.push(WaitingBatch {
            object: object.clone(),
            device_id: c_id,
            number,
            key_of: Some(1),
            since: 0,
        });
    }
    a.fetched.insert(c_id, COUNT);
    let mut out = Vec::new();
    a.retry_waiting(&mut out);
    assert!((SIZE..=MOST).contains(&quarantined(&out)));
    assert!(a.waiting.is_empty() && a.batches_due);
}

/// Of what a removed device sent above its cut-off, a device sets aside a fixed amount, also
/// over restarts; the batches beyond are not asked for. Here a device that C added unseen removed
/// C too, naming nothing. Once a reset names the batch that B's removal of C named, all are asked
/// for, and the app does not read `upToDate` before they came (6.6).
#[test]
fn work_of_a_removed_device_beyond_the_amount_is_left_out_until_it_counts() {
    const COUNT: u64 = 12;
    const SIZE: usize = 2 << 20;
    let world = World::with_devices(4);
    let c_id = world.id('C');
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let (mut world, mut a, mut b) = syncs(world, &[&create, &add_b, &add_c]);
    let batches = work_of_c(&world, &a, COUNT, SIZE);
    b.on_batches(batches.clone(), false, 0, &mut Vec::new());
    let last = LastBatch {
        number: COUNT,
        hash: Some(b.held[&(c_id, COUNT)].hash),
    };
    b.held
        .retain(|&(id, number), _| id != c_id || number <= COUNT);
    b.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let removal = Entry::decode(&b.outbox_entries[0]).unwrap();
    assert!(
        matches!(&removal.body().kind, Kind::RemoveDevice { cutoffs, .. }
        if cutoffs[&c_id] == last)
    );
    let add_d = world.add('C', 'D', 4, &add_c);
    let d_removes_c = world.remove('D', 'C', NOTHING_HELD, 2, 5, &add_d);
    a.session = Session::Open;
    a.list_fetched = true;
    let entries = [removal.encode(), add_d.encode(), d_removes_c.encode()];
    a.on_entries(&entries, false, 0, &mut Vec::new());
    assert_eq!(a.list.state().cutoffs()[&c_id].number, 0);
    a.take_queued();
    let heads = |a: &DatabaseSync| DatabaseHeads {
        sync_id: SYNC_ID,
        entry_heads: a.list.state().heads().iter().copied().collect(),
        batch_heads: BTreeMap::from([(c_id, COUNT)]),
        reports: 0,
        snapshot: None,
    };
    let mut out = Vec::new();
    a.on_heads(heads(&a), true);
    a.on_batches(batches.clone(), false, 0, &mut out);
    let kept = quarantined(&out);
    let most = usize::try_from(crate::protocol::options::MAX_REMOVED_WORK).unwrap();
    assert!((most..most + SIZE).contains(&kept), "{kept}");
    let held = u64::try_from(kept / SIZE).unwrap();
    assert_eq!(a.fetched[&c_id], held);
    assert_eq!(a.status(State::UpToDate).pending_down, 0);

    // The rest is not asked for again, nor taken when the relay sends it unasked.
    a.batches_due = false;
    a.on_heads(heads(&a), true);
    assert!(!a.batches_due);
    let Some((Body::FetchBatches { since, .. }, _)) = a.fetch_batches() else {
        panic!("a request");
    };
    assert_eq!(since[&c_id], COUNT);
    let rest = &batches[usize::try_from(held).unwrap()..];
    let mut out = Vec::new();
    a.on_batches(rest.to_vec(), false, 0, &mut out);
    assert_eq!(quarantined(&out), 0);
    assert_eq!(a.fetched[&c_id], held);

    // The reset names B's cut-off: the rest is asked for, and taken in with what was set aside.
    let spare = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let identity = std::mem::replace(&mut world.identity, spare);
    let keep = [a.fingerprint, b.fingerprint];
    reset_now(&mut a, identity, &keep, &world.random);
    assert!(!a.is_above_cutoff(c_id, COUNT));
    assert!(a.batches_due);
    assert_eq!(a.status(State::UpToDate).pending_down, COUNT - held);
    let Some((Body::FetchBatches { since, .. }, _)) = a.fetch_batches() else {
        panic!("a request");
    };
    assert_eq!(since[&c_id], held);
    a.on_batches(rest.to_vec(), false, 0, &mut Vec::new());
    assert_eq!(a.fetched[&c_id], COUNT);
}

/// The heads of a relay that holds A's list and `count` batches of each of `ids`.
pub(super) fn heads_of(a: &DatabaseSync, ids: &[DeviceId], count: u64) -> DatabaseHeads {
    DatabaseHeads {
        sync_id: SYNC_ID,
        entry_heads: a.list.state().heads().iter().copied().collect(),
        batch_heads: ids.iter().map(|&id| (id, count)).collect(),
        reports: 0,
        snapshot: None,
    }
}

/// The batch number after which `a` asks for the batches of `id`.
fn asked_after(a: &mut DatabaseSync, id: DeviceId) -> u64 {
    let Some((Body::FetchBatches { since, .. }, _)) = a.fetch_batches() else {
        panic!("a request");
    };
    since.get(&id).copied().unwrap_or(0)
}

const NOTHING_HELD: LastBatch = LastBatch {
    number: 0,
    hash: None,
};

/// A removed device can add any number of devices on old parents, and remove them again.
/// Nothing is set aside of a device that no add that stands adds; its batches are fetched once
/// an entry makes the add stand (6.6).
#[test]
fn work_of_a_device_that_a_removed_device_adds_is_left_out_until_the_add_stands() {
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let remove_c = world.remove('A', 'C', NOTHING_HELD, 2, 4, &add_c);
    let add_d = world.add('C', 'D', 4, &add_c);
    let remove_d = world.remove('C', 'D', NOTHING_HELD, 2, 5, &add_d);
    let vouch = world.remove('B', 'C', NOTHING_HELD, 2, 5, &add_d);
    let (world, mut a, _) = syncs(world, &[&create, &add_b, &add_c, &remove_c]);
    a.session = Session::Open;
    a.list_fetched = true;
    let d_id = world.id('D');
    let batches = work_of(&world, &a, 'D', 2, 1_000);

    for entry in [&add_d, &remove_d] {
        a.on_entries(&[entry.encode()], false, 0, &mut Vec::new());
        assert!(a.list.state().removed().contains(&world.fingerprint('D')));
        a.batches_due = false;
        a.on_heads(heads_of(&a, &[d_id], 2), true);
        assert!(!a.batches_due);
        assert_eq!(asked_after(&mut a, d_id), 2);
        let mut out = Vec::new();
        a.on_batches(batches.clone(), false, 0, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(a.status(State::UpToDate).pending_down, 0);
    }

    // B saw C add D when it removed C: D's add stands, and only C's removal of D sets D's work
    // aside.
    a.on_entries(&[vouch.encode()], false, 0, &mut Vec::new());
    assert!(a.batches_due);
    assert_eq!(asked_after(&mut a, d_id), 0);
    let mut out = Vec::new();
    a.on_batches(batches, false, 0, &mut out);
    assert_eq!(quarantined(&out), 2_000);
}

/// Two devices that removed each other have a cut-off at no batch, as one that a removed device
/// adds has: but their adds stand, and their work is set aside, for a reset to bring back.
#[test]
fn work_of_devices_that_removed_each_other_is_set_aside() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let last = LastBatch {
        number: 1,
        hash: Some([7; 32]),
    };
    let remove_b = world.remove('C', 'B', last, 2, 4, &add_c);
    let remove_c = world.remove('B', 'C', last, 2, 4, &add_c);
    let (world, mut a, _) = syncs(world, &[&create, &add_b, &add_c, &remove_b, &remove_c]);
    assert_eq!(a.list.state().cutoffs()[&world.id('C')].number, 0);
    let batches = work_of_c(&world, &a, 2, 1_000);
    let mut out = Vec::new();
    a.on_batches(batches, false, 0, &mut out);
    assert_eq!(quarantined(&out), 2_000);
}

/// Beside the amount for each device id there is one for all: once it is reached, the batches
/// of every removed device are left out (6.6).
#[test]
fn work_of_all_removed_devices_together_has_a_limit() {
    const NAMES: [char; 5] = ['C', 'D', 'E', 'F', 'G'];
    let world = World::with_devices(7);
    let mut entries = vec![world.create()];
    for (name, number) in ('B'..='G').zip(2..) {
        entries.push(world.add('A', name, number, entries.last().unwrap()));
    }
    let (world, mut a, _) = syncs(world, &entries.iter().collect::<Vec<_>>());
    a.session = Session::Open;
    a.list_fetched = true;
    let removed = NAMES.map(|name| world.fingerprint(name));
    a.remove_now(&removed, &world.random, &mut Vec::new())
        .unwrap();
    a.take_queued();
    let ids = NAMES.map(|name| world.id(name));
    let g_id = ids[4];
    let batches = work_of(&world, &a, 'G', 2, 1_000);
    let each = crate::protocol::options::MAX_REMOVED_WORK;
    assert_eq!(crate::protocol::options::MAX_REMOVED_WORK_OF_ALL, 4 * each);
    let full = |cutoff| RemovedWork {
        cutoff,
        bytes: each,
    };

    // Work above a cut-off that is no more does not count.
    a.removed_work = ids[1..4].iter().map(|&id| (id, full(0))).collect();
    a.removed_work.insert(world.id('B'), full(0));
    let mut out = Vec::new();
    a.on_batches(batches[..1].to_vec(), false, 0, &mut out);
    assert_eq!(quarantined(&out), 1_000);

    // Work above a cut-off that fell since does.
    a.removed_work.insert(ids[0], full(1));
    let mut out = Vec::new();
    a.on_batches(batches[1..].to_vec(), false, 0, &mut out);
    assert!(out.is_empty(), "{out:?}");
    a.batches_due = false;
    a.on_heads(heads_of(&a, &[g_id], 2), true);
    assert!(!a.batches_due);
    assert_eq!(asked_after(&mut a, g_id), 2);
}

/// A removed device's batch above its cut-off in a compression this version does not know is
/// no fault to tell the app of, as one that does not open is not (6.6).
#[test]
fn a_removed_devices_batch_in_an_unknown_compression_is_refused_in_silence() {
    let (world, mut a, mut b) = two();
    let batch = work_of_c(&world, &a, 1, 100).remove(0);
    let key = a.keys.batch_key(&World::epoch_key(1), 1);
    let (header, sealed) = batch.split_at(crate::batch::HEADER_LENGTH);
    let mut plaintext = cairndb_crypto::open(&key, header, sealed).unwrap();
    // Length, suite, previous, signature; then the compression, content length and payload.
    let at = 4 + 2 + 32 + cairndb_crypto::SIGNATURE_LENGTH;
    let length = u32::from_be_bytes(plaintext[..4].try_into().unwrap());
    let end = 4 + usize::try_from(length).unwrap();
    plaintext[at] = 9;
    let payload: [u8; 32] = Sha256::digest(&plaintext[at + 5..end]).into();
    let fields = [
        &plaintext[4..6],
        &SYNC_ID,
        &world.id('C'),
        &1_u64.to_be_bytes(),
        &plaintext[6..38],
        &plaintext[at..at + 5],
        &payload,
    ]
    .concat();
    let label = cairndb_crypto::SignatureLabel::Batch;
    let signature = world.device('C').sign(label, &fields, &world.random);
    plaintext[38..at].copy_from_slice(&signature.unwrap());
    let sealed = cairndb_crypto::seal(&key, header, &plaintext, &world.random).unwrap();
    let batch = [header, &sealed].concat();
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let told = |sync: &mut DatabaseSync| {
        sync.on_batches(vec![batch.clone()], false, 0, &mut Vec::new());
        assert!(sync.held.is_empty());
        let refused = |n: &&Notice| matches!(n, Notice::BatchRefused { error, .. } if *error == "unsupportedSuite");
        sync.notices.iter().filter(refused).count()
    };
    assert_eq!(told(&mut b), 1, "of a current device, the app is told");
    assert_eq!(told(&mut a), 0);
}

/// A pairs a device while the relay takes no entry but a removal: it refuses the `addDevice` for
/// now, and so the grants to a device it does not know. What A keeps for its next start, and
/// the entry and the grants.
fn paired_but_refused_for_now() -> (World, DatabaseSync, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let (world, mut a, _) = two();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let keys = KeyBytes::of(new.public_keys());
    let mut out = Vec::new();
    a.add_paired_device(&keys, &world.random, &mut out).unwrap();
    let grants: Vec<Vec<u8>> = a.outbox_grants.iter().cloned().collect();
    assert_ne!(grants.len(), 0);
    let mut results = vec![Outcome {
        code: ErrorCode::RateLimited.code(),
        value: Value::Uint(30_000),
    }];
    results.extend(grants.iter().map(|_| Outcome {
        code: ErrorCode::InvalidEntry.code(),
        value: Value::Null,
    }));
    a.appended(1, grants.len(), &results, 1_000, &mut out);
    let kept = out.into_iter().rev().find_map(|action| match action {
        Action::Outbox {
            entries, grants, ..
        } => Some((entries, grants)),
        _ => None,
    });
    let (entries, kept) = kept.expect("the outbox kept");
    assert_eq!(kept, grants, "a restart does not lose them");
    (world, a, entries, grants)
}

#[test]
fn grants_to_a_new_device_wait_with_the_entry_that_adds_it() {
    let (_, mut a, entry, sent) = paired_but_refused_for_now();
    let error = a.error.expect("the app is told");
    assert_eq!(error.code, Some(ErrorCode::RateLimited));
    assert_eq!(error.retry_at, Some(31_000));
    let mut appends = |now: u64| {
        a.waits_tick(now);
        while let Some((body, _)) = a.next_request(now) {
            a.reply_came();
            if let Body::AppendEntries {
                entries, grants, ..
            } = body
            {
                return Some((entries, grants));
            }
        }
        None
    };
    assert_eq!(appends(30_999), None);
    assert_eq!(appends(31_000), Some((entry, sent)));
}

#[test]
fn grants_to_a_new_device_go_with_the_entry_that_adds_it() {
    let (_, mut a, entry, _) = paired_but_refused_for_now();
    let hash = Entry::decode(&entry[0]).unwrap().hash();
    a.forget_own_entry(&hash, &mut Vec::new());
    a.drop_grants_without_entry();
    assert!(a.outbox_grants.is_empty());
}

fn outcome(code: u64) -> Outcome {
    Outcome {
        code,
        value: Value::Null,
    }
}

/// A, whose `addDevice` of a new device, with its grants, is the next thing to send.
fn pairing_a_new_device() -> (World, DatabaseSync, Hash, usize) {
    let (world, mut a, _) = two();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let keys = KeyBytes::of(new.public_keys());
    let hash = a.add_paired_device(&keys, &world.random, &mut Vec::new());
    let grants = a.outbox_grants.len();
    assert_ne!(grants, 0);
    (world, a, hash.unwrap(), grants)
}

#[test]
fn grants_go_with_an_entry_that_is_made_again() {
    let (_, mut a, _, grants) = pairing_a_new_device();
    let results = vec![outcome(ErrorCode::ListChanged.code()); 1 + grants];
    a.appended(1, grants, &results, 0, &mut Vec::new());
    assert!(a.outbox_entries.is_empty());
    assert!(a.outbox_grants.is_empty());
}

/// More entries wait than one request takes, so the grants go before theirs.
#[test]
fn grants_that_go_before_their_entry_are_kept() {
    let (_, mut a, _, grants) = pairing_a_new_device();
    let other = a.list.entries().next().unwrap().encode();
    let others = 64;
    for _ in 0..others {
        a.outbox_entries.push_front(other.clone());
    }
    let mut results = vec![outcome(0); others];
    results.extend(vec![outcome(ErrorCode::InvalidEntry.code()); grants]);
    a.appended(others, grants, &results, 0, &mut Vec::new());
    assert_eq!((a.outbox_entries.len(), a.outbox_grants.len()), (1, grants));
}

/// The relay lacks the entry of C, on which the new one is built. A relay that says so again
/// and again gets the entries after ever longer waits, an hour at most.
#[test]
fn the_parents_a_relay_lacks_go_first_and_not_without_pause() {
    let (_, mut a, new, grants) = pairing_a_new_device();
    let added = a.list.entry(&new).unwrap().clone();
    let parent = added.body().parents[0];
    let before = a.list.entry(&parent).unwrap().body().parents.clone();
    a.relay = Some(DatabaseHeads {
        entry_heads: before,
        ..heads_of(&a, &[], 0)
    });
    let retry_later = a.options.retry_later;
    let mut now = 1_000;
    let mut wait = 0;
    for times in 0..12 {
        let sent = a.outbox_entries.len();
        let results: Vec<Outcome> = (0..sent)
            .map(|_| outcome(ErrorCode::UnknownParent.code()))
            .chain((0..grants).map(|_| outcome(ErrorCode::InvalidEntry.code())))
            .collect();
        a.appended(sent, grants, &results, now, &mut Vec::new());
        let queued = a.outbox_entries.iter();
        let queued: Vec<Hash> = queued.map(|e| Entry::decode(e).unwrap().hash()).collect();
        assert_eq!(queued, [parent, new]);
        assert_eq!(a.outbox_grants.len(), grants);
        let next = a.append_after.saturating_sub(now);
        assert_eq!(next == 0, times == 0);
        assert!(next >= wait && next <= retry_later.max(60 * 60 * 1_000));
        (now, wait) = (now + next, next);
    }
    assert_eq!(wait, 60 * 60 * 1_000);
    a.appended(
        2,
        grants,
        &vec![outcome(0); 2 + grants],
        now,
        &mut Vec::new(),
    );
    assert!(a.outbox_entries.is_empty());
    assert_eq!(a.parents_asked, 0);
}

/// B removed the new device before A's grants to it went.
#[test]
fn grants_to_a_device_that_another_removed_are_let_go() {
    let (world, mut a, mut b) = two();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let keys = KeyBytes::of(new.public_keys());
    let device = keys.fingerprint();
    let mut out = Vec::new();
    a.add_paired_device(&keys, &world.random, &mut out).unwrap();
    let grants = a.outbox_grants.len();
    let added = a.outbox_entries[0].clone();
    let mut results = vec![outcome(0)];
    results.extend(vec![outcome(ErrorCode::RateLimited.code()); grants]);
    a.appended(1, grants, &results, 0, &mut out);
    assert_eq!(a.outbox_grants.len(), grants);
    b.on_entries(&[added], false, 0, &mut Vec::new());
    b.remove_now(&[device], &world.random, &mut Vec::new())
        .unwrap();
    out.clear();
    a.on_entries(&[b.outbox_entries[0].clone()], false, 0, &mut out);
    assert!(!a.list.state().is_current(&device));
    assert!(a.outbox_grants.is_empty());
    assert!(keeps_no_grants(&out), "nor does a restart bring them back");
}

/// C added a device, and B removed C without having seen that. The new device is removed with C,
/// but it is current again if a removal that saw its entry comes (6.4, "Removed devices do not
/// come back"), and nothing would give it these grants once more.
#[test]
fn grants_to_a_device_that_may_become_current_again_are_kept() {
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let add_d = world.add('C', 'D', 4, &add_c);
    let none = LastBatch {
        number: 0,
        hash: None,
    };
    let removal = world.remove('B', 'C', none, 2, 4, &add_c);
    let device = world.fingerprint('D');
    let (world, mut a, _) = syncs(world, &[&create, &add_b, &add_c, &add_d]);
    let key = World::epoch_key(1);
    let grant = make_grant(
        &SYNC_ID,
        1,
        &key,
        world.device('D').public_keys(),
        &a.device,
        &world.random,
    )
    .unwrap();
    a.outbox_grants.push_back(grant);
    a.on_entries(&[removal.encode()], false, 0, &mut Vec::new());
    assert!(a.list.state().removed().contains(&device));
    assert_eq!(a.outbox_grants.len(), 1);
}

fn keeps_no_grants(out: &[Action]) -> bool {
    let kept = out.iter().rev().find_map(|action| match action {
        Action::Outbox { grants, .. } => Some(grants.is_empty()),
        _ => None,
    });
    kept == Some(true)
}

/// The relay can refuse this device's own removal, and the person can give it up then: the new
/// device would stay, with no key.
#[test]
fn grants_to_a_device_stay_until_its_removal_is_answered() {
    let (world, mut a, new, grants) = pairing_a_new_device();
    let device = match &a.list.entry(&new).unwrap().body().kind {
        Kind::AddDevice { device_keys } => device_keys.fingerprint(),
        kind => panic!("{kind:?}"),
    };
    for code in [ErrorCode::ListChanged.code(), 0] {
        a.outbox_entries.clear();
        let mut out = Vec::new();
        a.remove_devices(&[device], false, &mut out).unwrap();
        a.sign_removals(&[device], &world.random, &mut out).unwrap();
        a.drop_grants_without_entry();
        assert!(a.outbox_grants.len() > grants);
        a.appended(1, 0, &[outcome(code)], 0, &mut out);
        let to_new = a
            .outbox_grants
            .iter()
            .filter(|grant| GrantHeader::read(grant).unwrap().recipient == device);
        assert_eq!(to_new.count(), if code == 0 { 0 } else { grants });
    }
}

#[test]
fn grants_under_refused_new_keys_go_with_their_entry() {
    let (world, mut a, _) = two();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    a.replace_keys(new, &world.random, &mut Vec::new()).unwrap();
    assert!(!a.outbox_grants.is_empty());
    let mut out = Vec::new();
    a.new_keys_refused(&mut out);
    assert!(a.outbox_grants.is_empty());
    assert!(keeps_no_grants(&out), "nor does a restart bring them back");
}
