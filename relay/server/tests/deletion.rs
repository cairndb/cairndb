//! The relay's deletion pass (`spec/sync.md` sections 6.7, 8.4 and 10.3): batches a snapshot
//! covers and snapshots no longer current go after the grace period, a removed device's
//! batches above its cut-off after 90 days, attachment content a current device asked to
//! delete after its grace period, and blobs left unfinished after their lifetime.

mod common;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};

use cairndb_crypto::{Key, PrivateKeys, make_grant};
use cairndb_relay::{BlobUpload, Deleted, MemoryStore, Relay, RelayStore, Settings};
use cairndb_sync::Compression;
use cairndb_sync::device_list::{Body as EntryBody, Entry, EpochStart, Kind, LastBatch, device_id};
use cairndb_sync::protocol::{Body, ErrorCode, Value};
use cairndb_sync::snapshot::{ContentForm, HeaderBody, SnapshotHeader};
use common::*;
use sha2::{Digest, Sha256};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

impl World {
    /// Moves time to `now`, ticking the relay every 12 hours as a running relay's clock moves:
    /// a jump of more than a day holds the deletion pass back.
    fn tick_until(&mut self, now: u64) {
        while self.now.saturating_add(12 * HOUR) < now {
            self.now += 12 * HOUR;
            self.relay.tick(self.now);
        }
        self.now = now;
        self.relay.tick(now);
    }

    /// Moves time to `now` as [`World::tick_until`] does, which closes the connections gone
    /// silent; then opens A's and B's again and logs them in.
    fn wait_until(&mut self, now: u64) {
        self.tick_until(now);
        self.reconnect(&[A, B]);
    }

    /// Opens `connections` again, of A and B, and logs them in.
    fn reconnect(&mut self, connections: &[u64]) {
        let now = self.now;
        for &connection in connections {
            let last = u8::try_from(connection).unwrap();
            self.relay.close(connection, now);
            let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, last));
            self.relay
                .connect(connection, address, None, now, &SEEDED)
                .unwrap();
            let keys = if connection == A {
                self.a.clone()
            } else {
                self.b.clone()
            };
            self.log_in(connection, &keys);
        }
    }

    /// The identity logs in as connection X.
    fn connect_identity(&mut self) {
        let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));
        self.relay
            .connect(X, address, None, self.now, &SEEDED)
            .unwrap();
        self.log_in(X, &self.identity.clone());
    }

    /// `connection`'s device uploads `content`, as snapshot content or not; returns its
    /// address.
    fn upload(&mut self, connection: u64, content: &[u8], snapshot: bool) -> [u8; 32] {
        let token = self.token(connection);
        let address: [u8; 32] = Sha256::digest(content).into();
        let upload = BlobUpload {
            offset: 0,
            size: content.len() as u64,
            bytes: content,
            snapshot,
        };
        let now = self.now;
        self.relay
            .put_blob(&token, None, &SYNC_ID, &address, upload, now)
            .unwrap();
        address
    }

    /// A uploads `content` as snapshot content and puts a snapshot of it that covers A's
    /// batches up to `through`; returns its id.
    fn put_snapshot(
        &mut self,
        content: &[u8],
        through: u64,
        previous: Option<[u8; 16]>,
    ) -> [u8; 16] {
        self.upload(A, content, true);
        let header = self.snapshot_header(content, through, previous);
        let reply = self.request(
            A,
            Body::PutSnapshot {
                sync_id: SYNC_ID,
                header,
            },
        );
        assert_eq!(reply, Body::Ok);
        [content[0]; 16]
    }

    /// A's header of a snapshot whose blob is `content`, its id the first byte of `content`.
    fn snapshot_header(&self, content: &[u8], through: u64, previous: Option<[u8; 16]>) -> Vec<u8> {
        let a = self.a.public_keys().fingerprint();
        let body = HeaderBody {
            sync_id: SYNC_ID,
            snapshot_id: [content[0]; 16],
            previous,
            heads: vec![Entry::decode(&self.add_b).unwrap().hash()],
            frontier: BTreeMap::from([(device_id(&SYNC_ID, &a), (through, [0; 32]))]),
            epoch: 1,
            address: Sha256::digest(content).into(),
            size: content.len() as u64,
            content: ContentForm {
                compression: Compression::PLAIN,
                size: content.len() as u64,
            },
            signer: a,
        };
        SnapshotHeader::sign(body, &self.a, &SEEDED)
            .unwrap()
            .encode()
    }

    /// The highest batch the relay holds for `id`.
    fn head(&self, id: &[u8; 16]) -> u64 {
        self.relay.store().batch_heads(&SYNC_ID).unwrap()[id]
    }

    /// Appends `entry`, signed by `keys`, from A.
    fn append(&mut self, entry: EntryBody, keys: &PrivateKeys) {
        self.append_from(A, entry, keys);
    }

    fn append_from(&mut self, connection: u64, entry: EntryBody, keys: &PrivateKeys) {
        let entry = Entry::sign(entry, keys, &SEEDED).unwrap().encode();
        let reply = self.request(
            connection,
            Body::AppendEntries {
                sync_id: SYNC_ID,
                entries: vec![entry],
                grants: Vec::new(),
            },
        );
        let stored = Body::Results {
            results: vec![stored(0)],
        };
        assert_eq!(reply, stored);
    }

    /// `fetchBatches` from A with `since`: the batches' numbers, or the error.
    fn fetch(&mut self, since: BTreeMap<[u8; 16], u64>) -> Result<Vec<u64>, Body> {
        match self.request(
            A,
            Body::FetchBatches {
                sync_id: SYNC_ID,
                since,
                max_bytes: 1 << 20,
            },
        ) {
            Body::Batches { batches, .. } => Ok(batches
                .iter()
                .map(|b| cairndb_sync::batch::Header::read(b).unwrap().number)
                .collect()),
            other => Err(other),
        }
    }
}

