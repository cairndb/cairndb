//! Tests of snapshots in one database's sync (`spec/sync.md` sections 8.2 to 8.4), with
//! devices A, B and C of the shared test world: the late rule as snapshots start and stop
//! counting, joining from a snapshot after `snapshotRequired`, making and putting one, the
//! relay's refusals, the compaction gate, and the status.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::super::receive::{Pending, WaitingBatch};
use super::super::tests::{next, syncs, two};
use super::super::{DatabaseSync, Requested, Session};
use crate::batch::{Header, Link, OwnChain, test_transaction};
use crate::compression::Compression;
use crate::device_list::{DeviceId, Fingerprint, Hash, LastBatch};
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, FrontierBatch, NewKeysReason, NotLoaded, QuarantineReason};
use crate::protocol::message::{Body, DatabaseHeads, Value};
use crate::protocol::status::{Notice, State};
use crate::report::Content;
use crate::snapshot::{ContentForm, HeaderBody, SnapshotHeader, SnapshotId, snapshot_key};
use crate::testing::{A_ID, SYNC_ID, World};

const SNAPSHOT: SnapshotId = [5; 16];
const HASH: Hash = [7; 32];

/// A's batch 1, of writes 1 to 4, as `sync` holds it.
fn hold_a_batch(sync: &mut DatabaseSync) {
    let link = Link {
        hash: HASH,
        previous: [0; 32],
        first_write: 1,
        last_write: 4,
        quarantined: false,
    };
    sync.held.insert((A_ID, 1), link);
    sync.processed.insert(A_ID, 1);
    sync.fetched.insert(A_ID, 1);
    sync.core_vector.insert(A_ID, 4);
}

/// The form of every content here.
const FORM: ContentForm = ContentForm {
    compression: Compression::LZ4,
    size: 30,
};

/// A header of `id`, signed by `signer`, whose frontier is A's batch 1.
fn header(world: &World, sync: &DatabaseSync, signer: char, id: SnapshotId) -> SnapshotHeader {
    let body = HeaderBody {
        sync_id: SYNC_ID,
        snapshot_id: id,
        previous: None,
        heads: sync.list.state().heads().iter().copied().collect(),
        frontier: BTreeMap::from([(A_ID, (1, HASH))]),
        epoch: 1,
        address: [3; 32],
        size: 10,
        content: FORM,
        signer: world.fingerprint(signer),
    };
    SnapshotHeader::sign(body, world.device(signer), &world.random).unwrap()
}

/// A report of `device` holding A's batch 1, with `sync`'s heads.
fn content(sync: &DatabaseSync, device: Fingerprint, sequence: u64) -> Content {
    Content {
        fingerprint: device,
        sequence,
        time: sequence,
        held: BTreeMap::from([(A_ID, (1, HASH))]),
        heads: sync.list.state().heads().iter().copied().collect(),
        schema: 1,
        quarantined: 0,
        refused: Vec::new(),
        missing: Vec::new(),
        leaving: false,
    }
}

/// B (`sync`) has read reports of A and C, and made one, that all hold A's batch 1, and the
/// relay holds up to it: it is stable, and every report settled.
fn stable_a_batch(world: &World, a: &DatabaseSync, sync: &mut DatabaseSync) {
    hold_a_batch(sync);
    for device in [a.fingerprint, world.fingerprint('C')] {
        let report = content(sync, device, 10);
        sync.reports.latest.insert(device, report);
    }
    sync.reports.own = Some(content(sync, sync.fingerprint, 10));
    sync.relay = Some(DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: BTreeMap::from([(A_ID, 1)]),
        entry_heads: Vec::new(),
        reports: 0,
        snapshot: None,
    });
}

fn late(frontiers: Vec<BTreeMap<DeviceId, u64>>) -> Action {
    Action::Late {
        sync_id: SYNC_ID,
        frontiers,
    }
}

/// The snapshot actions of an exchange's end, once this device's turn to make one has come: what
/// it says is stable is left out.
fn prepare(world: &World, sync: &mut DatabaseSync) -> Vec<Action> {
    let mut out = Vec::new();
    sync.snapshot_exchange_ended();
    sync.snapshot_prepare(0, &world.random, &mut out).unwrap();
    let turn_at = sync.snapshots.turn_at;
    sync.snapshot_prepare(turn_at, &world.random, &mut out)
        .unwrap();
    out.retain(|action| !matches!(action, Action::Stable { .. }));
    out
}

fn blocking(sync: &DatabaseSync, device: Fingerprint) -> bool {
    sync.status(crate::protocol::State::Syncing)
        .devices
        .iter()
        .find(|d| d.fingerprint == device)
        .expect("listed")
        .blocks_compaction
}

/// A snapshot that counts makes a transaction late, and the core is told; it stops counting
/// when its signer is removed, and the late transactions go back in (8.4, 6.6).
#[test]
fn a_snapshot_counts_until_its_signer_is_removed() {
    let (world, mut a, mut b) = two();
    hold_a_batch(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert!(matches!(&out[0], Action::Snapshots { headers, .. } if headers.len() == 1));
    assert!(out.contains(&late(vec![BTreeMap::from([(A_ID, 4)])])));
    assert!(
        out.iter().any(
            |action| matches!(action, Action::Snapshots { headers, .. } if headers[0].counted)
        ),
        "kept again as counted"
    );
    assert_eq!(
        b.status(crate::protocol::State::Syncing).snapshot,
        Some(SNAPSHOT)
    );
    // C's transaction saw none of A's writes, and came after the frontier's (none of C's).
    let c_id = world.id('C');
    assert!(b.is_late_now(&test_transaction(c_id, 1, 2)));
    assert!(
        !b.is_late_now(&test_transaction(A_ID, 5, 2)),
        "A's own after its frontier"
    );
    // A removes C, the signer: the snapshot counts no more.
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let removal = a.outbox_entries[0].clone();
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    assert!(b.take_queued().contains(&late(Vec::new())));
    assert!(!b.is_late_now(&test_transaction(c_id, 1, 2)));
}

/// A snapshot whose frontier batch is held under another hash is a fork: reported once, and a
/// current device must make one above it (8.4, "Counts").
#[test]
fn a_current_snapshot_naming_another_hash_is_a_fork() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    b.held.get_mut(&(A_ID, 1)).unwrap().hash = [8; 32];
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert!(b.notices.contains(&Notice::ForkSuspected {
        device: world.fingerprint('C')
    }));
    assert!(b.snapshots.fork_floor.is_some());
    assert!(
        !out.iter().any(
            |action| matches!(action, Action::Late { frontiers, .. } if !frontiers.is_empty())
        )
    );
}

/// A header signed by keys other than its signer's is refused.
#[test]
fn a_header_with_a_bad_signature_is_refused() {
    let (world, _a, mut b) = two();
    let good = header(&world, &b, 'C', SNAPSHOT);
    let forged =
        SnapshotHeader::sign(good.body().clone(), world.device('A'), &world.random).unwrap();
    let mut out = Vec::new();
    b.on_snapshot(Some(forged.encode()), 0, &mut out);
    assert_eq!(out, []);
    assert_eq!(b.status(crate::protocol::State::Syncing).snapshot, None);
}

/// On a forked list that started the header's epoch twice, the content may be under either
/// key: the caller is given both (6.5).
#[test]
fn a_forked_epoch_gives_both_keys() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    let other = cairndb_crypto::Key::from_bytes([9; 32]);
    b.keys.insert(1, other.clone());
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    let keys = out
        .iter()
        .find_map(|action| match action {
            Action::LoadSnapshot { keys, .. } => Some(keys.clone()),
            _ => None,
        })
        .expect("a LoadSnapshot");
    let want = [
        snapshot_key(&World::epoch_key(1), &SYNC_ID, 1, &SNAPSHOT),
        snapshot_key(&other, &SYNC_ID, 1, &SNAPSHOT),
    ];
    assert_eq!(keys.len(), 2);
    for key in &want {
        assert!(keys.iter().any(|k| k.0.as_bytes() == key.as_bytes()));
    }
}

/// After `snapshotRequired` with an id, the snapshot is fetched, judged and loaded; the batch
/// vector starts at its frontier, and a batch after it must chain to it (8.4, "Using one").
#[test]
fn snapshot_required_loads_the_snapshot_and_checks_what_follows() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
    assert!(!b.batches_allowed(0), "no batches while it is judged");
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    let key = snapshot_key(&World::epoch_key(1), &SYNC_ID, 1, &SNAPSHOT);
    let load = out
        .iter()
        .find_map(|action| match action {
            Action::LoadSnapshot {
                snapshot_id,
                address,
                size,
                keys,
                ..
            } => Some((
                *snapshot_id,
                *address,
                *size,
                keys.len() == 1 && keys[0].0.as_bytes() == key.as_bytes(),
            )),
            _ => None,
        })
        .expect("a LoadSnapshot");
    assert_eq!(load, (SNAPSHOT, [3; 32], 10, true));
    let mut out = Vec::new();
    b.snapshot_loaded(
        SNAPSHOT,
        &[(A_ID, 4)].into(),
        // B holds A's batch 2 already: what follows the frontier is still judged by it.
        &[(A_ID, 6)].into(),
        false,
        &mut out,
    );
    assert_eq!(b.processed.get(&A_ID), Some(&1));
    assert!(b.batches_allowed(0));
    out.retain(|action| !matches!(action, Action::Snapshots { .. }));
    assert_eq!(
        out,
        [late(vec![BTreeMap::from([(A_ID, 4)])])],
        "it counts: held as content"
    );
    let follows = Link {
        hash: [9; 32],
        previous: HASH,
        first_write: 5,
        last_write: 6,
        quarantined: false,
    };
    assert!(b.follows_start(A_ID, 2, &follows));
    let other = Link {
        previous: [1; 32],
        ..follows
    };
    assert!(!b.follows_start(A_ID, 2, &other));
    assert!(b.notices.contains(&Notice::ForkSuspected {
        device: world.fingerprint('C')
    }));
    assert_eq!(b.session, super::super::Session::Stopped);
}

