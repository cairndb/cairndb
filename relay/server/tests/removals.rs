//! What the relay takes of removals, resets and snapshots (`spec/sync.md` sections 6.7 and 8.4):
//! only those made on its newest list, with cut-offs no lower than what it deleted or what its
//! snapshot holds.

use std::collections::BTreeMap;

use cairndb_crypto::{Key, PrivateKeys, make_grant};
use cairndb_relay::{BlobUpload, RelayStore, Settings};
use cairndb_sync::Compression;
use cairndb_sync::device_list::{
    Body as EntryBody, Entry, EpochStart, Hash, Kind, LastBatch, device_id,
};
use cairndb_sync::protocol::{Body, ErrorCode, Outcome, Value};
use cairndb_sync::snapshot::{ContentForm, HeaderBody, SnapshotHeader};
use sha2::{Digest, Sha256};

mod common;

use common::*;

const MINUTE: u64 = 60_000;

impl World {
    fn id_of(keys: &PrivateKeys) -> [u8; 16] {
        device_id(&SYNC_ID, &keys.public_keys().fingerprint())
    }

    /// The start of epoch `epoch` by `signer`.
    fn epoch(&self, epoch: u32, signer: &PrivateKeys) -> EpochStart {
        EpochStart {
            epoch,
            key_check: [0; 32],
            identity_grant: make_grant(
                &SYNC_ID,
                epoch,
                &Key::from_bytes([2; 32]),
                self.identity.public_keys(),
                signer,
                &SEEDED,
            )
            .unwrap(),
        }
    }

    /// The removal of `device` by `signer` after `parent`, entry `number`, with `cutoff`.
    fn removal(
        &self,
        signer: &PrivateKeys,
        device: &PrivateKeys,
        (number, parent): (u64, Hash),
        cutoff: u64,
    ) -> Entry {
        let removed = device.public_keys().fingerprint();
        let leaves = removed == signer.public_keys().fingerprint();
        let body = EntryBody {
            sync_id: SYNC_ID,
            number,
            parents: vec![parent],
            signer: signer.public_keys().fingerprint(),
            kind: Kind::RemoveDevice {
                device: removed,
                cutoffs: BTreeMap::from([(Self::id_of(device), last(cutoff))]),
                epoch: (!leaves).then(|| self.epoch(2, signer)),
            },
        };
        Entry::sign(body, signer, &SEEDED).unwrap()
    }

    /// Sends `entry` alone from `connection`; its result.
    fn append(&mut self, connection: u64, entry: &Entry) -> Outcome {
        self.append_bytes(connection, entry.encode())
    }

    fn append_bytes(&mut self, connection: u64, entry: Vec<u8>) -> Outcome {
        let body = Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![entry],
            grants: Vec::new(),
        };
        match self.request(connection, body) {
            Body::Results { mut results } => results.remove(0),
            other => panic!("{other:?}"),
        }
    }

    fn head(&self) -> (u64, Hash) {
        (2, Entry::decode(&self.add_b).unwrap().hash())
    }

    /// `connection`'s device stores batches 1 to `count` under `keys`.
    fn store_batches(&mut self, connection: u64, keys: &PrivateKeys, count: u64) {
        let id = Self::id_of(keys);
        let batches = (1..=count).map(|n| batch(id, n, 1, 0)).collect();
        let body = Body::PutBatches {
            sync_id: SYNC_ID,
            batches,
        };
        let reply = self.request(connection, body);
        assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    }

    /// The device of `connection` uploads and puts a snapshot with `heads` whose frontier is B's
    /// batch `through`.
    fn put_snapshot(&mut self, connection: u64, heads: Vec<Hash>, through: u64) -> Body {
        let keys = if connection == A { &self.a } else { &self.b }.clone();
        let content = [u8::try_from(connection).unwrap(), 9];
        let token = self.token(connection);
        let address: [u8; 32] = Sha256::digest(content).into();
        let upload = BlobUpload {
            offset: 0,
            size: 2,
            bytes: &content,
            snapshot: true,
        };
        let now = self.now;
        self.relay
            .put_blob(&token, None, &SYNC_ID, &address, upload, now)
            .unwrap();
        let body = HeaderBody {
            sync_id: SYNC_ID,
            snapshot_id: [content[0]; 16],
            previous: None,
            heads,
            frontier: BTreeMap::from([(Self::id_of(&self.b), (through, [0; 32]))]),
            epoch: 1,
            address,
            size: 2,
            content: ContentForm {
                compression: Compression::PLAIN,
                size: 2,
            },
            signer: keys.public_keys().fingerprint(),
        };
        let header = SnapshotHeader::sign(body, &keys, &SEEDED).unwrap().encode();
        self.request(
            connection,
            Body::PutSnapshot {
                sync_id: SYNC_ID,
                header,
            },
        )
    }
}