#[test]
fn covered_batches_and_old_snapshots_go_after_the_grace_period() {
    // A grace period other than the default, as an operator sets it.
    let grace = 3 * DAY;
    let mut world = World::with(Settings {
        snapshot_grace: grace,
        ..Settings::new(ORIGIN)
    });
    let a_id = device_id(&SYNC_ID, &world.a.public_keys().fingerprint());
    let batches = (1..=3).map(|n| batch(a_id, n, 1, 0)).collect();
    let reply = world.request(
        A,
        Body::PutBatches {
            sync_id: SYNC_ID,
            batches,
        },
    );
    assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    let first = world.put_snapshot(b"\x01 first snapshot", 2, None);
    let made = world.now;

    // Kept until the snapshot has been current for the grace period.
    world.wait_until(made + grace - 2 * HOUR);
    assert_eq!(world.fetch(BTreeMap::new()), Ok(vec![1, 2, 3]));
    world.wait_until(made + grace);
    let required = Body::Error {
        code: ErrorCode::SnapshotRequired.code(),
        value: Value::Bytes(first.to_vec()),
    };
    assert_eq!(world.fetch(BTreeMap::new()), Err(required));
    assert_eq!(world.fetch(BTreeMap::from([(a_id, 2)])), Ok(vec![3]));

    // A second snapshot replaces it: the first, and its blob, go a grace period later.
    let first_address: [u8; 32] = Sha256::digest(b"\x01 first snapshot").into();
    world.put_snapshot(b"\x02 second snapshot", 3, Some(first));
    let replaced = world.now;
    world.wait_until(replaced + grace - 2 * HOUR);
    let store = world.relay.store();
    assert_eq!(store.snapshots(&SYNC_ID).unwrap().len(), 2);
    assert!(store.blob(&SYNC_ID, &first_address).unwrap().is_some());
    world.wait_until(replaced + grace);
    let store = world.relay.store();
    assert_eq!(store.snapshots(&SYNC_ID).unwrap().len(), 1);
    assert_eq!(store.blob(&SYNC_ID, &first_address).unwrap(), None);
    assert_eq!(store.batch_heads(&SYNC_ID).unwrap().get(&a_id), None);
    assert_eq!(store.deleted(&SYNC_ID).unwrap()[&a_id], 3);
    // `heads` still gives 3 for A's id, so no device sends those batches again.
    let Body::Heads { databases } = world.request(
        A,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID],
        },
    ) else {
        panic!("heads");
    };
    assert_eq!(databases[0].batch_heads[&a_id], 3);
}