/// `b` as a device that joins and learns that the relay has batches of A and a snapshot.
fn joins_with_a_snapshot(b: &mut DatabaseSync) {
    b.target = Some(BTreeMap::new());
    b.processed.clear();
    b.fetched.clear();
    named(b);
}

/// The relay's heads: ten batches of A, and the snapshot.
fn named(b: &mut DatabaseSync) {
    let heads = crate::protocol::message::DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: BTreeMap::from([(A_ID, 10)]),
        entry_heads: b.list.state().heads().iter().copied().collect(),
        reports: 0,
        snapshot: Some(SNAPSHOT),
    };
    b.on_heads(heads, true);
}

/// A joining device takes the current snapshot, then the batches after it (7.3).
#[test]
fn a_joining_device_takes_the_current_snapshot_first() {
    let (world, _a, mut b) = two();
    joins_with_a_snapshot(&mut b);
    assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
    assert!(!b.batches_allowed(0));
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::LoadSnapshot { restart: false, .. }))
    );
    named(&mut b);
    b.snapshot_loaded(
        SNAPSHOT,
        &BTreeMap::from([(A_ID, 4)]),
        &BTreeMap::from([(A_ID, 4)]),
        false,
        &mut Vec::new(),
    );
    let Body::FetchBatches { since, .. } = next(&mut b) else {
        panic!("the batches after it");
    };
    assert_eq!(since.get(&A_ID), Some(&1));
}

/// A snapshot the relay requires is asked for again after a refusal.
#[test]
fn a_required_snapshot_is_asked_for_again_after_a_refusal() {
    let (_world, _a, mut b) = two();
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    b.refused(&Requested::Snapshot, ErrorCode::Internal, 1_000);
    b.hold = 0;
    assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
}

/// Once a joining device asked for batches, or its core holds a write, it chooses no snapshot:
/// the core takes one only while it is empty.
#[test]
fn a_joining_device_that_asked_for_batches_chooses_no_snapshot() {
    let (_world, _a, mut b) = two();
    joins_with_a_snapshot(&mut b);
    b.snapshots = super::Snapshots::default();
    b.batches_due = true;
    assert!(matches!(next(&mut b), Body::FetchBatches { .. }));
    named(&mut b);
    assert!(b.snapshots.required.is_none());

    let (_world, _a, mut b) = two();
    b.core_vector = BTreeMap::from([(A_ID, 1)]);
    joins_with_a_snapshot(&mut b);
    assert!(b.snapshots.required.is_none());
}

/// Checks that `b` fetches the batches next, with `notices` notices and no error.
fn falls_back(b: &mut DatabaseSync, notices: usize) {
    assert!(matches!(next(b), Body::FetchBatches { .. }));
    assert_eq!(b.notices.len(), notices, "{:?}", b.notices);
    assert!(b.error.is_none());
}

/// A joining device, after `change`, given the header of the snapshot it chose, and whether it
/// loads its content.
fn joining_with_a_header(change: fn(&mut DatabaseSync)) -> (DatabaseSync, bool) {
    let (world, _a, mut b) = two();
    change(&mut b);
    joins_with_a_snapshot(&mut b);
    assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    let loads = out.iter().any(|a| matches!(a, Action::LoadSnapshot { .. }));
    (b, loads)
}

/// Whatever keeps a joining device from a snapshot it chose, it fetches the batches at once,
/// and does not choose again; the app is told only of a content that was wrong.
#[test]
fn a_joining_device_falls_back_to_the_batches() {
    for (reason, notices) in [
        (NotLoaded::Unreached, 0),
        (NotLoaded::BrokenOff, 0),
        (NotLoaded::WrongBytes, 1),
        (NotLoaded::Refused, 1),
    ] {
        let (mut b, loads) = joining_with_a_header(|_| {});
        assert!(loads);
        b.snapshot_not_loaded(SNAPSHOT, reason, 0);
        falls_back(&mut b, notices);
    }
}

// One case in each of the next tests: more states of a database at once are too much for the
// small stack of an unoptimized test in WebAssembly.

/// As above, for a content larger than what batches may take in memory.
#[test]
fn a_joining_device_falls_back_from_a_large_snapshot() {
    let (mut b, loads) = joining_with_a_header(|b| b.options.catch_up_memory = 9);
    assert!(!loads);
    b.options.catch_up_memory = 64 << 20;
    falls_back(&mut b, 0);
}

/// As above, when the relay answers with an error for now.
#[test]
fn a_joining_device_falls_back_when_the_relay_gives_an_error() {
    let (mut b, _) = joining_with_a_header(|_| {});
    b.snapshots.loading = None;
    b.refused(&Requested::Snapshot, ErrorCode::Internal, 1_000);
    b.hold = 0;
    falls_back(&mut b, 0);
}

/// As above, for a header that does not read.
#[test]
fn a_joining_device_falls_back_from_a_header_that_does_not_read() {
    let (_world, _a, mut b) = two();
    joins_with_a_snapshot(&mut b);
    next(&mut b);
    b.on_snapshot(Some(vec![1]), 0, &mut Vec::new());
    falls_back(&mut b, 0);
}

/// As above, with no snapshot at the relay.
#[test]
fn a_joining_device_with_no_snapshot_to_take_fetches_the_batches() {
    let (_world, _a, mut b) = two();
    joins_with_a_snapshot(&mut b);
    next(&mut b);
    b.on_snapshot(None, 0, &mut Vec::new());
    assert!(matches!(next(&mut b), Body::FetchBatches { .. }));
    assert_eq!((b.notices.len(), b.error.is_none()), (0, true));
}

/// With `compaction` on a joining device never chooses a snapshot.
#[test]
fn a_joining_device_that_compacts_fetches_the_batches() {
    let (_world, _a, mut b) = two();
    b.options.compaction = true;
    joins_with_a_snapshot(&mut b);
    assert!(b.batches_allowed(0));
}

/// A device that is not joining and holds more of another id than the frontier takes the
/// snapshot all the same (it is behind on some other id), and keeps what it holds beyond.
#[test]
fn a_snapshot_below_the_batch_vector_of_another_id_is_taken() {
    let (world, _a, mut b) = two();
    b.processed.insert(A_ID, 2);
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert!(
        out.iter()
            .any(|action| matches!(action, Action::LoadSnapshot { restart: true, .. }))
    );
    b.snapshot_loaded(
        SNAPSHOT,
        &BTreeMap::from([(A_ID, 4)]),
        &BTreeMap::from([(A_ID, 4)]),
        false,
        &mut Vec::new(),
    );
    assert_eq!(
        b.processed.get(&A_ID),
        Some(&2),
        "what it held beyond stays"
    );
}

/// `snapshotRequired` with null: a current device makes a snapshot at what is stable, signs
/// it once the content is up, and puts it; `gap`, `snapshotConflict` and `blobNotFound` drop it
/// (8.4).
#[test]
fn snapshot_required_with_none_makes_and_puts_one() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    assert_eq!(prepare(&world, &mut b), [], "not enough became stable");
    b.snapshot_required(&Value::Null, 0);
    let made = |out: &[Action]| {
        out.iter().find_map(|action| match action {
            Action::MakeSnapshot {
                snapshot_id,
                frontier,
                ..
            } => Some((*snapshot_id, frontier.clone())),
            _ => None,
        })
    };
    let (id, frontier) = made(&prepare(&world, &mut b)).expect("a MakeSnapshot");
    assert_eq!(frontier, BTreeMap::from([(A_ID, 4)]));
    assert_eq!(prepare(&world, &mut b), [], "one at a time");
    b.snapshot_made(id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    let Some((Body::PutSnapshot { header, .. }, _)) = b.put_snapshot_request() else {
        panic!("a putSnapshot");
    };
    let header = SnapshotHeader::decode(&header).unwrap();
    header.verify(b.device.public_keys()).unwrap();
    assert_eq!(header.body().frontier, BTreeMap::from([(A_ID, (1, HASH))]));
    assert_eq!(header.body().previous, None);
    // `gap`: the relay's heads are asked for, and it is made again; the content is dropped.
    let dropped = Action::DropBlob {
        sync_id: b.sync_id,
        address: [3; 32],
    };
    let mut out = Vec::new();
    b.snapshot_refused(ErrorCode::Gap, &Value::Null, &mut out);
    assert_eq!(out, std::slice::from_ref(&dropped));
    assert!(b.heads_due);
    let (id, _) = made(&prepare(&world, &mut b)).expect("made again");
    b.snapshot_made(id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    b.put_snapshot_request().expect("put again");
    // `snapshotConflict`: another device made one, fetched; the duty is done.
    let mut out = Vec::new();
    b.snapshot_refused(
        ErrorCode::SnapshotConflict,
        &Value::Bytes(vec![9; 16]),
        &mut out,
    );
    assert_eq!(out, [dropped]);
    assert!(matches!(
        b.snapshot_request(),
        Some((Body::FetchSnapshot { .. }, _))
    ));
    assert_eq!(made(&prepare(&world, &mut b)), None);
}

/// A snapshot stored becomes the current one; the next is made once enough more is stable.
#[test]
fn a_snapshot_stored_is_current_and_the_next_waits_for_more() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.options.snapshot_transactions = 4;
    assert_eq!(
        prepare(&world, &mut b),
        [],
        "a batch of 4 writes, seen before this run, is not more than 4"
    );
    b.snapshot_sizes(A_ID, 1, 5, 100);
    let out = prepare(&world, &mut b);
    let Some(Action::MakeSnapshot { snapshot_id, .. }) = out.first() else {
        panic!("a MakeSnapshot: {out:?}");
    };
    let id = *snapshot_id;
    b.snapshot_made(id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    b.put_snapshot_request().unwrap();
    let mut out = Vec::new();
    b.snapshot_stored(&mut out);
    assert!(
        out.contains(&late(vec![BTreeMap::from([(A_ID, 4)])])),
        "its own counts"
    );
    assert_eq!(b.status(crate::protocol::State::Syncing).snapshot, Some(id));
    assert_eq!(prepare(&world, &mut b), [], "nothing more is stable");
}

/// A random source that always fails.
struct NoRandom;

impl cairndb_crypto::RandomSource for NoRandom {
    type Error = ();

    fn fill_random(&self, _: &mut [u8]) -> Result<(), ()> {
        Err(())
    }
}

/// Each device waits 30 seconds longer than the one before it to make a snapshot nobody needs
/// yet, and makes none when another did meanwhile (8.4, "When").
#[test]
fn the_devices_make_a_snapshot_in_turn() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.options.snapshot_transactions = 1;
    let state = b.list.state();
    let mut devices = state.current_device_ids().keys();
    let place = devices.position(|device| *device == b.fingerprint).unwrap();
    let turn = b.turn();
    assert_eq!(turn, 30_000 * u64::try_from(place).unwrap());
    assert!(turn > 0, "the test needs a device that is not the first");
    let made = |b: &mut DatabaseSync, now: u64| {
        let mut out = Vec::new();
        b.snapshot_prepare(now, &world.random, &mut out).unwrap();
        out.iter().any(|a| matches!(a, Action::MakeSnapshot { .. }))
    };
    b.snapshots.check_due = true;
    assert!(!made(&mut b, 1_000));
    assert_eq!(b.snapshot_wakes_at(), Some(1_000 + turn));
    b.snapshots.check_due = true;
    assert!(!made(&mut b, 20_000), "the wait does not start again");
    assert_eq!(b.snapshot_wakes_at(), Some(1_000 + turn));
    // Another device's snapshot came meanwhile.
    b.options.snapshot_transactions = 1_000;
    assert!(!made(&mut b, 1_000 + turn));
    assert_eq!(b.snapshot_wakes_at(), None);
    b.options.snapshot_transactions = 1;
    b.snapshots.check_due = true;
    assert!(!made(&mut b, 100_000));
    // A random source that fails once its turn has come: the wait does not start again.
    b.snapshot_prepare(100_000 + turn, &NoRandom, &mut Vec::new())
        .unwrap_err();
    assert!(made(&mut b, 100_000 + turn));
    assert_eq!(b.snapshot_wakes_at(), None);
}

