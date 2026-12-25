//! A database whose quota is used up (`spec/sync.md` sections 6.7 and 10.3): the changes that end
//! it still fit, the relay makes room with what a removed device left that nobody can need, and it
//! keeps what a later reset could still ask for.

mod common;

use std::collections::BTreeMap;

use cairndb_crypto::{Key, PrivateKeys, make_grant};
use cairndb_relay::{BlobUpload, RelayStore, Settings};
use cairndb_sync::Compression;
use cairndb_sync::device_list::{Body as EntryBody, Entry, EpochStart, Kind, LastBatch, device_id};
use cairndb_sync::protocol::{Body, ErrorCode, Outcome, Value};
use cairndb_sync::snapshot::{ContentForm, HeaderBody, SnapshotHeader};
use common::*;
use sha2::{Digest, Sha256};

/// The quota of these databases.
const QUOTA: u64 = 40_000;
/// What grants and snapshot headers may use beyond a quota (section 14).
const RESERVE: u64 = 1 << 20;

const SNAPSHOT: &[u8] = b"\x01 snapshot content";

fn settings() -> Settings {
    Settings {
        quota_bytes: Some(QUOTA),
        ..Settings::new(ORIGIN)
    }
}

impl World {
    fn used(&self) -> u64 {
        self.relay.store().used(&SYNC_ID).unwrap()
    }

    fn has_blob(&self, address: &[u8; 32]) -> bool {
        let blob = self.relay.store().blob(&SYNC_ID, address).unwrap();
        blob.is_some()
    }

    /// `connection`'s device uploads the first `sent` bytes of `content`.
    fn upload(
        &mut self,
        connection: u64,
        content: &[u8],
        sent: usize,
        snapshot: bool,
    ) -> Result<[u8; 32], ErrorCode> {
        let token = self.token(connection);
        let address: [u8; 32] = Sha256::digest(content).into();
        let upload = BlobUpload {
            offset: 0,
            size: content.len() as u64,
            bytes: &content[..sent],
            snapshot,
        };
        let now = self.now;
        self.relay
            .put_blob(&token, None, &SYNC_ID, &address, upload, now)
            .map(|_| address)
    }

    /// `connection`'s device uploads an attachment that leaves `left` bytes of the quota.
    fn fill(&mut self, connection: u64, left: u64) -> [u8; 32] {
        let size = usize::try_from(QUOTA - self.used() - left).unwrap();
        let content = vec![0xee; size];
        self.upload(connection, &content, size, false).unwrap()
    }

    fn put_batches(&mut self, connection: u64, batches: Vec<Vec<u8>>) -> Vec<Outcome> {
        let sync_id = SYNC_ID;
        let reply = self.request(connection, Body::PutBatches { sync_id, batches });
        let Body::Results { results } = reply else {
            panic!("{reply:?}");
        };
        results
    }

    /// B's device id, with batches 1 to `count` of it stored.
    fn b_stores(&mut self, count: u64) -> [u8; 16] {
        let b_id = device_id(&SYNC_ID, &self.b.public_keys().fingerprint());
        let batches = (1..=count).map(|n| batch(b_id, n, 1, 0)).collect();
        let results = self.put_batches(B, batches);
        assert!(results.iter().all(|r| r.code == 0), "{results:?}");
        b_id
    }

    /// A writes its batch `number`.
    fn a_writes(&mut self, number: u64) -> Outcome {
        let a_id = device_id(&SYNC_ID, &self.a.public_keys().fingerprint());
        let results = self.put_batches(A, vec![batch(a_id, number, 1, 0)]);
        results[0].clone()
    }

    fn head(&self, id: &[u8; 16]) -> u64 {
        self.relay.store().batch_heads(&SYNC_ID).unwrap()[id]
    }

    /// `kind`'s entry after the one that added B, signed by `signer`, with grants of epoch 2 to A.
    fn change(
        &mut self,
        connection: u64,
        kind: Kind,
        signer: &PrivateKeys,
        grants: usize,
    ) -> Vec<Outcome> {
        let body = EntryBody {
            sync_id: SYNC_ID,
            number: 3,
            parents: vec![Entry::decode(&self.add_b).unwrap().hash()],
            signer: signer.public_keys().fingerprint(),
            kind,
        };
        let entries = vec![Entry::sign(body, signer, &SEEDED).unwrap().encode()];
        let grants = (0..grants).map(|_| grant(signer, &self.a, 2)).collect();
        self.append(connection, entries, grants)
    }

    fn append(
        &mut self,
        connection: u64,
        entries: Vec<Vec<u8>>,
        grants: Vec<Vec<u8>>,
    ) -> Vec<Outcome> {
        let body = Body::AppendEntries {
            sync_id: SYNC_ID,
            entries,
            grants,
        };
        let reply = self.request(connection, body);
        let Body::Results { results } = reply else {
            panic!("{reply:?}");
        };
        results
    }