/// B's removal of itself, with the cut-off of its id at `cutoff`, or A's, which starts
/// epoch 2.
fn removal(world: &World, signer: &PrivateKeys, cutoff: u64) -> EntryBody {
    let b = world.b.public_keys().fingerprint();
    let leaving = signer.public_keys().fingerprint() == b;
    let epoch = (!leaving).then(|| epoch_2(world, signer));
    EntryBody {
        sync_id: SYNC_ID,
        number: 3,
        parents: vec![Entry::decode(&world.add_b).unwrap().hash()],
        signer: signer.public_keys().fingerprint(),
        kind: Kind::RemoveDevice {
            device: b,
            cutoffs: BTreeMap::from([(
                device_id(&SYNC_ID, &b),
                LastBatch {
                    number: cutoff,
                    hash: Some([u8::try_from(cutoff).unwrap(); 32]),
                },
            )]),
            epoch,
        },
    }
}

/// A reset after `parent` that keeps A alone, with the cut-off of B's id at `cutoff`.
fn reset(world: &World, parent: [u8; 32], cutoff: u64) -> EntryBody {
    let Kind::RemoveDevice { cutoffs, .. } = removal(world, &world.b, cutoff).kind else {
        unreachable!("a removal");
    };
    EntryBody {
        sync_id: SYNC_ID,
        number: 4,
        parents: vec![parent],
        signer: world.identity.public_keys().fingerprint(),
        kind: Kind::Reset {
            keep: vec![world.a.public_keys().fingerprint()],
            cutoffs,
            epoch: epoch_2(world, &world.identity),
        },
    }
}

/// The start of epoch 2 by `signer`.
fn epoch_2(world: &World, signer: &PrivateKeys) -> EpochStart {
    EpochStart {
        epoch: 2,
        key_check: [0; 32],
        identity_grant: make_grant(
            &SYNC_ID,
            2,
            &Key::from_bytes([2; 32]),
            world.identity.public_keys(),
            signer,
            &SEEDED,
        )
        .unwrap(),
    }
}

/// B stores batches 1 to `count`.
fn b_stores(world: &mut World, count: u64) -> [u8; 16] {
    let b_id = device_id(&SYNC_ID, &world.b.public_keys().fingerprint());
    let batches = (1..=count).map(|n| batch(b_id, n, 1, 0)).collect();
    let reply = world.request(
        B,
        Body::PutBatches {
            sync_id: SYNC_ID,
            batches,
        },
    );
    assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    b_id
}

#[test]
fn a_removed_devices_batches_above_its_cutoff_go_after_90_days() {
    let mut world = World::new();
    let b_id = b_stores(&mut world, 3);
    // B leaves, its cut-off at batch 1: batches 2 and 3 stay for 90 days.
    let b = world.b.clone();
    world.append(removal(&world, &b, 1), &b);
    let removed = world.now;
    world.tick_until(removed + 90 * DAY - 2 * HOUR);
    assert_eq!(world.head(&b_id), 3);
    world.tick_until(removed + 90 * DAY);
    assert_eq!(world.head(&b_id), 1);
    // Batches above a cut-off are not covered by a snapshot: no number is noted as deleted.
    assert!(world.relay.store().deleted(&SYNC_ID).unwrap().is_empty());
}

#[test]
fn a_cutoff_moved_later_counts_its_90_days_from_the_move() {
    let mut world = World::new();
    let b_id = b_stores(&mut world, 4);
    let b = world.b.clone();
    world.append(removal(&world, &b, 2), &b);
    let removed = world.now;
    // On day 80, a reset names 1 as the cut-off.
    world.tick_until(removed + 80 * DAY);
    world.connect_identity();
    let head = Entry::sign(removal(&world, &b, 2), &b, &SEEDED)
        .unwrap()
        .hash();
    world.append_from(X, reset(&world, head, 1), &world.identity.clone());
    let moved = world.now;
    world.tick_until(removed + 90 * DAY);
    assert_eq!(world.head(&b_id), 4, "the cut-off moved 10 days ago");
    // The relay restarts on the same store: the time of the move is read from the entries.
    let store = world.relay.store().clone();
    world.relay = Relay::new(Settings::new(ORIGIN), store);
    world.tick_until(moved + 90 * DAY - 2 * HOUR);
    assert_eq!(world.head(&b_id), 4);
    world.tick_until(moved + 90 * DAY);
    assert_eq!(world.head(&b_id), 1);
}