/// No turn is longer than five minutes, however many devices come before.
#[test]
fn a_turn_is_never_long() {
    assert_eq!(super::turn_after(0), 0);
    assert_eq!(super::turn_after(9), 270_000);
    assert_eq!(super::turn_after(11), 300_000);
    assert_eq!(super::turn_after(usize::MAX), 300_000);
}

/// A header can claim any size with a relay that lets it pass: as many writes as the current
/// snapshot covers count as as large, so it does not put off the next one for good (8.4,
/// "When").
#[test]
fn a_false_size_does_not_put_off_the_next_snapshot() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    b.options.snapshot_transactions = 2;
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.size = u64::MAX;
    let current = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.on_snapshot(Some(current.encode()), 0, &mut Vec::new());
    let mut next = |last_write: u64| {
        let link = Link {
            hash: [8; 32],
            previous: HASH,
            first_write: 5,
            last_write,
            quarantined: false,
        };
        b.held.insert((A_ID, 2), link);
        let from = BTreeMap::from([(A_ID, 1)]);
        b.is_worth_a_snapshot(&from, &BTreeMap::from([(A_ID, 2)]))
    };
    assert!(!next(7), "3 writes, of 4 covered");
    assert!(next(8));
}

/// Batches smaller than the current snapshot are not worth a new one, however many
/// transactions they hold (8.4, "When").
#[test]
fn the_next_snapshot_waits_for_batches_as_large_as_the_current_one() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.size = 50_000;
    let current = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.on_snapshot(Some(current.encode()), 0, &mut Vec::new());
    let next = |b: &DatabaseSync| {
        let from = BTreeMap::from([(A_ID, 1)]);
        b.is_worth_a_snapshot(&from, &BTreeMap::from([(A_ID, 3)]))
    };
    b.snapshot_sizes(A_ID, 1, 10_001, 50_000);
    b.snapshot_sizes(A_ID, 2, 10_001, 49_000);
    assert!(!next(&b));
    b.snapshot_sizes(A_ID, 3, 1, 1_000);
    assert!(next(&b));
}

/// `blobNotFound`: dropped, and "When" counts from its frontier.
#[test]
fn a_snapshot_whose_blob_is_missing_is_dropped() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.options.snapshot_transactions = 1;
    let Some(Action::MakeSnapshot { snapshot_id, .. }) = prepare(&world, &mut b).first().cloned()
    else {
        panic!("a MakeSnapshot");
    };
    b.snapshot_made(snapshot_id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    b.put_snapshot_request().unwrap();
    let mut out = Vec::new();
    b.snapshot_refused(ErrorCode::BlobNotFound, &Value::Null, &mut out);
    assert_eq!(out, [], "no blob to drop");
    assert_eq!(prepare(&world, &mut b), []);
    let Some(Action::MakeSnapshot { snapshot_id, .. }) = prepare(&world, &mut b).first().cloned()
    else {
        return;
    };
    panic!("made again at the same frontier: {snapshot_id:?}");
}

/// With compaction on, the core may compact up to a snapshot that counts, and only batches
/// stable by the device's own reports; never while `schemaMismatch` transactions wait (8.3).
#[test]
fn compaction_waits_for_a_counting_snapshot_and_no_schema_mismatch() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.options.compaction = true;
    assert_eq!(prepare(&world, &mut b), [], "no snapshot counts");
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    b.core_state(1, 1, 1, Vec::new(), BTreeMap::new());
    assert_eq!(
        prepare(&world, &mut b),
        [],
        "a schemaMismatch transaction waits"
    );
    b.core_state(1, 0, 0, Vec::new(), BTreeMap::new());
    let compact = Action::CompactTo {
        sync_id: SYNC_ID,
        frontier: BTreeMap::from([(
            A_ID,
            FrontierBatch {
                number: 1,
                last_write: 4,
            },
        )]),
    };
    assert_eq!(prepare(&world, &mut b), [compact]);
    assert_eq!(prepare(&world, &mut b), [], "given once");
}

/// A compacted device whose covering snapshots all stop counting keeps their late transactions
/// quarantined and makes one again (8.3).
#[test]
fn a_compacted_frontier_no_snapshot_covers_is_snapshotted_again() {
    let (world, mut a, mut b) = two();
    let a_ref = &a;
    stable_a_batch(&world, a_ref, &mut b);
    b.options.compaction = true;
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    prepare(&world, &mut b);
    assert!(!b.snapshots.compacted.is_empty());
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let removal = a.outbox_entries[0].clone();
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    // A grants B the key of epoch 2, which the removal started.
    a.make_reports_and_grants(0, &world.random, &mut Vec::new())
        .unwrap();
    let grants: Vec<Vec<u8>> = a.outbox_grants.iter().cloned().collect();
    b.on_grants(&grants, false, &mut Vec::new());
    assert!(
        !b.take_queued().contains(&late(Vec::new())),
        "the late transactions stay quarantined"
    );
    let Some(Action::MakeSnapshot { frontier, .. }) = prepare(&world, &mut b).first().cloned()
    else {
        panic!("a MakeSnapshot");
    };
    assert_eq!(frontier, BTreeMap::from([(A_ID, 4)]));
}

/// The status names the devices that hold stability back: current, with no settled report.
#[test]
fn devices_with_no_settled_report_block_compaction() {
    let (world, a, mut b) = two();
    let devices = [a.fingerprint, b.fingerprint, world.fingerprint('C')];
    for device in devices {
        assert!(blocking(&b, device));
    }
    stable_a_batch(&world, &a, &mut b);
    prepare(&world, &mut b);
    for device in devices {
        assert!(!blocking(&b, device));
    }
}

/// The relay's snapshot stopped being current, and it may have deleted the batches it covered:
/// a device from which nothing came may wait for the next one, so its report is not waited for
/// (8.4, "When").
#[test]
fn a_device_that_waits_for_a_snapshot_does_not_hold_it_back() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    let c = world.fingerprint('C');
    b.reports.latest.remove(&c);
    let made = |b: &mut DatabaseSync| {
        let actions = prepare(&world, b);
        let makes = |action: &Action| matches!(action, Action::MakeSnapshot { .. });
        actions.iter().any(makes)
    };
    b.options.snapshot_transactions = 1;
    assert!(!made(&mut b), "no snapshot was ever deleted");
    b.snapshot_required(&Value::Null, 0);
    assert!(made(&mut b));
    assert!(blocking(&b, c), "the person still sees it");
}

/// A snapshot too large for the devices is not tried again at every exchange, though another
/// device waits for one, as each try reads the whole database: only once as much more is stable
/// as makes a snapshot worth it. Meanwhile the status says that this device waits.
#[test]
fn a_snapshot_too_large_is_tried_again_once_more_is_stable() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.reports.latest.remove(&world.fingerprint('C'));
    b.snapshot_required(&Value::Null, 0);
    let made = |b: &mut DatabaseSync| {
        prepare(&world, b).iter().find_map(|action| match action {
            Action::MakeSnapshot { snapshot_id, .. } => Some(*snapshot_id),
            _ => None,
        })
    };
    let id = made(&mut b).expect("another device waits for it");
    b.snapshot_not_made(id, true);
    assert!(b.snapshots.check_due, "looked at again, for the status");
    for _ in 0..3 {
        assert_eq!(made(&mut b), None);
    }
    b.snapshots.batches_after = 0;
    b.session = Session::Open;
    (b.in_flight, b.exchanging) = (false, false);
    assert_eq!(b.status(State::UpToDate).state, State::Waiting);
    // A's batch 2, of writes 5 to 14, becomes stable.
    let link = Link {
        hash: [9; 32],
        previous: HASH,
        first_write: 5,
        last_write: 14,
        quarantined: false,
    };
    b.held.insert((A_ID, 2), link);
    b.processed.insert(A_ID, 2);
    b.fetched.insert(A_ID, 2);
    b.core_vector.insert(A_ID, 14);
    b.relay.as_mut().unwrap().batch_heads.insert(A_ID, 2);
    for report in b.reports.latest.values_mut().chain(&mut b.reports.own) {
        report.held.insert(A_ID, (2, [9; 32]));
        report.sequence += 1;
    }
    b.options.snapshot_transactions = 10;
    assert_eq!(made(&mut b), None, "not enough");
    b.options.snapshot_transactions = 9;
    let id = made(&mut b).expect("enough more is stable");
    // A failure of another kind is tried again at the next exchange.
    b.snapshots.too_large.clear();
    b.snapshot_not_made(id, false);
    assert!(made(&mut b).is_some());
}