    fn cutoffs(&self, number: u64) -> BTreeMap<[u8; 16], LastBatch> {
        let b_id = device_id(&SYNC_ID, &self.b.public_keys().fingerprint());
        let hash = (number > 0).then_some([1; 32]);
        BTreeMap::from([(b_id, LastBatch { number, hash })])
    }

    /// A removes B, with its cut-off at `number`.
    fn remove_b(&mut self, number: u64) {
        let a = self.a.clone();
        let kind = Kind::RemoveDevice {
            device: self.b.public_keys().fingerprint(),
            cutoffs: self.cutoffs(number),
            epoch: Some(self.epoch_2(&a)),
        };
        assert_eq!(self.change(A, kind, &a, 1), [stored(0), stored(0)]);
    }

    /// The identity resets the list to A alone, with B's cut-off at `number`.
    fn reset_to_a(&mut self, number: u64) {
        let identity = self.identity.clone();
        self.log_in(X, &identity);
        let kind = Kind::Reset {
            keep: vec![self.a.public_keys().fingerprint()],
            cutoffs: self.cutoffs(number),
            epoch: self.epoch_2(&identity),
        };
        assert_eq!(self.change(X, kind, &identity, 1), [stored(0), stored(0)]);
    }

    fn epoch_2(&self, signer: &PrivateKeys) -> EpochStart {
        EpochStart {
            epoch: 2,
            key_check: [0; 32],
            identity_grant: grant(signer, &self.identity, 2),
        }
    }

    /// `signer`'s header of a snapshot of `content` that covers batch 1 of A.
    fn header(&self, signer: &PrivateKeys, content: &[u8], heads: Vec<[u8; 32]>) -> Vec<u8> {
        let a_id = device_id(&SYNC_ID, &self.a.public_keys().fingerprint());
        let size = content.len() as u64;
        let body = HeaderBody {
            sync_id: SYNC_ID,
            snapshot_id: [content[0]; 16],
            previous: None,
            heads,
            frontier: BTreeMap::from([(a_id, (1, [0; 32]))]),
            epoch: 1,
            address: Sha256::digest(content).into(),
            size,
            content: ContentForm {
                compression: Compression::PLAIN,
                size,
            },
            signer: signer.public_keys().fingerprint(),
        };
        let header = SnapshotHeader::sign(body, signer, &SEEDED).unwrap();
        header.encode()
    }

    fn put_snapshot(&mut self, connection: u64, header: Vec<u8>) -> Body {
        let sync_id = SYNC_ID;
        self.request(connection, Body::PutSnapshot { sync_id, header })
    }

    fn list_heads(&mut self) -> Vec<[u8; 32]> {
        let sync_ids = vec![SYNC_ID];
        let Body::Heads { databases } = self.request(A, Body::GetHeads { sync_ids }) else {
            panic!("heads");
        };
        databases[0].entry_heads.clone()
    }
}

/// A grant of `epoch`'s key by `signer`.
fn grant(signer: &PrivateKeys, to: &PrivateKeys, epoch: u32) -> Vec<u8> {
    let key = Key::from_bytes([2; 32]);
    make_grant(&SYNC_ID, epoch, &key, to.public_keys(), signer, &SEEDED).unwrap()
}

fn quota_exceeded() -> Outcome {
    refused(ErrorCode::QuotaExceeded, Value::Null)
}

/// B fills the quota. A can still remove it, with the grants of the new epoch, and make a snapshot.
#[test]
fn a_removal_its_grants_and_a_snapshot_header_fit_on_a_full_quota() {
    let mut world = World::with(settings());
    assert_eq!(world.a_writes(1), stored(0));
    world.upload(A, SNAPSHOT, SNAPSHOT.len(), true).unwrap();
    world.fill(B, 0);
    assert_eq!(world.a_writes(2), quota_exceeded());
    world.remove_b(0);
    let heads = world.list_heads();
    let header = world.header(&world.a, SNAPSHOT, heads);
    assert_eq!(world.put_snapshot(A, header), Body::Ok);
    assert_eq!(
        world.a_writes(2),
        quota_exceeded(),
        "the reserve is not for batches"
    );
    assert_eq!(
        world.upload(A, b"x", 1, false),
        Err(ErrorCode::QuotaExceeded),
        "nor for blobs"
    );
}

/// The reserve is a fixed amount: with it used up, grants and headers are refused too.
#[test]
fn the_reserve_ends() {
    let mut world = World::with(settings());
    assert_eq!(world.a_writes(1), stored(0));
    world.upload(A, SNAPSHOT, SNAPSHOT.len(), true).unwrap();
    // Straight into the store: as many bytes of grants as are left but 100.
    let mut store = world.relay.store().clone();
    let filler = vec![0; usize::try_from(QUOTA + RESERVE - 100 - world.used()).unwrap()];
    let b = world.b.public_keys().fingerprint();
    store.put_grant(&SYNC_ID, &b, 1, &filler).unwrap();
    world.restart_on(store, settings());
    let more = grant(&world.a, &world.b, 1);
    assert_eq!(world.append(A, Vec::new(), vec![more]), [quota_exceeded()]);
    let heads = world.list_heads();
    let header = world.header(&world.a, SNAPSHOT, heads);
    assert_eq!(
        world.put_snapshot(A, header),
        error(ErrorCode::QuotaExceeded)
    );
    assert!(world.used() <= QUOTA + RESERVE);
}