#[test]
fn a_snapshot_never_names_an_attachment() {
    let grace = 3 * DAY;
    let settings = Settings {
        snapshot_grace: grace,
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings.clone());
    let a_id = device_id(&SYNC_ID, &world.a.public_keys().fingerprint());
    let reply = world.request(
        A,
        Body::PutBatches {
            sync_id: SYNC_ID,
            batches: vec![batch(a_id, 1, 1, 0)],
        },
    );
    assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    // B's attachment: a header that names it is refused.
    let attachment = b"\x05 an attachment";
    let address = world.upload(B, attachment, false);
    let header = world.snapshot_header(attachment, 1, None);
    let reply = world.request(
        A,
        Body::PutSnapshot {
            sync_id: SYNC_ID,
            header: header.clone(),
        },
    );
    assert_eq!(reply, error(ErrorCode::BlobNotFound));

    // A store that holds such a header from before (written here straight into the store):
    // once it is replaced, the deletion pass drops the header but not the attachment.
    let mut store: MemoryStore = world.relay.store().clone();
    store
        .set_snapshot(&SYNC_ID, Some(&header), world.now)
        .unwrap();
    world.relay = Relay::new(settings, store);
    world.wait_until(world.now + HOUR);
    world.put_snapshot(b"\x06 a snapshot", 1, Some([5; 16]));
    let replaced = world.now;
    world.wait_until(replaced + grace);
    let store = world.relay.store();
    assert_eq!(store.snapshots(&SYNC_ID).unwrap().len(), 1);
    assert!(store.blob(&SYNC_ID, &address).unwrap().is_some());
}

#[test]
fn an_unfinished_blob_goes_after_its_lifetime() {
    let lifetime = 2 * DAY;
    let settings = Settings {
        unfinished_blob_lifetime: lifetime,
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings.clone());
    let token = world.token(A);
    let content = b"0123456789".to_vec();
    let address: [u8; 32] = Sha256::digest(&content).into();
    let part = BlobUpload {
        offset: 0,
        size: 10,
        bytes: &content[..4],
        snapshot: false,
    };
    let started = world.now;
    world
        .relay
        .put_blob(&token, None, &SYNC_ID, &address, part, started)
        .unwrap();
    let whole = b"whole".to_vec();
    let whole_address: [u8; 32] = Sha256::digest(&whole).into();
    let upload = BlobUpload {
        offset: 0,
        size: whole.len() as u64,
        bytes: &whole,
        snapshot: false,
    };
    world
        .relay
        .put_blob(&token, None, &SYNC_ID, &whole_address, upload, started)
        .unwrap();
    let blob = |world: &World, address| world.relay.store().blob(&SYNC_ID, address).unwrap();
    world.tick_until(started + lifetime - 2 * HOUR);
    assert!(blob(&world, &address).is_some());
    assert_eq!(world.relay.take_held_deletions(), None);
    // The clock jumps three days and stays there: nothing is deleted, and each hour the relay
    // says so.
    world.now += 3 * DAY;
    world.relay.tick(world.now);
    assert!(world.relay.take_held_deletions().is_some());
    world.tick_until(world.now + HOUR);
    assert!(blob(&world, &address).is_some(), "the pass is held back");
    assert!(world.relay.take_held_deletions().is_some());
    // Started again with the clock accepted, the relay deletes.
    let store = world.relay.store().clone();
    let accept = Settings {
        accept_clock: true,
        ..settings
    };
    world.relay = Relay::new(accept, store);
    world.relay.tick(world.now);
    assert_eq!(world.relay.take_held_deletions(), None);
    assert_eq!(blob(&world, &address), None);
    assert!(blob(&world, &whole_address).is_some(), "a whole blob stays");
}