/// The core found one of this device's transactions late: new keys (7.9).
#[test]
fn an_own_late_transaction_asks_for_new_keys() {
    let (_world, _a, mut b) = two();
    b.own_transaction_late();
    assert_eq!(
        b.take_queued(),
        [Action::NewKeysNeeded {
            sync_id: SYNC_ID,
            reason: NewKeysReason::Late,
        }]
    );
}

/// Late transactions waiting for the core are quarantined, with reason `late`.
#[test]
fn late_transactions_are_quarantined_before_the_core_has_them() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    let c_id = world.id('C');
    b.pending.insert(
        (c_id, 1),
        super::super::receive::Pending::for_test(vec![test_transaction(c_id, 1, 2)]),
    );
    let mut out = Vec::new();
    b.hand_to_core(&mut out);
    assert!(out.iter().any(|action| matches!(
        action,
        Action::Quarantine {
            reason: QuarantineReason::Late,
            transactions,
            ..
        } if transactions.len() == 1
    )));
}

/// A frontier never names a batch whose writes the core set aside: every later transaction
/// would be late (8.4, "Content").
#[test]
fn a_frontier_names_no_writes_the_core_set_aside() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.core_vector.insert(A_ID, 2);
    b.snapshot_required(&Value::Null, 0);
    assert_eq!(prepare(&world, &mut b), []);
    // The core took them back in: it says so with what it holds, though nothing is applied.
    let vector = BTreeMap::from([(A_ID, 4)]);
    b.core_holds(vector);
    assert!(matches!(
        prepare(&world, &mut b).first(),
        Some(Action::MakeSnapshot { .. })
    ));
}

/// The core set aside writes of an own batch that this device reported: every frontier must
/// reach the batch and none may name it. While C waits for a snapshot, the status says so.
#[test]
fn a_device_that_keeps_a_snapshot_back_is_not_up_to_date() {
    let (world, a, mut b) = two();
    let own = b.own_ids[0];
    b.snapshots.own.insert((own, 1), (HASH, 3));
    b.processed.insert(own, 1);
    stable_a_batch(&world, &a, &mut b);
    let heads = &mut b.relay.as_mut().unwrap().batch_heads;
    heads.insert(own, 1);
    for report in b.reports.latest.values_mut().chain(&mut b.reports.own) {
        report.held.insert(own, (1, HASH));
    }
    b.reports.latest.remove(&world.fingerprint('C'));
    b.snapshot_required(&Value::Null, 0);
    b.core_holds(BTreeMap::from([(A_ID, 4), (own, 2)]));
    assert_eq!(prepare(&world, &mut b), []);
    assert!(b.keeps_a_snapshot_back());
    b.snapshots.batches_after = 0;
    b.session = Session::Open;
    (b.in_flight, b.exchanging) = (false, false);
    let state = |b: &DatabaseSync| b.status(State::UpToDate).state;
    assert_eq!(state(&b), State::Waiting);
    b.core_holds(BTreeMap::from([(A_ID, 4), (own, 3)]));
    let out = prepare(&world, &mut b);
    assert!(
        matches!(out.first(), Some(Action::MakeSnapshot { .. })),
        "{out:?}"
    );
    assert!(!b.keeps_a_snapshot_back());
    assert_ne!(state(&b), State::Waiting);
}

/// A device that receives nothing is told of its own writes by handing them: it can name them in
/// a frontier.
#[test]
fn own_writes_handed_are_held_by_the_core() {
    let (_world, _a, mut b) = two();
    let own = b.own_ids[0];
    b.own_transactions(
        vec![test_transaction(own, 1, 2), test_transaction(own, 3, 5)],
        0,
    );
    assert_eq!(b.core_vector.get(&own), Some(&7));
}

/// A `putSnapshot` lost with the connection, or refused for a while, goes again as the same
/// header.
#[test]
fn a_put_lost_or_held_back_goes_again() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.snapshot_required(&Value::Null, 0);
    let Some(Action::MakeSnapshot { snapshot_id, .. }) = prepare(&world, &mut b).first().cloned()
    else {
        panic!("a MakeSnapshot");
    };
    b.snapshot_made(snapshot_id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    let first = b.put_snapshot_request().expect("a putSnapshot").0;
    assert!(b.put_snapshot_request().is_none(), "sent once");
    b.connection_closed();
    assert_eq!(b.put_snapshot_request().expect("sent again").0, first);
    // Refused for a while, to log in again, or for an entry the relay lacks: kept, and the
    // entries go first.
    for code in [
        ErrorCode::RateLimited,
        ErrorCode::Unauthenticated,
        ErrorCode::SessionExpired,
        ErrorCode::UnknownEpoch,
        ErrorCode::UnknownDevice,
    ] {
        b.heads_due = false;
        let mut out = Vec::new();
        b.snapshot_refused(code, &Value::Null, &mut out);
        let lacks_entry = matches!(code, ErrorCode::UnknownEpoch | ErrorCode::UnknownDevice);
        let looked_for = b.heads_due || out.iter().any(|a| matches!(a, Action::Outbox { .. }));
        assert_eq!(
            looked_for, lacks_entry,
            "{code}: what the relay lacks is looked for"
        );
        assert!(
            !out.iter().any(|a| matches!(a, Action::DropBlob { .. })),
            "{code}: nothing dropped"
        );
        assert_eq!(b.put_snapshot_request().expect("kept").0, first, "{code}");
    }
}

/// Content made for a snapshot given up meanwhile, or under an epoch that changed, is dropped:
/// the caller deletes its blob.
#[test]
fn content_made_for_a_snapshot_given_up_is_dropped() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.snapshot_required(&Value::Null, 0);
    let Some(Action::MakeSnapshot { snapshot_id, .. }) = prepare(&world, &mut b).first().cloned()
    else {
        panic!("a MakeSnapshot");
    };
    let mut out = Vec::new();
    b.snapshot_made([0xee; 16], [4; 32], 10, FORM, &mut out);
    assert_eq!(
        out,
        [Action::DropBlob {
            sync_id: b.sync_id,
            address: [4; 32]
        }],
        "not the snapshot asked for"
    );
    let mut out = Vec::new();
    b.snapshot_made(snapshot_id, [3; 32], 10, FORM, &mut out);
    assert_eq!(out, []);
    // Made under an epoch that is no longer the current one: dropped, and made again.
    b.snapshots.made.as_mut().expect("made").0.epoch = 7;
    let out = prepare(&world, &mut b);
    assert_eq!(
        out[0],
        Action::DropBlob {
            sync_id: b.sync_id,
            address: [3; 32]
        }
    );
    assert!(matches!(out[1], Action::MakeSnapshot { .. }), "{out:?}");
}

/// `snapshotBytes` decides as well as `snapshotTransactions`.
#[test]
fn enough_bytes_make_a_snapshot() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.options.snapshot_bytes = 1_000;
    b.snapshot_sizes(A_ID, 1, 1, 1_000);
    assert_eq!(prepare(&world, &mut b), [], "not more than 1,000 bytes");
    b.snapshot_sizes(A_ID, 1, 1, 1_001);
    assert!(matches!(
        prepare(&world, &mut b).first(),
        Some(Action::MakeSnapshot { .. })
    ));
}

/// A snapshot naming one of this device's own ids above what it sealed is someone else's
/// history: not taken (8.4, "Using one").
#[test]
fn a_snapshot_above_what_this_device_sealed_is_not_taken() {
    let (world, _a, mut b) = two();
    let own = b.own_ids[0];
    let body = HeaderBody {
        frontier: BTreeMap::from([(own, (3, HASH))]),
        ..header(&world, &b, 'C', SNAPSHOT).body().clone()
    };
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(Some(signed.encode()), 0, &mut out);
    assert!(
        !out.iter()
            .any(|action| matches!(action, Action::LoadSnapshot { .. }))
    );
}

/// The snapshot named is judged only once the entries its heads name are held.
#[test]
fn a_snapshot_waits_for_the_entries_its_heads_name() {
    let (world, _a, mut b) = two();
    let body = HeaderBody {
        heads: vec![[6; 32]],
        ..header(&world, &b, 'C', SNAPSHOT).body().clone()
    };
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(Some(signed.encode()), 0, &mut out);
    assert!(
        !out.iter()
            .any(|action| matches!(action, Action::LoadSnapshot { .. }))
    );
    assert!(b.entries_due, "the head is asked for");
}

/// A snapshot whose heads never come is given up after three exchanges, and batches are
/// fetched again.
#[test]
fn a_snapshot_whose_heads_never_come_is_given_up() {
    let (world, _a, mut b) = two();
    let body = HeaderBody {
        heads: vec![[6; 32]],
        ..header(&world, &b, 'C', SNAPSHOT).body().clone()
    };
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    b.on_snapshot(Some(signed.encode()), 0, &mut Vec::new());
    for _ in 0..3 {
        assert!(!b.batches_allowed(u64::MAX));
        b.snapshot_exchange_ended();
    }
    assert!(b.batches_allowed(u64::MAX));
}