fn last(number: u64) -> LastBatch {
    LastBatch {
        number,
        hash: (number > 0).then_some([1; 32]),
    }
}

fn list_changed() -> Outcome {
    refused(ErrorCode::ListChanged, Value::Null)
}

fn too_low() -> Outcome {
    refused(ErrorCode::CutoffTooLow, Value::Null)
}

/// A removal and a reset made before the relay's newest entry are refused, and taken once made
/// again on it.
#[test]
fn a_removal_or_reset_on_an_older_list_is_refused() {
    let mut world = World::new();
    let (a, b, c) = (world.a.clone(), world.b.clone(), keys());
    let old = world.head();
    let add_c = add_entry(&a, &c, 3, old.1);
    assert_eq!(world.append_bytes(A, add_c.clone()), stored(0));
    let newest = Entry::decode(&add_c).unwrap().hash();

    let stale = world.removal(&a, &b, (3, old.1), 0);
    assert_eq!(world.append(A, &stale), list_changed());
    let leave = world.removal(&b, &b, (3, old.1), 0);
    assert_eq!(world.append(B, &leave), list_changed());
    let identity = world.identity.clone();
    world.log_in(X, &identity);
    let reset = |world: &World, (number, parent): (u64, Hash)| {
        let body = EntryBody {
            sync_id: SYNC_ID,
            number,
            parents: vec![parent],
            signer: identity.public_keys().fingerprint(),
            kind: Kind::Reset {
                keep: vec![a.public_keys().fingerprint()],
                cutoffs: [&b, &c]
                    .into_iter()
                    .map(|gone| (World::id_of(gone), last(0)))
                    .collect(),
                epoch: world.epoch(2, &identity),
            },
        };
        Entry::sign(body, &identity, &SEEDED).unwrap()
    };
    let without_c = {
        let mut body = reset(&world, (3, old.1)).body().clone();
        if let Kind::Reset { cutoffs, .. } = &mut body.kind {
            cutoffs.remove(&World::id_of(&c));
        }
        Entry::sign(body, &identity, &SEEDED).unwrap()
    };
    assert_eq!(world.append(X, &without_c), list_changed());
    let made_again = reset(&world, (4, newest));
    assert_eq!(world.append(X, &made_again), stored(0));
}

/// Also when no device is current, the identity can add a new one, and then reset the list
/// keeping it: what a person who lost every device needs (6.3).
#[test]
fn the_identity_adds_a_device_and_resets_when_none_is_current() {
    let mut world = World::new();
    let (a, b, identity) = (world.a.clone(), world.b.clone(), world.identity.clone());
    let removal = world.removal(&a, &b, (3, world.head().1), 0);
    assert_eq!(world.append(A, &removal), stored(0));
    let leave = world.removal(&a, &a, (4, removal.hash()), 0);
    assert_eq!(world.append(A, &leave), stored(0));

    let new = keys();
    let add = add_entry(&identity, &new, 5, leave.hash());
    world.log_in(X, &identity);
    assert_eq!(world.append_bytes(X, add.clone()), stored(0));
    let body = EntryBody {
        sync_id: SYNC_ID,
        number: 6,
        parents: vec![Entry::decode(&add).unwrap().hash()],
        signer: identity.public_keys().fingerprint(),
        kind: Kind::Reset {
            keep: vec![new.public_keys().fingerprint()],
            cutoffs: [&a, &b]
                .into_iter()
                .map(|gone| (World::id_of(gone), last(0)))
                .collect(),
            epoch: world.epoch(3, &identity),
        },
    };
    let reset = Entry::sign(body, &identity, &SEEDED).unwrap();
    assert_eq!(world.append(X, &reset), stored(0));
    // The new device logs in from then on.
    world.log_in(X, &new);
}

/// Two devices that remove each other: the first at the relay counts, and the other is no
/// device any more.
#[test]
fn of_two_devices_that_remove_each_other_the_first_at_the_relay_stays() {
    let mut world = World::new();
    let (a, b) = (world.a.clone(), world.b.clone());
    let head = (3, world.head().1);
    let (by_a, by_b) = (
        world.removal(&a, &b, head, 0),
        world.removal(&b, &a, head, 0),
    );
    assert_eq!(world.append(A, &by_a), stored(0));
    let gone = refused(ErrorCode::DeviceRemoved, Value::Null);
    assert_eq!(world.append(A, &by_b), gone);
}