#[test]
fn covered_batches_go_in_parts_each_noted_as_deleted() {
    let grace = 3 * DAY;
    let mut world = World::with(Settings {
        snapshot_grace: grace,
        deletion_batches: 2,
        ..Settings::new(ORIGIN)
    });
    let a_id = device_id(&SYNC_ID, &world.a.public_keys().fingerprint());
    let batches = (1..=5).map(|n| batch(a_id, n, 1, 0)).collect();
    let reply = world.request(
        A,
        Body::PutBatches {
            sync_id: SYNC_ID,
            batches,
        },
    );
    assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    let snapshot = world.put_snapshot(b"\x01 a snapshot", 4, None);
    let made = world.now;

    // The first pass deletes batches 1 and 2 only, and notes 2 as deleted: a device that
    // asks from the start is sent to the snapshot, not given batch 3 onward.
    world.wait_until(made + grace);
    assert_eq!(world.relay.store().deleted(&SYNC_ID).unwrap()[&a_id], 2);
    let required = Body::Error {
        code: ErrorCode::SnapshotRequired.code(),
        value: Value::Bytes(snapshot.to_vec()),
    };
    assert_eq!(world.fetch(BTreeMap::new()), Err(required));
    assert_eq!(world.fetch(BTreeMap::from([(a_id, 2)])), Ok(vec![3, 4, 5]));

    // The next tick goes on.
    world.wait_until(world.now + MINUTE);
    assert_eq!(world.relay.store().deleted(&SYNC_ID).unwrap()[&a_id], 4);
    assert_eq!(world.fetch(BTreeMap::from([(a_id, 4)])), Ok(vec![5]));
}

/// With no snapshot current, the relay still gives the last one, of `content`, two grace periods
/// later.
fn assert_last_snapshot_stays(world: &mut World, content: &[u8]) {
    world.tick_until(world.now + 2 * Settings::new(ORIGIN).snapshot_grace);
    world.reconnect(&[A]);
    let store = world.relay.store();
    assert_eq!(store.snapshot(&SYNC_ID).unwrap(), None);
    assert_eq!(store.snapshots(&SYNC_ID).unwrap().len(), 1);
    let last = world.request(A, Body::FetchSnapshot { sync_id: SYNC_ID });
    assert!(matches!(
        last,
        Body::Snapshot {
            header: Some(_),
            ..
        }
    ));
    assert!(world.holds(&Sha256::digest(content).into()));
}