/// Only a snapshot that has counted keeps late transactions quarantined for a compacted
/// frontier: a covering header that never counted does not (8.3).
#[test]
fn a_header_that_never_counted_keeps_nothing_quarantined() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    b.snapshots.compacted = BTreeMap::from([(
        A_ID,
        FrontierBatch {
            number: 1,
            last_write: 4,
        },
    )]);
    // It names a batch of C this device does not hold: it never counts.
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.frontier = BTreeMap::from([(A_ID, (1, HASH)), (world.id('C'), (9, [2; 32]))]);
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.snapshots.known.push(signed);
    let mut out = Vec::new();
    b.give_late(true, &mut out);
    assert_eq!(
        out,
        [late(vec![BTreeMap::from([(A_ID, 4)])])],
        "the compacted frontier only"
    );
}

/// A header that never counted keeps nothing quarantined after a restart either: whether a
/// header counted is kept with the caller (8.3, threat-model 5.3).
#[test]
fn review_never_counted_header_counts_after_restart() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let c = world.id('C');
    b.held.insert(
        (c, 1),
        Link {
            hash: [8; 32],
            previous: [0; 32],
            first_write: 1,
            last_write: 6,
            quarantined: false,
        },
    );
    let compacted = BTreeMap::from([(
        A_ID,
        FrontierBatch {
            number: 1,
            last_write: 4,
        },
    )]);
    // Names A's batch 1 under a hash this device does not hold: it never counts.
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.frontier = BTreeMap::from([(A_ID, (1, [2; 32])), (c, (1, [2; 32]))]);
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.snapshots.compacted = compacted.clone();
    let mut out = Vec::new();
    b.keep_header(signed, &mut out);
    b.give_late(true, &mut out);
    let Some(Action::Snapshots { headers, .. }) = out
        .iter()
        .rev()
        .find(|action| matches!(action, Action::Snapshots { .. }))
        .cloned()
    else {
        panic!("headers kept");
    };
    assert!(!headers[0].counted);
    // After a restart, the headers kept with the caller come back.
    b.snapshots = super::Snapshots::default();
    b.resume_snapshots(&headers, None, false, compacted);
    let mut out = Vec::new();
    b.give_late(true, &mut out);
    assert_eq!(
        out,
        [late(vec![BTreeMap::from([(A_ID, 4)])])],
        "after restart"
    );
}

/// A header served first under a real snapshot's id does not hide the real one.
#[test]
fn review_same_id_shadows_genuine() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.frontier = BTreeMap::from([(A_ID, (1, [2; 32]))]);
    let other = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    let mut out = Vec::new();
    b.on_snapshot(Some(other.encode()), 0, &mut out);
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert_eq!(b.counting().len(), 1, "the genuine header counts");
}

/// A header that counted keeps its flag across a restart, so its late transactions stay
/// quarantined for the compacted frontier once its signer is removed.
#[test]
fn a_counted_header_keeps_counting_for_the_compacted_frontier_after_a_restart() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    let Some(Action::Snapshots { headers, .. }) = out
        .iter()
        .rev()
        .find(|action| matches!(action, Action::Snapshots { .. }))
        .cloned()
    else {
        panic!("headers kept");
    };
    assert!(headers[0].counted);
}

/// Headers past the limit are forgotten oldest first only if they never counted; a counting
/// header goes only when another counting one reaches its frontier.
#[test]
fn eviction_keeps_counting_headers_others_do_not_reach() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let mut out = Vec::new();
    let counting = header(&world, &b, 'C', SNAPSHOT);
    b.keep_header(counting.clone(), &mut out);
    for n in 0..20_u8 {
        // Not held: never count.
        let mut body = header(&world, &b, 'C', [n + 100; 16]).body().clone();
        body.frontier = BTreeMap::from([(world.id('C'), (9, [n; 32]))]);
        let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
        b.keep_header(signed, &mut out);
    }
    assert_eq!(b.snapshots.known.len(), super::MAX_KNOWN);
    assert!(
        b.header(&counting.hash()).is_some(),
        "the counting header stays"
    );
}

/// A header over the size limit is refused.
#[test]
fn a_header_over_64_kib_is_too_large() {
    let mut bytes = vec![0x83, 0x01];
    bytes.resize(crate::snapshot::MAX_SNAPSHOT_HEADER_BYTES + 1, 0);
    assert_eq!(
        SnapshotHeader::decode(&bytes).unwrap_err().name(),
        "tooLarge"
    );
}

/// Compaction waits after a restart until the core has said what it holds quarantined.
#[test]
fn compaction_waits_for_the_core_state() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.options.compaction = true;
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    b.reports.core_known = false;
    assert_eq!(prepare(&world, &mut b), []);
    b.core_state(1, 0, 0, Vec::new(), BTreeMap::new());
    assert!(matches!(
        prepare(&world, &mut b).first(),
        Some(Action::CompactTo { .. })
    ));
}

/// A device not joining refuses a snapshot whose frontier names a batch it holds under
/// another hash.
#[test]
fn a_snapshot_naming_another_hash_than_held_is_not_taken() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    b.held.get_mut(&(A_ID, 1)).unwrap().hash = [8; 32];
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert!(
        !out.iter()
            .any(|action| matches!(action, Action::LoadSnapshot { .. }))
    );
}

/// After loading, the headers kept with the caller hold the loaded body alone under its id, so
/// a restart starts from it and not from another body of that id served before.
#[test]
fn the_loaded_header_alone_is_kept_under_its_id() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.frontier = BTreeMap::from([(A_ID, (9, [2; 32]))]);
    let forged = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.keep_header(forged, &mut Vec::new());
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let real = header(&world, &b, 'C', SNAPSHOT);
    b.on_snapshot(Some(real.encode()), 0, &mut Vec::new());
    let mut out = Vec::new();
    b.snapshot_loaded(
        SNAPSHOT,
        &[(A_ID, 4)].into(),
        &[(A_ID, 4)].into(),
        false,
        &mut out,
    );
    let Some(Action::Snapshots { headers, .. }) = out
        .iter()
        .find(|action| matches!(action, Action::Snapshots { .. }))
    else {
        panic!("headers kept again");
    };
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].header, real.encode());
}

/// A header whose signer is not current does not make this device forget its own batches.
#[test]
fn a_removed_signers_header_prunes_nothing() {
    let (world, mut a, mut b) = two();
    let own = b.own_ids[0];
    b.snapshots.own.insert((own, 2), ([4; 32], 7));
    a.remove_now(&[world.fingerprint('C')], &world.random, &mut Vec::new())
        .unwrap();
    let removal = a.outbox_entries[0].clone();
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    let mut body = header(&world, &b, 'C', SNAPSHOT).body().clone();
    body.frontier = BTreeMap::from([(own, (50, [2; 32]))]);
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.on_snapshot(Some(signed.encode()), 0, &mut Vec::new());
    assert!(b.snapshots.own.contains_key(&(own, 2)));
}

/// `snapshotConflict` naming the header's own snapshot: an earlier send of it was stored and its
/// reply lost. It is taken as stored, and its content is kept.
#[test]
fn a_conflict_naming_its_own_snapshot_is_a_put_whose_reply_was_lost() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.snapshot_required(&Value::Null, 0);
    let id = prepare(&world, &mut b)
        .iter()
        .find_map(|action| match action {
            Action::MakeSnapshot { snapshot_id, .. } => Some(*snapshot_id),
            _ => None,
        })
        .expect("a MakeSnapshot");
    b.snapshot_made(id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    b.put_snapshot_request().expect("a putSnapshot");
    let mut out = Vec::new();
    b.snapshot_refused(
        ErrorCode::SnapshotConflict,
        &Value::Bytes(id.to_vec()),
        &mut out,
    );
    assert!(
        !out.iter()
            .any(|action| matches!(action, Action::DropBlob { .. })),
        "{out:?}"
    );
    assert_eq!(b.snapshots.current, Some(id));
}

/// A device that is not joining starts again from the snapshot: it asks for the content with
/// `restart`, and once it is taken in drops what it was handed and not sealed, to be handed it
/// again (8.4, "Using one").
#[test]
fn a_device_not_joining_starts_again_from_a_snapshot() {
    let (world, _a, mut b) = two();
    b.unsealed.push_back(vec![vec![1, 2, 3]]);
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    let restart = out.iter().find_map(|action| match action {
        Action::LoadSnapshot { restart, .. } => Some(*restart),
        _ => None,
    });
    assert_eq!(restart, Some(true));
    b.snapshot_loaded(
        SNAPSHOT,
        &BTreeMap::from([(A_ID, 4)]),
        &BTreeMap::from([(A_ID, 4)]),
        false,
        &mut Vec::new(),
    );
    assert!(b.unsealed.is_empty(), "handed again");
    assert_eq!(b.processed.get(&A_ID), Some(&1));
    assert!(b.batches_allowed(0));
}

/// A joining device that ends joining while its content loads still loaded it as a joiner:
/// what it was handed stays, unless the caller says it started again, since it held
/// transactions by then (8.4, "Using one").
#[test]
fn a_load_asked_for_while_joining_starts_again_only_over_transactions() {
    for restarted in [false, true] {
        let (world, _a, mut b) = two();
        b.target = Some(BTreeMap::new());
        b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
        next(&mut b);
        let mut out = Vec::new();
        let header = header(&world, &b, 'C', SNAPSHOT).encode();
        b.on_snapshot(Some(header), 0, &mut out);
        assert!(
            out.iter()
                .any(|action| matches!(action, Action::LoadSnapshot { restart: false, .. }))
        );
        b.target = None;
        b.unsealed.push_back(vec![vec![1, 2, 3]]);
        let vector = BTreeMap::from([(A_ID, 4)]);
        b.snapshot_loaded(SNAPSHOT, &vector, &vector, restarted, &mut Vec::new());
        assert_eq!(b.unsealed.is_empty(), restarted);
    }
}