/// After a reset with the recovery words, what B stored above its cut-off can never count again:
/// it goes as soon as the quota is needed, and not before.
#[test]
fn a_reset_frees_what_the_removed_device_stored_above_its_cutoff() {
    // By a batch, a blob, a grant and a snapshot header.
    for needed_by in 0..4 {
        let mut world = World::with(settings());
        assert_eq!(world.a_writes(1), stored(0));
        world.upload(A, SNAPSHOT, SNAPSHOT.len(), true).unwrap();
        let count = (QUOTA - world.used()) / 253;
        let b_id = world.b_stores(count.min(100));
        world.reset_to_a(3);
        let b_id_head = world.head(&b_id);
        assert_eq!(b_id_head, count.min(100), "nothing needed the room yet");
        let left = QUOTA.saturating_sub(world.used());
        if left > 0 {
            world.fill(A, 0);
        }
        assert_eq!(world.head(&b_id), b_id_head);
        match needed_by {
            0 => assert_eq!(world.a_writes(2), stored(0)),
            1 => assert!(world.upload(A, b"attachment", 10, false).is_ok()),
            2 => {
                let more = grant(&world.a, &world.a, 1);
                assert_eq!(world.append(A, Vec::new(), vec![more]), [stored(0)]);
            }
            _ => {
                let heads = world.list_heads();
                let header = world.header(&world.a, SNAPSHOT, heads);
                assert_eq!(world.put_snapshot(A, header), Body::Ok);
            }
        }
        assert_eq!(world.head(&b_id), 3, "{needed_by}: what counts stays");
        assert!(world.used() <= QUOTA);
    }
}

/// A device's removal of B may be a thief's, and a reset may yet bring back what it cut off: that
/// stays, however full the quota is.
#[test]
fn what_a_reset_could_bring_back_stays_on_a_full_quota() {
    let mut world = World::with(settings());
    let b_id = world.b_stores(9);
    world.fill(A, 0);
    world.remove_b(4);
    assert_eq!(world.a_writes(1), quota_exceeded());
    assert_eq!(
        world.upload(A, b"x", 1, false),
        Err(ErrorCode::QuotaExceeded)
    );
    let more = grant(&world.a, &world.a, 1);
    assert_eq!(world.append(A, Vec::new(), vec![more]), [stored(0)]);
    assert_eq!(world.head(&b_id), 9);
}

/// A device that leaves cuts itself off, and a reset may still name a later batch of it.
#[test]
fn what_a_device_that_left_had_stored_stays_on_a_full_quota() {
    let mut world = World::with(settings());
    let b_id = world.b_stores(9);
    let b = world.b.clone();
    let kind = Kind::RemoveDevice {
        device: b.public_keys().fingerprint(),
        cutoffs: world.cutoffs(4),
        epoch: None,
    };
    assert_eq!(world.change(B, kind, &b, 0), [stored(0)]);
    world.fill(A, 0);
    assert_eq!(world.a_writes(1), quota_exceeded());
    assert_eq!(world.head(&b_id), 9);
}

/// The relay cannot see which files the records show, so it deletes no blob of a removed device to
/// make room: the others can still download its attachments, after a removal and after a reset.
#[test]
fn a_removed_devices_files_can_still_be_downloaded_on_a_full_quota() {
    for by_reset in [false, true] {
        let mut world = World::with(settings());
        let content = [1; 3_000];
        let attachment = world.upload(B, &content, 3_000, false).unwrap();
        // Uploaded as snapshot content that no header names: only B's word says what it is.
        let unnamed = world.upload(B, &[2; 3_000], 3_000, true).unwrap();
        let unfinished = world.upload(B, &[3; 3_000], 10, false).unwrap();
        if by_reset {
            world.reset_to_a(0);
        } else {
            world.remove_b(0);
        }
        world.fill(A, 0);
        assert_eq!(world.a_writes(1), quota_exceeded());
        assert_eq!(
            world.upload(A, b"x", 1, false),
            Err(ErrorCode::QuotaExceeded)
        );
        let (token, now) = (world.token(A), world.now);
        let whole = (0, None);
        let read = world
            .relay
            .get_blob(&token, None, &SYNC_ID, &attachment, whole, now);
        assert_eq!(read, Ok((content.to_vec(), 3_000)));
        assert!(world.has_blob(&unnamed) && world.has_blob(&unfinished));
    }
}