/// B's snapshot goes with B, so the relay has none, and has deleted what it covered. One that
/// covers less is refused, or the devices that lack the rest could go on from no snapshot; a
/// removed device's batches count up to its cut-off only, as nothing after it is taken in.
#[test]
fn a_snapshot_below_what_was_deleted_is_refused() {
    let mut world = World::new();
    let a_id = device_id(&SYNC_ID, &world.a.public_keys().fingerprint());
    let b_id = device_id(&SYNC_ID, &world.b.public_keys().fingerprint());
    for (from, id, count) in [(A, a_id, 3), (B, b_id, 5)] {
        let batches = (1..=count).map(|n| batch(id, n, 1, 0)).collect();
        let body = Body::PutBatches {
            sync_id: SYNC_ID,
            batches,
        };
        let reply = world.request(from, body);
        assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    }
    let head = Cell::new(Entry::decode(&world.add_b).unwrap().hash());
    let put = |world: &mut World, signer: u64, content: &[u8], a_through: u64, b_through: u64| {
        world.upload(signer, content, true);
        let keys = if signer == A { &world.a } else { &world.b }.clone();
        let mut body = HeaderBody {
            sync_id: SYNC_ID,
            snapshot_id: [content[0]; 16],
            previous: None,
            heads: vec![head.get()],
            frontier: BTreeMap::from([(a_id, (a_through, [0; 32]))]),
            epoch: 1,
            address: Sha256::digest(content).into(),
            size: content.len() as u64,
            content: ContentForm {
                compression: Compression::PLAIN,
                size: content.len() as u64,
            },
            signer: keys.public_keys().fingerprint(),
        };
        if b_through > 0 {
            body.frontier.insert(b_id, (b_through, [0; 32]));
        }
        let header = SnapshotHeader::sign(body, &keys, &SEEDED).unwrap().encode();
        let body = Body::PutSnapshot {
            sync_id: SYNC_ID,
            header,
        };
        world.request(signer, body)
    };
    assert_eq!(put(&mut world, B, b"\x01 by B", 2, 5), Body::Ok);
    world.wait_until(world.now + Settings::new(ORIGIN).snapshot_grace + HOUR);
    let deleted = world.relay.store().deleted(&SYNC_ID).unwrap();
    assert_eq!(deleted, BTreeMap::from([(a_id, 2), (b_id, 5)]));

    // A removes B, of whose batches it holds 3: taken once A has tried for ten minutes.
    let keys = world.a.clone();
    let entry = Entry::sign(removal(&world, &keys, 3), &keys, &SEEDED).unwrap();
    let body = Body::AppendEntries {
        sync_id: SYNC_ID,
        entries: vec![entry.encode()],
        grants: Vec::new(),
    };
    for minute in (0..=10).step_by(2) {
        let result = if minute < 10 {
            refused(ErrorCode::CutoffTooLow, Value::Null)
        } else {
            stored(0)
        };
        let results = vec![result];
        assert_eq!(world.request(A, body.clone()), Body::Results { results });
        world.now += 2 * MINUTE;
    }
    head.set(entry.hash());
    let none = |code: ErrorCode| Body::Error {
        code: code.code(),
        value: Value::Null,
    };
    // No snapshot is current, but the last one is all that is left of what it covers: a device
    // that recovers is told of it, however long after.
    let required = Err(Body::Error {
        code: ErrorCode::SnapshotRequired.code(),
        value: Value::Bytes(vec![1; 16]),
    });
    assert_last_snapshot_stays(&mut world, b"\x01 by B");
    assert_eq!(
        world.fetch(BTreeMap::from([(a_id, 1), (b_id, 3)])),
        required
    );
    assert_eq!(
        world.fetch(BTreeMap::from([(a_id, 2), (b_id, 2)])),
        required
    );
    let since = BTreeMap::from([(a_id, 2), (b_id, 3)]);
    assert_eq!(world.fetch(since), Ok(vec![3]), "nothing above the cut-off");

    let conflict = none(ErrorCode::SnapshotConflict);
    assert_eq!(put(&mut world, A, b"\x02 below A's", 1, 3), conflict);
    assert_eq!(put(&mut world, A, b"\x03 below B's", 2, 2), conflict);
    assert_eq!(put(&mut world, A, b"\x04 without B", 3, 0), conflict);
    assert_eq!(put(&mut world, A, b"\x05 of all", 2, 3), Body::Ok);
    // Another took its place: it goes as every other does.
    world.tick_until(world.now + Settings::new(ORIGIN).snapshot_grace + HOUR);
    assert_eq!(world.relay.store().snapshots(&SYNC_ID).unwrap().len(), 1);
    assert!(!world.holds(&Sha256::digest(b"\x01 by B").into()));
}

impl World {
    /// `connection`'s device asks to delete the blob at `address`.
    fn delete(&mut self, connection: u64, address: &[u8; 32]) -> Result<Deleted, ErrorCode> {
        let token = self.token(connection);
        let now = self.now;
        self.relay.delete_blob(&token, None, &SYNC_ID, address, now)
    }

    /// Whether the relay holds the blob at `address`.
    fn holds(&self, address: &[u8; 32]) -> bool {
        self.relay
            .store()
            .blob(&SYNC_ID, address)
            .unwrap()
            .is_some()
    }
}

/// A `DELETE` of whole attachment content only marks it (`spec/sync.md` section 4.1): the
/// relay goes on serving it, counts it in the quota, and deletes it after the grace period,
/// counted from the first mark; a `PUT` of a marked address clears every mark on it.
#[test]
fn marked_attachment_content_goes_after_the_grace_period_unless_put_again() {
    let mut world = World::new();
    let first = world.upload(B, b"\x05 a photo", false);
    let second = world.upload(B, b"\x05 another photo", false);
    let used = world.relay.store().used(&SYNC_ID).unwrap();
    assert_eq!(world.delete(A, &first), Ok(Deleted::Marked));
    assert_eq!(world.delete(A, &second), Ok(Deleted::Marked));
    let marked = world.now;
    assert_eq!(world.relay.store().used(&SYNC_ID).unwrap(), used);
    // B marks the first again five days later: the grace counts from A's mark.
    world.wait_until(marked + 5 * DAY);
    assert_eq!(world.delete(B, &first), Ok(Deleted::Marked));
    // B still uses the second: its upload clears the marks.
    world.upload(B, b"\x05 another photo", false);
    world.wait_until(marked + 30 * DAY - 2 * HOUR);
    let token = world.token(A);
    let read = world
        .relay
        .get_blob(&token, None, &SYNC_ID, &first, (0, None), world.now);
    assert!(read.is_ok(), "served while marked: {read:?}");
    world.tick_until(marked + 30 * DAY);
    assert!(!world.holds(&first));
    assert!(world.holds(&second), "a put cleared its marks");
    world.tick_until(marked + 90 * DAY);
    assert!(world.holds(&second));
}