/// The core moved the transactions of an own batch to a new id as it started again: that batch
/// is fetched as another device's from then on, also when a crash came right after the load.
#[test]
fn own_batches_whose_transactions_moved_are_let_go_of() {
    let (_world, _a, mut b) = two();
    let own = b.own_ids[0];
    for (number, last_write) in [(1, 2), (2, 5), (3, 6)] {
        b.snapshots.own.insert((own, number), ([4; 32], last_write));
        let mut chain = OwnChain::new(own);
        (chain.number, chain.hash, chain.last_write) = (number, [4; 32], last_write);
        b.chains.insert(own, chain);
    }
    b.fetched.insert(own, 3);
    b.processed.insert(own, 3);
    b.core_vector.insert(own, 6);
    let mut out = Vec::new();
    b.let_go_of_moved_batches(&mut out);
    assert_eq!(out, [], "the core holds them all");
    b.core_vector.insert(own, 3);
    b.let_go_of_moved_batches(&mut out);
    assert!(
        matches!(&out[..], [Action::OwnBatchesDropped { from: 2, chain, .. }]
            if (chain.number, chain.last_write) == (1, 2)),
        "{out:?}"
    );
    assert_eq!((b.fetched[&own], b.processed[&own]), (1, 1));
    assert!(b.batches_due);
}

/// A device that sealed batches beyond the snapshot's frontier starts again from it too: the
/// core makes those writes again under a new id (8.4, "Using one").
#[test]
fn a_device_that_sealed_beyond_the_frontier_starts_again() {
    let (world, _a, mut b) = two();
    let own = b.own_ids[0];
    b.chains.insert(
        own,
        OwnChain {
            number: 2,
            last_write: 5,
            ..OwnChain::new(own)
        },
    );
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(&mut b);
    let mut out = Vec::new();
    b.on_snapshot(
        Some(header(&world, &b, 'C', SNAPSHOT).encode()),
        0,
        &mut out,
    );
    assert!(
        out.iter()
            .any(|action| matches!(action, Action::LoadSnapshot { restart, .. } if *restart))
    );
}

/// A joining device gives the header's ids and the compaction option with the content to
/// load. A content refused is not asked for again; a failure that may pass is.
#[test]
fn a_refused_content_is_not_asked_for_again() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    let load = |b: &mut DatabaseSync| {
        b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
        next(b);
        let mut out = Vec::new();
        b.on_snapshot(Some(header(&world, b, 'C', SNAPSHOT).encode()), 0, &mut out);
        out.into_iter().find_map(|action| match action {
            Action::LoadSnapshot { ids, compacted, .. } => Some((ids, compacted)),
            _ => None,
        })
    };
    let (ids, compacted) = load(&mut b).expect("a LoadSnapshot");
    let header_ids: std::collections::BTreeSet<DeviceId> = header(&world, &b, 'C', SNAPSHOT)
        .body()
        .frontier
        .keys()
        .copied()
        .collect();
    assert_eq!((ids, compacted), (header_ids, false));
    b.snapshot_not_loaded(SNAPSHOT, NotLoaded::Unreached, 0);
    assert!(
        load(&mut b).is_some(),
        "asked for again after a failure that may pass"
    );
    b.snapshot_not_loaded(SNAPSHOT, NotLoaded::Refused, 0);
    assert!(b.notices.contains(&Notice::SnapshotNotTaken {
        snapshot_id: SNAPSHOT,
        reason: "refused",
    }));
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    assert!(
        !b.snapshots.fetch_due,
        "a refused content is not fetched again"
    );
}

/// The relay names the snapshot `id` for the batches B asks for: whether B asks for its content.
fn fetches(world: &World, b: &mut DatabaseSync, id: SnapshotId, now: u64) -> bool {
    b.snapshot_required(&Value::Bytes(id.to_vec()), now);
    if !std::mem::take(&mut b.snapshots.fetch_due) {
        return false;
    }
    let mut out = Vec::new();
    b.on_snapshot(Some(header(world, b, 'C', id).encode()), now, &mut out);
    out.iter()
        .any(|action| matches!(action, Action::LoadSnapshot { .. }))
}

/// A snapshot of which bytes came, and that was not taken in, is fetched after `retryLater`,
/// then after twice as long each time, up to 24 hours after wrong bytes and an hour otherwise.
/// The relay is asked for batches as often as before, and the error says when the download is
/// tried again. Another snapshot waits as long as one that was taken in would make it, and a
/// failure before any byte lengthens nothing.
#[test]
fn a_snapshot_not_taken_in_is_fetched_less_and_less_often() {
    const HOUR: u64 = 3_600_000;
    for (reason, longest) in [
        (NotLoaded::WrongBytes, 24 * HOUR),
        (NotLoaded::BrokenOff, HOUR),
        (NotLoaded::Storage, HOUR),
        (NotLoaded::NoKey, HOUR),
    ] {
        let (world, _a, mut b) = two();
        b.target = Some(BTreeMap::new());
        let later = b.options.retry_later;
        let mut now = 0;
        for times in 0..14 {
            assert!(fetches(&world, &mut b, SNAPSHOT, now), "{reason:?}: {now}");
            b.snapshot_not_loaded(SNAPSHOT, reason, now);
            let until = now + (later << times).min(longest);
            assert_eq!(b.error.unwrap().retry_at, Some(until));
            assert_eq!(b.snapshots.batches_after, now + later);
            assert!(!fetches(&world, &mut b, SNAPSHOT, until - 1), "{reason:?}");
            assert_eq!(b.error.unwrap().retry_at, Some(until));
            assert_eq!(b.snapshots.batches_after, until);
            now = until;
        }
        let told = Notice::SnapshotNotTaken {
            snapshot_id: SNAPSHOT,
            reason: "addressMismatch",
        };
        assert_eq!(b.notices.contains(&told), reason == NotLoaded::WrongBytes);
        let other = [77; 16];
        for tries in 0..4 {
            let now = now + tries * later;
            assert!(fetches(&world, &mut b, other, now));
            b.snapshot_not_loaded(other, NotLoaded::Unreached, now);
        }
    }
}

/// The content of the snapshot `id`, asked for, is taken in.
fn takes(b: &mut DatabaseSync, id: SnapshotId) {
    b.snapshot_loaded(
        id,
        &BTreeMap::new(),
        &BTreeMap::new(),
        false,
        &mut Vec::new(),
    );
}

/// A relay that names another snapshot each time, whose content is never one, gets a few
/// downloads a day too.
#[test]
fn downloads_of_many_snapshots_that_fail_come_less_and_less_often() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    let later = b.options.retry_later;
    let mut downloads = 0;
    let day = 24 * 60 * later;
    for turn in 1..day / 1_000 {
        let now = turn * 1_000;
        let mut id = [0; 16];
        id[..8].copy_from_slice(&(turn % 200).to_be_bytes());
        if fetches(&world, &mut b, id, now) {
            downloads += 1;
            b.snapshot_not_loaded(id, NotLoaded::BrokenOff, now);
        }
    }
    assert!((5..=30).contains(&downloads), "{downloads} in a day");
}

/// A snapshot this device started from is not downloaded again, and one after the other, with no
/// batch in between, less and less often: a relay that names its snapshot, or a few in turn, for
/// every request costs one download per wait. A batch that comes ends that.
#[test]
fn snapshots_that_help_nothing_are_downloaded_less_and_less_often() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    let later = b.options.retry_later;
    let [one, other, third] = [[71; 16], [72; 16], [73; 16]];
    assert!(fetches(&world, &mut b, one, 1));
    takes(&mut b, one);
    assert!(b.batches_due);
    assert!(!fetches(&world, &mut b, one, 1 + 100 * later));
    assert_eq!(b.error.unwrap().name, "snapshotRequired");
    let day = 24 * 60 * later;
    let mut downloads = 0;
    for turn in 0..day / 1_000 {
        let id = [other, third, one][usize::try_from(turn % 3).unwrap()];
        if fetches(&world, &mut b, id, 1 + turn * 1_000) {
            downloads += 1;
            takes(&mut b, id);
        }
    }
    assert!((5..=30).contains(&downloads), "{downloads} in a day");
    b.batches_given(true);
    let next = if b.snapshots.started.as_ref().unwrap().id == one {
        other
    } else {
        one
    };
    assert!(fetches(&world, &mut b, next, day), "a batch came since");
}

/// Told that the relay deleted batches it lacks, a device makes no snapshot: the relay would
/// refuse one below them, and it would help no other device.
#[test]
fn a_device_that_lacks_deleted_batches_makes_no_snapshot() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    b.snapshot_required(&Value::Null, 0);
    let made = |b: &mut DatabaseSync| {
        let out = prepare(&world, b);
        out.iter()
            .any(|action| matches!(action, Action::MakeSnapshot { .. }))
    };
    let held = b.relay.as_ref().unwrap().batch_heads[&A_ID];
    b.relay.as_mut().unwrap().batch_heads.insert(A_ID, held + 1);
    assert!(!made(&mut b));
    assert_eq!(b.error.unwrap().name, "snapshotRequired");
    b.relay.as_mut().unwrap().batch_heads.insert(A_ID, held);
    b.snapshots.check_due = true;
    assert!(made(&mut b), "one that holds them does");
}

/// `snapshotConflict` though no other snapshot came between: the relay deleted batches above
/// the frontier. The same one is not made and uploaded again, a later one is.
#[test]
fn a_frontier_refused_as_too_low_is_not_offered_again() {
    let (world, a, mut b) = two();
    stable_a_batch(&world, &a, &mut b);
    let make = |b: &mut DatabaseSync| {
        b.snapshot_required(&Value::Null, 0);
        let out = prepare(&world, b);
        out.iter().find_map(|action| match action {
            Action::MakeSnapshot { snapshot_id, .. } => Some(*snapshot_id),
            _ => None,
        })
    };
    let id = make(&mut b).expect("a MakeSnapshot");
    b.snapshot_made(id, [3; 32], 10, FORM, &mut Vec::new());
    prepare(&world, &mut b);
    b.put_snapshot_request().expect("a putSnapshot");
    b.snapshot_refused(ErrorCode::SnapshotConflict, &Value::Null, &mut Vec::new());
    b.snapshots.fetch_due = false;
    assert_eq!(make(&mut b), None);
    b.snapshots.too_low = BTreeMap::from([(A_ID, (0, HASH))]);
    assert!(make(&mut b).is_some(), "another frontier");
}