/// A device that adds entries without pause cannot keep a removal of it out: after a refused
/// one, the relay takes no other device's entries until it could be signed again. Nor can one
/// keep such entries out for good by sending removals made on an old list.
#[test]
fn after_a_refused_removal_other_entries_wait_a_moment() {
    let mut world = World::new();
    let (a, b) = (world.a.clone(), world.b.clone());
    let old = world.head();
    let add = |number, parent| add_entry(&b, &keys(), number, parent);
    let first = add(3, old.1);
    let head = Entry::decode(&first).unwrap().hash();
    assert_eq!(world.append_bytes(B, first), stored(0));
    let stale = world.removal(&a, &b, (3, old.1), 0);
    assert_eq!(world.append(A, &stale), list_changed());
    let second = add(4, head);
    world.now += 1_000;
    let wait = refused(ErrorCode::RateLimited, Value::Uint(29_000));
    assert_eq!(world.append_bytes(B, second.clone()), wait);
    // B sends the removal of A itself, stale, again and again: the time is not made longer.
    world.now += 29_000;
    assert_eq!(world.append(A, &stale), list_changed());
    assert_eq!(world.append_bytes(B, second.clone()), stored(0));
    // Once as long has passed again, there is another.
    world.now += 30_000;
    assert_eq!(world.append(A, &stale), list_changed());
    let third = add(5, Entry::decode(&second).unwrap().hash());
    assert!(matches!(world.append_bytes(B, third), Outcome { code, .. }
        if code == ErrorCode::RateLimited.code()));
    let again = world.removal(&a, &b, (5, Entry::decode(&second).unwrap().hash()), 0);
    assert_eq!(world.append(A, &again), stored(0));
}

/// Neither limit on entries holds a removal back: the device to remove could fill both.
#[test]
fn the_entry_limits_hold_no_removal_back() {
    let settings = Settings {
        entries_per_device_per_day: 1,
        entries_per_database: 2,
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings);
    let (a, b) = (world.a.clone(), world.b.clone());
    let head = world.head();
    let full = world.append_bytes(A, add_entry(&a, &keys(), 3, head.1));
    assert_eq!(full.code, ErrorCode::RateLimited.code());
    let removal = world.removal(&a, &b, (3, head.1), 0);
    assert_eq!(world.append(A, &removal), stored(0));
}

/// Devices that each add others after the same old entry cannot leave the list with more heads
/// than a removal has room to name as parents.
#[test]
fn a_list_never_has_too_many_heads_for_a_removal() {
    let mut world = World::new();
    let (a, b) = (world.a.clone(), world.b.clone());
    let head = world.head();
    let mut heads = Vec::new();
    for _ in 0..64 {
        let add = add_entry(&b, &keys(), 3, head.1);
        assert_eq!(world.append_bytes(B, add.clone()), stored(0));
        heads.push(Entry::decode(&add).unwrap().hash());
    }
    let one_more = add_entry(&b, &keys(), 3, head.1);
    assert_eq!(world.append_bytes(B, one_more), list_changed());
    // It held no other entry back, as a refused removal does, and one after a head is taken.
    let after_one = add_entry(&b, &keys(), 4, heads[0]);
    assert_eq!(world.append_bytes(B, after_one.clone()), stored(0));
    heads[0] = Entry::decode(&after_one).unwrap().hash();
    heads.sort_unstable();
    let mut body = world.removal(&a, &b, (5, head.1), 0).body().clone();
    body.parents = heads;
    let removal = Entry::sign(body, &a, &SEEDED).unwrap();
    assert_eq!(world.append(A, &removal), stored(0));
}

/// A thief can fill the list with entries. The identity, with which a person takes the database
/// back, still adds a device, up to a limit a day of its own.
#[test]
fn a_full_list_takes_the_identitys_entries() {
    let settings = Settings {
        // The entry that created the database counts as one.
        entries_per_device_per_day: 3,
        entries_per_database: 2,
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings);
    let identity = world.identity.clone();
    world.log_in(X, &identity);
    let mut head = world.head().1;
    for number in 3..=5 {
        let add = add_entry(&identity, &keys(), number, head);
        head = Entry::decode(&add).unwrap().hash();
        let outcome = world.append_bytes(X, add);
        let expected = if number < 5 {
            stored(0)
        } else {
            refused(ErrorCode::RateLimited, Value::Uint(86_400_000))
        };
        assert_eq!(outcome, expected, "{number}");
    }
}

/// A relay that restarts, or reads other databases' lists meanwhile, still knows since when a
/// removal with a low cut-off is tried.
#[test]
fn a_restart_does_not_start_the_wait_of_a_low_cutoff_again() {
    let mut world = World::new();
    let (a, b) = (world.a.clone(), world.b.clone());
    world.store_batches(B, &b, 3);
    let head = world.head().1;
    assert_eq!(world.put_snapshot(A, vec![head], 2), Body::Ok);
    let low = world.removal(&a, &b, (3, head), 1);
    for _ in 0..5 {
        assert_eq!(world.append(A, &low), too_low());
        world.now += 2 * MINUTE;
        world.restart();
        world.log_in(A, &a);
    }
    assert_eq!(world.append(A, &low), stored(0));
}