/// A mark falls when the relay stores the removal of the device that made it (4.1): a stolen
/// device removed within the grace period deletes nothing. A current device's mark still
/// counts, from its own time.
#[test]
fn a_removed_devices_marks_fall_with_its_removal() {
    let settings = Settings {
        attachment_grace: 7 * DAY,
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings.clone());
    b_stores(&mut world, 1);
    let kept = world.upload(A, b"\x05 a photo", false);
    let later = world.upload(A, b"\x05 a note", false);
    assert_eq!(world.delete(B, &kept), Ok(Deleted::Marked));
    assert_eq!(world.delete(B, &later), Ok(Deleted::Marked));
    let marked = world.now;
    world.wait_until(marked + DAY);
    assert_eq!(world.delete(A, &later), Ok(Deleted::Marked));
    let a_marked = world.now;
    // B leaves: its marks fall.
    let b = world.b.clone();
    world.append(removal(&world, &b, 1), &b);
    // A relay started again on the same store reads no mark of B's.
    let store = world.relay.store().clone();
    world.relay = Relay::new(settings, store);
    world.tick_until(marked + 7 * DAY);
    assert!(world.holds(&kept));
    assert!(world.holds(&later), "A's mark counts from its own time");
    world.tick_until(a_marked + 7 * DAY);
    assert!(world.holds(&kept));
    assert!(!world.holds(&later));
}

/// Content a stored snapshot header names is never marked, and a grace period below a week is
/// refused.
#[test]
fn snapshot_content_is_not_marked_and_the_grace_is_a_week_at_least() {
    let mut world = World::new();
    let a_id = device_id(&SYNC_ID, &world.a.public_keys().fingerprint());
    let reply = world.request(
        A,
        Body::PutBatches {
            sync_id: SYNC_ID,
            batches: vec![batch(a_id, 1, 1, 0)],
        },
    );
    assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
    world.put_snapshot(b"\x06 a snapshot", 1, None);
    let address: [u8; 32] = Sha256::digest(b"\x06 a snapshot").into();
    assert_eq!(world.delete(A, &address), Err(ErrorCode::Conflict));
    assert_eq!(world.delete(B, &address), Err(ErrorCode::Conflict));
    let short = Settings {
        attachment_grace: 6 * DAY,
        ..Settings::new(ORIGIN)
    };
    assert!(short.check().is_err());
}

/// Marked content due for deletion counts against a sweep's budget: each pass deletes at
/// most that many blobs, and the next goes on at once.
#[test]
fn marked_content_goes_a_budget_at_a_time() {
    let mut world = World::with(Settings {
        attachment_grace: 7 * DAY,
        deletion_batches: 2,
        ..Settings::new(ORIGIN)
    });
    let addresses: Vec<_> = (0..5u8)
        .map(|i| world.upload(B, &[5, i, i, i], false))
        .collect();
    for address in &addresses {
        assert_eq!(world.delete(A, address), Ok(Deleted::Marked));
    }
    let marked = world.now;
    world.now = marked + 7 * DAY;
    world.relay.tick(world.now);
    let held = addresses.iter().filter(|a| world.holds(a)).count();
    assert_eq!(held, 3, "one pass deletes two");
    // A host that waits until there is work comes back at once.
    assert_eq!(world.relay.wakes_at(), Some(world.now));
    for _ in 0..2 {
        world.relay.tick(world.now);
    }
    assert!(addresses.iter().all(|a| !world.holds(a)));
}