/// `syncNow` ends the wait but after wrong bytes, and a new key the wait for a key; the next
/// wait is as long as if it had not.
#[test]
fn what_ends_the_wait_for_a_snapshot() {
    for (reason, by_sync_now, by_a_key) in [
        (NotLoaded::WrongBytes, false, false),
        (NotLoaded::BrokenOff, true, false),
        (NotLoaded::Storage, true, false),
        (NotLoaded::NoKey, true, true),
    ] {
        for (sync_now, over) in [(true, by_sync_now), (false, by_a_key)] {
            let (world, _a, mut b) = two();
            b.target = Some(BTreeMap::new());
            let later = b.options.retry_later;
            assert!(fetches(&world, &mut b, SNAPSHOT, 0));
            b.snapshot_not_loaded(SNAPSHOT, reason, 0);
            if sync_now {
                b.sync_now();
            } else {
                b.snapshot_key_came();
            }
            assert_eq!(fetches(&world, &mut b, SNAPSHOT, 1), over, "{reason:?}");
            if over {
                b.snapshot_not_loaded(SNAPSHOT, reason, 1);
                assert_eq!(b.error.unwrap().retry_at, Some(1 + 2 * later));
            }
        }
    }
}

/// After `snapshotRequired`, a reply with the header of another snapshot, one that cannot be
/// read, or the right one whose heads never come does not keep the device from asking for
/// batches: with nothing but the timer, it does after `retryLater`.
#[test]
fn a_header_of_no_use_does_not_stop_the_batches() {
    let (world, _a, b) = two();
    let right = header(&world, &b, 'C', SNAPSHOT);
    let mut lacking = right.body().clone();
    lacking.heads = vec![[200; 32]];
    let lacking = SnapshotHeader::sign(lacking, world.device('C'), &world.random).unwrap();
    let mut forged = right.encode();
    *forged.last_mut().unwrap() ^= 1;
    for (name, reply) in [
        ("another", header(&world, &b, 'C', [77; 16]).encode()),
        ("not a header", vec![1, 2, 3]),
        ("a bad signature", forged),
        ("heads missing", lacking.encode()),
    ] {
        let (_, _, mut b) = two();
        b.target = Some(BTreeMap::new());
        let later = b.options.retry_later;
        b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 5);
        b.snapshots.fetch_due = false;
        b.on_snapshot(Some(reply), 5, &mut Vec::new());
        assert!(!b.batches_due, "{name}");
        assert_eq!(b.snapshot_wakes_at(), Some(5 + later), "{name}");
        b.snapshot_tick(4 + later);
        assert!(!b.batches_due, "{name}");
        b.snapshot_tick(5 + later);
        assert!(b.batches_due && b.batches_allowed(5 + later), "{name}");
        assert_eq!(b.snapshot_wakes_at(), None, "{name}");
    }
}

/// On a forked list the key that opens a content may come after it: the snapshot is asked for
/// again then, with no notice.
#[test]
fn a_content_no_key_opens_is_asked_for_again() {
    let (world, _a, mut b) = two();
    b.target = Some(BTreeMap::new());
    let ask = |b: &mut DatabaseSync| {
        b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
        next(b);
        let mut out = Vec::new();
        b.on_snapshot(Some(header(&world, b, 'C', SNAPSHOT).encode()), 0, &mut out);
        out.iter()
            .any(|action| matches!(action, Action::LoadSnapshot { .. }))
    };
    assert!(ask(&mut b));
    // The host found that no key opens it, so it is not refused.
    b.snapshot_not_loaded(SNAPSHOT, NotLoaded::NoKey, 0);
    b.keys.insert(1, cairndb_crypto::Key::from_bytes([9; 32]));
    b.snapshot_key_came();
    assert!(ask(&mut b), "asked for again, with the key that came");
    assert!(
        !b.notices
            .iter()
            .any(|notice| matches!(notice, Notice::SnapshotNotTaken { .. }))
    );
}

/// B joins from the snapshot of C whose frontier is A's batch 1 (writes 1 to 4), and holds no
/// batch of A above it. Returns the headers B keeps with the caller.
fn join_from_the_snapshot(
    world: &World,
    b: &mut DatabaseSync,
) -> Vec<crate::protocol::events::KeptHeader> {
    join_at(world, b, 1)
}

/// B joins from a snapshot of C whose frontier is A's batch `number`, of writes 1 to 4.
fn join_at(
    world: &World,
    b: &mut DatabaseSync,
    number: u64,
) -> Vec<crate::protocol::events::KeptHeader> {
    b.target = Some(BTreeMap::new());
    b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
    next(b);
    let mut body = header(world, b, 'C', SNAPSHOT).body().clone();
    body.frontier = BTreeMap::from([(A_ID, (number, HASH))]);
    let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    b.on_snapshot(Some(signed.encode()), 0, &mut Vec::new());
    let mut out = Vec::new();
    b.snapshot_loaded(
        SNAPSHOT,
        &[(A_ID, 4)].into(),
        &[(A_ID, 4)].into(),
        false,
        &mut out,
    );
    out.into_iter()
        .find_map(|action| match action {
            Action::Snapshots { headers, .. } => Some(headers),
            _ => None,
        })
        .expect("headers kept")
}

/// What B asks for of A's batches: the `since` of its next `fetchBatches`.
fn since_of_a(b: &mut DatabaseSync) -> Option<u64> {
    match b.fetch_batches() {
        Some((Body::FetchBatches { since, .. }, _)) => since.get(&A_ID).copied(),
        _ => panic!("fetchBatches"),
    }
}

/// A batch that waited for a key when the device started from a snapshot that covers it is not
/// fetched again, neither once it waited too long nor for want of memory: the relay may have
/// deleted it, and would then give no batch of any device, only name that snapshot again.
#[test]
fn a_batch_the_snapshot_covers_is_not_fetched_again() {
    for for_want_of_memory in [false, true] {
        let (world, _a, mut b) = two();
        let head = Header {
            suite: 1,
            sync_id: SYNC_ID,
            device_id: A_ID,
            number: 1,
            epoch: 9,
        };
        b.waiting.push(WaitingBatch {
            object: head.to_bytes().to_vec(),
            device_id: A_ID,
            number: 1,
            key_of: Some(9),
            since: 0,
        });
        b.fetched.insert(A_ID, 1);
        join_at(&world, &mut b, 4);
        assert!(b.waiting.is_empty(), "the content holds its writes");
        if for_want_of_memory {
            let memory = std::mem::replace(&mut b.options.catch_up_memory, 1);
            let c = world.id('C');
            let pending = Pending::for_test(vec![test_transaction(c, 1, 2)]);
            b.pending.insert((c, 1), pending);
            b.retry_waiting(&mut Vec::new());
            b.pending.clear();
            b.options.catch_up_memory = memory;
        } else {
            b.drop_old_waiting(b.options.waiting_batch_age);
        }
        assert_eq!(since_of_a(&mut b), Some(4), "{for_want_of_memory}");
    }
}

/// Nor is a batch taken in whose transactions the core had not all taken when the device started
/// from the snapshot, once it is let go of as memory runs short.
#[test]
fn a_covered_batch_let_go_of_is_not_fetched_again() {
    let (world, _a, mut b) = two();
    let pending = Pending::for_test(vec![test_transaction(A_ID, 1, 2)]);
    b.pending.insert((A_ID, 1), pending);
    b.fetched.insert(A_ID, 1);
    b.applying = true;
    join_at(&world, &mut b, 4);
    b.options.catch_up_memory = 1;
    assert_eq!(since_of_a(&mut b), Some(4));
    assert!(b.pending.is_empty(), "let go of");
}

/// A device that joined from a snapshot holds the batches its frontier names (8.4, "Counts"):
/// its removal of A names the frontier batch, as it names every batch it holds (7.7 step 2),
/// and not `[0, null]`, which would set aside A's stable writes on every device.
#[test]
fn a_removal_after_joining_from_a_snapshot_names_the_frontier_batch() {
    let (world, a, mut b) = two();
    join_from_the_snapshot(&world, &mut b);
    assert_eq!(removal_of_a(&world, &a, &mut b), (1, Some(HASH)));
    assert!(
        b.take_queued().contains(&Action::Cutoff {
            sync_id: SYNC_ID,
            device_id: A_ID,
            last_write: Some(4),
        }),
        "the core keeps the frontier batch's writes"
    );
}

/// After a restart, the snapshot this device started from comes back with the headers kept,
/// and its frontier batch is still named.
#[test]
fn the_frontier_batch_is_named_after_a_restart() {
    let (world, a, mut b) = two();
    let headers = join_from_the_snapshot(&world, &mut b);
    b.snapshots = super::Snapshots::default();
    b.resume_snapshots(
        &headers,
        Some((SNAPSHOT, BTreeMap::from([(A_ID, 4)]))),
        false,
        BTreeMap::new(),
    );
    assert_eq!(removal_of_a(&world, &a, &mut b), (1, Some(HASH)));
}

/// A batch after the frontier that does not chain to it breaks the start: the caller is told
/// to keep that, and after a restart, before the batch is fetched again, a removal still does
/// not name the frontier batch it disputes.
#[test]
fn a_broken_start_stays_broken_after_a_restart() {
    let (world, a, mut b) = two();
    let headers = join_from_the_snapshot(&world, &mut b);
    let forked = Link {
        hash: [8; 32],
        previous: [9; 32],
        first_write: 5,
        last_write: 6,
        quarantined: false,
    };
    assert!(!b.follows_start(A_ID, 2, &forked));
    assert!(
        b.take_queued()
            .contains(&Action::StartedBroken { sync_id: SYNC_ID })
    );
    b.snapshots = super::Snapshots::default();
    b.resume_snapshots(
        &headers,
        Some((SNAPSHOT, BTreeMap::from([(A_ID, 4)]))),
        true,
        BTreeMap::new(),
    );
    assert_eq!(removal_of_a(&world, &a, &mut b), (0, None));
}