/// One refusal long ago is not 10 minutes of trying: days later the relay still refuses the
/// removal first, so that the device fetches what it lacks. A note ends with the change it is of.
#[test]
fn an_old_refusal_does_not_count_as_trying() {
    let mut world = World::new();
    let (a, b) = (world.a.clone(), world.b.clone());
    world.store_batches(B, &b, 3);
    let head = world.head().1;
    assert_eq!(world.put_snapshot(A, vec![head], 2), Body::Ok);
    let signer = a.public_keys().fingerprint();
    let noted = |world: &World| world.relay.store().low_cutoff(&SYNC_ID, &signer).unwrap();
    let low = world.removal(&a, &b, (3, head), 1);
    let mut tries = 0;
    while world.append(A, &low) == too_low() {
        assert!(noted(&world).is_some());
        tries += 1;
        assert!(tries < 10, "tried once a few days, it is taken in the end");
        world.now += 3 * 24 * 60 * MINUTE;
        world.restart();
        world.log_in(A, &a);
    }
    assert!(tries > 3, "{tries}");
    assert_eq!(noted(&world), None);
}

/// A cut-off below the frontier of the relay's snapshot is refused, unless the device removed
/// made that snapshot.
#[test]
fn a_cutoff_below_the_snapshot_is_refused_but_for_the_removed_devices_own() {
    for (maker, first) in [(A, too_low()), (B, stored(0))] {
        let mut world = World::new();
        let (a, b) = (world.a.clone(), world.b.clone());
        world.store_batches(B, &b, 3);
        let head = world.head().1;
        assert_eq!(world.put_snapshot(maker, vec![head], 2), Body::Ok);
        let low = world.removal(&a, &b, (3, head), 1);
        assert_eq!(world.append(A, &low), first, "made by {maker}");
        if maker == A {
            let high = world.removal(&a, &b, (3, head), 2);
            assert_eq!(world.append(A, &high), stored(0));
        }
    }
}

/// A thief can put a batch no device can read under a snapshot. Its removal is taken once the
/// signer has tried for ten minutes; an entry somebody else sends in its name counts for
/// nothing.
#[test]
fn a_low_cutoff_is_taken_after_ten_minutes_of_trying() {
    let mut world = World::new();
    let (a, b) = (world.a.clone(), world.b.clone());
    world.store_batches(B, &b, 3);
    let head = world.head().1;
    assert_eq!(world.put_snapshot(A, vec![head], 2), Body::Ok);
    let low = world.removal(&a, &b, (3, head), 1);
    let bs_own = world.removal(&b, &b, (3, head), 1);
    // A's entry sent by B starts no wait.
    assert_eq!(world.append(B, &low), too_low());
    world.now += 10 * MINUTE;
    assert_eq!(world.append(A, &low), too_low());
    // What B tries meanwhile does not start A's wait again.
    assert_eq!(world.append(B, &bs_own), too_low());
    for _ in 0..4 {
        world.now += 2 * MINUTE;
        assert_eq!(world.append(A, &low), too_low());
    }
    world.now += 2 * MINUTE - 1;
    assert_eq!(world.append(A, &low), too_low());
    world.now += 1;
    assert_eq!(world.append(A, &low), stored(0));
    let current = world.relay.store().snapshot(&SYNC_ID).unwrap();
    assert_eq!(current, None, "it lies above the cut-off");
}

/// A snapshot made before a removal, or above its cut-off, is refused.
#[test]
fn a_snapshot_that_saw_no_removal_or_lies_above_a_cutoff_is_refused() {
    let mut world = World::new();
    let b = world.b.clone();
    world.store_batches(B, &b, 3);
    let head = world.head().1;
    let leave = world.removal(&b, &b, (3, head), 1);
    assert_eq!(world.append(B, &leave), stored(0));
    assert_eq!(
        world.put_snapshot(A, vec![head], 1),
        error(ErrorCode::ListChanged)
    );
    assert_eq!(
        world.put_snapshot(A, vec![leave.hash()], 2),
        Body::Error {
            code: ErrorCode::BeyondCutoff.code(),
            value: Value::Uint(1),
        }
    );
    // An entry that adds a device since does not hold it back.
    let a = world.a.clone();
    let add = add_entry(&a, &keys(), 4, leave.hash());
    assert_eq!(world.append_bytes(A, add), stored(0));
    assert_eq!(world.put_snapshot(A, vec![leave.hash()], 1), Body::Ok);
}