/// A removal by another device that names the frontier batch under another hash: this device
/// holds no second batch as proof, so it reports `forkSuspected` naming the snapshot's signer,
/// not `equivocation`, and accepts nothing of A.
#[test]
fn a_removal_naming_another_hash_at_the_frontier_is_a_suspected_fork() {
    let (world, _a, mut b) = two();
    // The same device list elsewhere: B there holds A's batch 1 under another hash.
    let (other_world, other_a, mut other) = two();
    other.held.insert(
        (A_ID, 1),
        Link {
            hash: [9; 32],
            previous: [0; 32],
            first_write: 1,
            last_write: 4,
            quarantined: false,
        },
    );
    other.processed.insert(A_ID, 1);
    assert_eq!(
        removal_of_a(&other_world, &other_a, &mut other),
        (1, Some([9; 32]))
    );
    let removal = other.outbox_entries[0].clone();
    join_from_the_snapshot(&world, &mut b);
    let mut out = Vec::new();
    b.on_entries(&[removal], false, 0, &mut out);
    out.extend(b.take_queued());
    assert!(out.contains(&Action::Cutoff {
        sync_id: SYNC_ID,
        device_id: A_ID,
        last_write: Some(0),
    }));
    assert!(b.notices.contains(&Notice::ForkSuspected {
        device: world.fingerprint('C')
    }));
    assert!(
        !b.notices
            .iter()
            .any(|notice| matches!(notice, Notice::Equivocation { .. }))
    );
}

/// A cut-off below the frontier names a batch the snapshot covers, which this device never
/// held: nothing proves it, so nothing is accepted (6.6).
#[test]
fn a_cutoff_below_the_frontier_accepts_nothing() {
    let (world, _a, mut b) = two();
    join_at(&world, &mut b, 3);
    let cutoff = crate::device_list::Cutoff {
        number: 2,
        hashes: vec![HASH],
    };
    assert_eq!(b.last_write_accepted(A_ID, &cutoff), 0);
}

/// Then the device shows fewer records than the others and nothing it does can change that: it
/// says so, and is not up to date.
#[test]
fn a_device_that_started_above_a_cutoff_says_so() {
    let (world, _a, mut b) = two();
    // Made elsewhere by a device that holds A's batch 1 only.
    let (other_world, a, mut other) = two();
    hold_a_batch(&mut other);
    assert_eq!(removal_of_a(&other_world, &a, &mut other).0, 1);
    let removal = other.outbox_entries[0].clone();
    join_at(&world, &mut b, 3);
    b.on_entries(&[removal], false, 0, &mut Vec::new());
    b.in_flight = false;
    let status = b.status(State::UpToDate);
    assert_eq!(status.error.unwrap().name, "cutoffBelowSnapshot");
    assert_ne!(status.state, State::UpToDate);
}

/// While a cut-off is disputed or its removal is not trusted, no snapshot is made, whoever
/// waits for one: the reset that settles it may cut below its frontier.
#[test]
fn no_snapshot_is_made_while_a_cutoff_is_not_settled() {
    let world = World::with_devices(4);
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let add_d = world.add('A', 'D', 4, &add_c);
    let (world, a, mut b) = syncs(world, &[&create, &add_b, &add_c, &add_d]);
    stable_a_batch(&world, &a, &mut b);
    let report = content(&b, world.fingerprint('D'), 10);
    b.reports.latest.insert(world.fingerprint('D'), report);
    assert!(b.may_make_snapshot());
    // C and D remove one another in entries that did not see each other.
    let nothing_held = LastBatch {
        number: 0,
        hash: None,
    };
    for (signer, gone) in [('C', 'D'), ('D', 'C')] {
        let entry = world.remove(signer, gone, nothing_held, 2, 5, &add_d);
        b.on_entries(&[entry.encode()], false, 0, &mut Vec::new());
    }
    assert!(b.list.state().reset_advised());
    assert!(!b.may_make_snapshot());
}

/// The number and hash B's removal of A names for A's id.
fn removal_of_a(world: &World, a: &DatabaseSync, b: &mut DatabaseSync) -> (u64, Option<Hash>) {
    b.remove_now(&[a.fingerprint], &world.random, &mut Vec::new())
        .unwrap();
    let removal = crate::device_list::Entry::decode(&b.outbox_entries[0]).unwrap();
    let crate::device_list::Kind::RemoveDevice { cutoffs, .. } = &removal.body().kind else {
        panic!("a removal");
    };
    (cutoffs[&A_ID].number, cutoffs[&A_ID].hash)
}

/// A cut-off another device names at, or above, the frontier of the snapshot this device
/// started from accepts the frontier batch's writes (6.6): they are held, as batch 1 taken in
/// would be. One naming another hash there splits A's chains, and accepts nothing.
#[test]
fn a_cutoff_at_or_above_the_frontier_accepts_its_writes() {
    let (world, _a, mut b) = two();
    join_from_the_snapshot(&world, &mut b);
    let cutoff = |number, hash| crate::device_list::Cutoff {
        number,
        hashes: vec![hash],
    };
    assert_eq!(b.last_write_accepted(A_ID, &cutoff(1, HASH)), 4, "at it");
    assert_eq!(
        b.last_write_accepted(A_ID, &cutoff(3, [9; 32])),
        4,
        "above it"
    );
    assert_eq!(
        b.last_write_accepted(A_ID, &cutoff(1, [9; 32])),
        0,
        "another hash"
    );
}

/// Once the snapshot it started from is broken (a batch after the frontier did not chain to
/// it), the device no longer counts the frontier batch as held.
#[test]
fn a_broken_start_names_no_frontier_batch() {
    let (world, a, mut b) = two();
    join_from_the_snapshot(&world, &mut b);
    if let Some(started) = &mut b.snapshots.started {
        started.broken = true;
    }
    let cutoff = crate::device_list::Cutoff {
        number: 1,
        hashes: vec![HASH],
    };
    assert_eq!(b.last_write_accepted(A_ID, &cutoff), 0);
    assert_eq!(removal_of_a(&world, &a, &mut b), (0, None));
}

/// Writes under an earlier id of this device can be set aside too, as when they saw writes above
/// a cut-off: a frontier names no batch of them, or no content could be made for it (8.4).
#[test]
fn a_frontier_names_no_batch_of_an_own_id_that_was_set_aside() {
    let (_world, _a, mut b) = two();
    let earlier = [77; 16];
    b.snapshots.own.insert((earlier, 1), ([1; 32], 3));
    b.snapshots.own.insert((earlier, 2), ([2; 32], 5));
    b.core_vector.remove(&earlier);
    assert_eq!(b.highest_known(earlier, 1, 2), None);
    b.core_vector.insert(earlier, 4);
    assert_eq!(b.highest_known(earlier, 1, 2), Some((1, [1; 32])));
    b.core_vector.insert(earlier, 5);
    assert_eq!(b.highest_known(earlier, 1, 2), Some((2, [2; 32])));
}

/// A snapshot that another covers says nothing of what is late: a device that joined later may
/// know only the other, and must judge as the rest do (8.4, "Late transactions").
#[test]
fn a_covered_snapshot_makes_nothing_late() {
    let (world, _a, mut b) = two();
    hold_a_batch(&mut b);
    let c = world.id('C');
    let link = Link {
        hash: [2; 32],
        previous: [0; 32],
        first_write: 1,
        last_write: 3,
        quarantined: false,
    };
    b.held.insert((c, 1), link);
    let earlier = header(&world, &b, 'C', SNAPSHOT);
    let mut body = header(&world, &b, 'C', [8; 16]).body().clone();
    body.frontier.insert(c, (1, [2; 32]));
    let later = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
    let mut out = Vec::new();
    b.snapshots.known = vec![earlier.clone()];
    assert_eq!(b.late_frontiers(), [[(A_ID, 4)].into()]);
    b.keep_header(later, &mut out);
    assert_eq!(b.late_frontiers(), [[(A_ID, 4), (c, 3)].into()]);
}

/// A snapshot in a compression this version does not know, or whose content is larger than its
/// options allow once decompressed: a joining device takes the batches instead, without a
/// word; a device that needs the snapshot says why it cannot take it, and does not ask again.
#[test]
fn a_content_it_cannot_decompress_is_not_downloaded() {
    let unknown = ContentForm {
        compression: Compression::from_number(2),
        size: 30,
    };
    let large = ContentForm {
        size: (1 << 30) + 1,
        ..FORM
    };
    for (content, why) in [(unknown, "unsupportedSuite"), (large, "tooLarge")] {
        for joining in [true, false] {
            let (world, _a, mut b) = two();
            if joining {
                joins_with_a_snapshot(&mut b);
            } else {
                b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), 0);
            }
            assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
            let body = HeaderBody {
                content,
                ..header(&world, &b, 'C', SNAPSHOT).body().clone()
            };
            let signed = SnapshotHeader::sign(body, world.device('C'), &world.random).unwrap();
            let mut out = Vec::new();
            b.on_snapshot(Some(signed.encode()), 0, &mut out);
            assert!(
                !out.iter()
                    .any(|action| matches!(action, Action::LoadSnapshot { .. })),
                "{why}"
            );
            if joining {
                falls_back(&mut b, 0);
            } else {
                assert!(
                    b.notices.iter().any(|notice| matches!(
                        notice,
                        Notice::SnapshotNotTaken { snapshot_id: SNAPSHOT, reason } if *reason == why
                    )),
                    "{why}: {:?}",
                    b.notices
                );
                let later = b.options.retry_later;
                b.snapshot_tick(later);
                b.snapshot_required(&Value::Bytes(SNAPSHOT.to_vec()), later);
                assert!(!b.snapshots.fetch_due, "{why}: not asked for again");
                assert_eq!(b.snapshots.required, None, "{why}");
                b.session = Session::Open;
                (b.in_flight, b.exchanging) = (false, false);
                assert_eq!(b.status(State::UpToDate).state, State::Waiting, "{why}");
                b.snapshot_required(&Value::Bytes(vec![6; 16]), later);
                assert!(b.snapshots.fetch_due, "{why}: another is");
                assert!(matches!(next(&mut b), Body::FetchSnapshot { .. }));
            }
        }
    }
}
