//! The limits that keep one database from growing past its quota or holding up the relay for
//! everyone (`spec/sync.md` sections 8.4, 10.3 and 14): snapshot headers count against the
//! quota, name entries the relay holds and are kept a few at a time; grants are kept up to a
//! limit per recipient and found by their hashes; and a device list read back from the store is
//! not checked for its signatures again.

mod common;

use std::collections::BTreeMap;

use cairndb_crypto::{GRANT_LENGTH, GrantHeader, Key, PrivateKeys, make_grant};
use std::net::{IpAddr, Ipv4Addr};

use cairndb_relay::{BlobUpload, MemoryStore, Relay, RelayStore, Settings};
use cairndb_sync::device_list::{
    Body as EntryBody, DeviceList, Entry, EpochStart, Hash, Kind, LastBatch, device_id,
};
use cairndb_sync::protocol::{Body, ErrorCode, MAX_GRANT_HASHES, Message, Outcome, Value};
use cairndb_sync::snapshot::{ContentForm, HeaderBody, SnapshotHeader};
use cairndb_sync::{Compression, Error};
use common::*;
use sha2::{Digest, Sha256};

/// The most snapshot headers the relay keeps for one database (section 14).
const KEPT_SNAPSHOTS: u32 = 64;

/// The most grants the relay keeps to one recipient of one epoch's key (section 14).
const PER_EPOCH: u32 = 64;

/// What grants and snapshot headers may use beyond the quota (section 14).
const RESERVE: u64 = 1 << 20;

/// The snapshot content every header of these tests names.
const CONTENT: &[u8] = b"snapshot content";

impl World {
    /// A stores batch 1 and uploads [`CONTENT`] as snapshot content.
    fn ready_for_snapshots(&mut self) {
        let a_id = self.a_id();
        let reply = self.request(
            A,
            Body::PutBatches {
                sync_id: SYNC_ID,
                batches: vec![batch(a_id, 1, 1, 0)],
            },
        );
        assert!(matches!(reply, Body::Results { .. }), "{reply:?}");
        self.upload_snapshot(CONTENT);
    }

    /// A uploads `content` as snapshot content.
    fn upload_snapshot(&mut self, content: &[u8]) {
        let token = self.token(A);
        let upload = BlobUpload {
            offset: 0,
            size: content.len() as u64,
            bytes: content,
            snapshot: true,
        };
        let now = self.now;
        let address: [u8; 32] = Sha256::digest(content).into();
        self.relay
            .put_blob(&token, None, &SYNC_ID, &address, upload, now)
            .unwrap();
    }

    fn a_id(&self) -> [u8; 16] {
        device_id(&SYNC_ID, &self.a.public_keys().fingerprint())
    }

    /// A's header of snapshot `id` of [`CONTENT`] after `previous`, its heads the list's head
    /// and `made_up` hashes the relay does not hold.
    fn header(&self, id: u32, previous: Option<[u8; 16]>, made_up: u32) -> Vec<u8> {
        self.header_of(CONTENT, id, previous, made_up)
    }

    /// As [`World::header`], of `content`.
    fn header_of(
        &self,
        content: &[u8],
        id: u32,
        previous: Option<[u8; 16]>,
        made_up: u32,
    ) -> Vec<u8> {
        let mut heads: Vec<Hash> = (0..made_up).map(made_up_hash).collect();
        heads.push(Entry::decode(&self.add_b).unwrap().hash());
        heads.sort_unstable();
        let body = HeaderBody {
            sync_id: SYNC_ID,
            snapshot_id: snapshot_id(id),
            previous,
            heads,
            frontier: BTreeMap::from([(self.a_id(), (1, [0; 32]))]),
            epoch: 1,
            address: Sha256::digest(content).into(),
            size: content.len() as u64,
            content: ContentForm {
                compression: Compression::PLAIN,
                size: content.len() as u64,
            },
            signer: self.a.public_keys().fingerprint(),
        };
        SnapshotHeader::sign(body, &self.a, &SEEDED)
            .unwrap()
            .encode()
    }

    fn put_snapshot(&mut self, header: Vec<u8>) -> Body {
        self.request(
            A,
            Body::PutSnapshot {
                sync_id: SYNC_ID,
                header,
            },
        )
    }
}

fn snapshot_id(id: u32) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..4].copy_from_slice(&id.to_be_bytes());
    bytes
}

/// A hash no entry has: its last byte 1, which no real head here has with the first ones 0.
fn made_up_hash(n: u32) -> Hash {
    let mut hash = [0; 32];
    hash[..4].copy_from_slice(&n.to_be_bytes());
    hash[31] = 1;
    hash
}

#[test]
fn snapshot_headers_count_against_the_quota() {
    let quota = 30_000;
    let settings = Settings {
        quota_bytes: Some(quota),
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings.clone());
    world.ready_for_snapshots();
    // Grants use as much as headers may use beyond the quota, put straight into the store.
    let mut store = world.relay.store().clone();
    let recipient = world.a.public_keys().fingerprint();
    let filler = vec![0; usize::try_from(RESERVE).unwrap()];
    store.put_grant(&SYNC_ID, &recipient, 1, &filler).unwrap();
    world.restart_on(store, settings);
    let mut previous = None;
    let mut accepted = 0;
    let refusal = loop {
        let header = world.header(accepted, previous, 0);
        match world.put_snapshot(header) {
            Body::Ok => {
                previous = Some(snapshot_id(accepted));
                accepted += 1;
            }
            other => break other,
        }
        assert!(accepted < 64, "the quota never refused a header");
    };
    assert_eq!(refusal, error(ErrorCode::QuotaExceeded));
    assert!(accepted > 0);
    let used = world.relay.store().used(&SYNC_ID).unwrap();
    assert!(used <= quota + RESERVE, "{used} bytes used of {quota}");
}

#[test]
fn snapshot_heads_name_entries_the_relay_holds() {
    let mut world = World::new();
    world.ready_for_snapshots();
    // The first it lacks, in the order of the sorted heads, is named.
    let header = world.header(1, None, 2);
    assert_eq!(
        world.put_snapshot(header),
        Body::Error {
            code: ErrorCode::UnknownParent.code(),
            value: Value::Bytes(made_up_hash(0).to_vec()),
        }
    );
    let header = world.header(1, None, 0);
    assert_eq!(world.put_snapshot(header), Body::Ok);
}

#[test]
fn snapshot_headers_are_kept_a_few_at_a_time() {
    let mut world = World::new();
    world.ready_for_snapshots();
    // Header 0 alone names its content, header 1 another that a later header names again;
    // the rest name the same.
    let (own, shared) = (b"own content".as_slice(), b"shared content".as_slice());
    world.upload_snapshot(own);
    world.upload_snapshot(shared);
    let held = |world: &World, content: &[u8]| {
        let address: [u8; 32] = Sha256::digest(content).into();
        world
            .relay
            .store()
            .blob(&SYNC_ID, &address)
            .unwrap()
            .is_some()
    };
    let content = |id: u32| match id {
        0 => own,
        1 => shared,
        _ => CONTENT,
    };
    let mut previous = None;
    for id in 0..KEPT_SNAPSHOTS {
        let header = world.header_of(content(id), id, previous, 0);
        assert_eq!(world.put_snapshot(header), Body::Ok, "header {id}");
        previous = Some(snapshot_id(id));
    }
    // One more than the relay keeps: the oldest replaced header goes at once, with the
    // content no other header names.
    let header = world.header_of(CONTENT, KEPT_SNAPSHOTS, previous, 0);
    assert_eq!(world.put_snapshot(header), Body::Ok);
    let kept = world.relay.store().snapshots(&SYNC_ID).unwrap();
    assert_eq!(kept.len(), KEPT_SNAPSHOTS as usize);
    let oldest = SnapshotHeader::decode(&kept[0].header).unwrap();
    assert_eq!(oldest.body().snapshot_id, snapshot_id(1));
    assert!(!held(&world, own));
    // The next goes too, but its content stays: the new header names it.
    let previous = Some(snapshot_id(KEPT_SNAPSHOTS));
    let header = world.header_of(shared, KEPT_SNAPSHOTS + 1, previous, 0);
    assert_eq!(world.put_snapshot(header), Body::Ok);
    let kept = world.relay.store().snapshots(&SYNC_ID).unwrap();
    let oldest = SnapshotHeader::decode(&kept[0].header).unwrap();
    assert_eq!(oldest.body().snapshot_id, snapshot_id(2));
    assert!(held(&world, shared));
    assert!(held(&world, CONTENT));
}

/// Devices weigh the next snapshot against the size of the current one, so a header whose size
/// is not its content's is refused (8.4, "Upload").
#[test]
fn a_header_gives_the_size_of_its_content() {
    let mut world = World::new();
    world.ready_for_snapshots();
    let header = SnapshotHeader::decode(&world.header(0, None, 0)).unwrap();
    for size in [0, CONTENT.len() as u64 - 1, u64::MAX] {
        let body = HeaderBody {
            size,
            ..header.body().clone()
        };
        let false_size = SnapshotHeader::sign(body, &world.a, &SEEDED).unwrap();
        let reply = world.put_snapshot(false_size.encode());
        assert_eq!(reply, error(ErrorCode::Malformed), "{size}");
    }
    assert_eq!(world.put_snapshot(header.encode()), Body::Ok);
}

/// A grant sent alone is told to the other devices, whose keys it may hold: `heads` is pushed
/// (5.2). One stored before is not told again.
#[test]
fn a_new_grant_pushes_heads() {
    let mut world = World::new();
    let grant = grant_to_a(&world, &world.b, 1, 0);
    let mut pushed = || {
        world.now += 2_000;
        let append = Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: Vec::new(),
            grants: vec![grant.clone()],
        };
        let bytes = Message::new(1_000, append).encode();
        let out = world.relay.receive(B, &bytes, world.now, &SEEDED);
        matches!(reply(&out, A, 0), Some(Body::Heads { .. }))
    };
    assert!(pushed());
    assert!(!pushed());
}

/// A grant of epoch `epoch`'s key to A, made by `maker`, told apart by `n` in its last bytes
/// (the relay does not check a grant's signature).
fn grant_to_a(world: &World, maker: &PrivateKeys, epoch: u32, n: u32) -> Vec<u8> {
    let mut grant = make_grant(
        &SYNC_ID,
        epoch,
        &Key::from_bytes([1; 32]),
        world.a.public_keys(),
        maker,
        &SEEDED,
    )
    .unwrap();
    let length = grant.len();
    grant[length - 4..].copy_from_slice(&n.to_be_bytes());
    grant
}

/// `world` with its relay's store copied, and `change` made to the copy, as a relay that
/// restarts on a store it wrote before; A and B log in again.
fn restarted(world: World, change: impl FnOnce(&mut MemoryStore)) -> World {
    let store = world.relay.store();
    let mut copy = MemoryStore::new();
    copy.put_database(store.database(&SYNC_ID).unwrap().unwrap())
        .unwrap();
    for entry in store.entries(&SYNC_ID).unwrap() {
        copy.put_entry(&SYNC_ID, entry).unwrap();
    }
    for device in [&world.a, &world.b] {
        let fingerprint = device.public_keys().fingerprint();
        for hash in store.grant_hashes(&SYNC_ID, &fingerprint).unwrap() {
            let grant = store.grant(&SYNC_ID, &hash).unwrap().unwrap();
            let epoch = GrantHeader::read(&grant).unwrap().epoch;
            copy.put_grant(&SYNC_ID, &fingerprint, epoch, &grant)
                .unwrap();
        }
    }
    change(&mut copy);
    let mut world = World {
        relay: Relay::new(Settings::new(ORIGIN), copy),
        ..world
    };
    for (connection, last) in [(A, 1), (B, 2)] {
        let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, last));
        world
            .relay
            .connect(connection, address, None, world.now, &SEEDED)
            .unwrap();
    }
    world.log_in(A, &world.a.clone());
    world.log_in(B, &world.b.clone());
    world
}

/// Sends `grants` from `connection` with no entries; returns the results.
fn append_grants(world: &mut World, connection: u64, grants: Vec<Vec<u8>>) -> Vec<Outcome> {
    let reply = world.request(
        connection,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: Vec::new(),
            grants,
        },
    );
    let Body::Results { results } = reply else {
        panic!("{reply:?}")
    };
    results
}

#[test]
fn grants_to_one_recipient_are_bounded_and_fetched_by_their_hashes() {
    // A store that holds 16,384 grants to A already, as one left by a long life holds: of
    // epochs the list no longer names, so that only the limit per recipient is reached.
    let world = World::new();
    let a = world.a.public_keys().fingerprint();
    let grant = |n: u32| grant_to_a(&world, &world.a, 1, n);
    let first = grant(0);
    let length = first.len();
    let grant = |n: u32| {
        let mut grant = first.clone();
        grant[length - 4..].copy_from_slice(&n.to_be_bytes());
        grant
    };
    let limit = u32::try_from(MAX_GRANT_HASHES).unwrap();
    let mut world = restarted(world, |store| {
        for n in 0..limit {
            store
                .put_grant(&SYNC_ID, &a, 1000 + n / 64, &grant(n))
                .unwrap();
        }
    });

    // One more to A is past the limit; one stored already is stored again.
    let results = append_grants(&mut world, A, vec![grant(limit), grant(7)]);
    let past = refused(ErrorCode::QuotaExceeded, Value::Null);
    assert_eq!(results, [past, stored(1)]);

    // A device that has all but the last 100 gets those 100, in the order stored.
    let mut have = world.relay.store().grant_hashes(&SYNC_ID, &a).unwrap();
    assert_eq!(have.len(), MAX_GRANT_HASHES);
    have.truncate(MAX_GRANT_HASHES - 100);
    let reply = world.request(
        A,
        Body::FetchGrants {
            sync_id: SYNC_ID,
            have,
        },
    );
    let expected: Vec<Vec<u8>> = (limit - 100..limit).map(grant).collect();
    assert_eq!(
        reply,
        Body::Grants {
            sync_id: SYNC_ID,
            grants: expected,
            more: false,
        }
    );
    // One that has none gets 4 MiB of them, and `more`.
    let reply = world.request(
        A,
        Body::FetchGrants {
            sync_id: SYNC_ID,
            have: Vec::new(),
        },
    );
    let Body::Grants { grants, more, .. } = reply else {
        panic!("{reply:?}")
    };
    assert!(more);
    assert_eq!(grants.len(), (4 << 20) / length);
    assert_eq!(grants[0], grant(0));
}

#[test]
fn a_device_that_fills_anothers_grants_of_an_epoch_blocks_that_epoch_only() {
    let mut world = World::new();
    let b = world.b.clone();
    // B fills A's grants of epoch 1: past 64, no more of that epoch, not even A's own.
    let filling: Vec<Vec<u8>> = (0..PER_EPOCH)
        .map(|n| grant_to_a(&world, &b, 1, n))
        .collect();
    let results = append_grants(&mut world, B, filling.clone());
    assert!(results.iter().all(|r| r.code == 0), "{results:?}");
    let past = refused(ErrorCode::QuotaExceeded, Value::Null);
    let more = grant_to_a(&world, &b, 1, PER_EPOCH);
    assert_eq!(
        append_grants(&mut world, B, vec![more]),
        std::slice::from_ref(&past)
    );
    let own = grant_to_a(&world, &world.a.clone(), 1, 0);
    assert_eq!(append_grants(&mut world, A, vec![own]), [past]);

    // A removes B, which starts epoch 2: A's grant of its key to A is stored and fetched.
    let a = world.a.clone();
    let b_fingerprint = b.public_keys().fingerprint();
    let removal = EntryBody {
        sync_id: SYNC_ID,
        number: 3,
        parents: vec![Entry::decode(&world.add_b).unwrap().hash()],
        signer: a.public_keys().fingerprint(),
        kind: Kind::RemoveDevice {
            device: b_fingerprint,
            cutoffs: BTreeMap::from([(
                device_id(&SYNC_ID, &b_fingerprint),
                LastBatch {
                    number: 0,
                    hash: None,
                },
            )]),
            epoch: Some(EpochStart {
                epoch: 2,
                key_check: [0; 32],
                identity_grant: make_grant(
                    &SYNC_ID,
                    2,
                    &Key::from_bytes([2; 32]),
                    world.identity.public_keys(),
                    &a,
                    &SEEDED,
                )
                .unwrap(),
            }),
        },
    };
    let removal = Entry::sign(removal, &a, &SEEDED).unwrap().encode();
    let new_key = grant_to_a(&world, &a, 2, 0);
    let reply = world.request(
        A,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![removal],
            grants: vec![new_key.clone()],
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![stored(0), stored(0)]
        }
    );
    let have = filling.iter().map(|g| Sha256::digest(g).into()).collect();
    let reply = world.request(
        A,
        Body::FetchGrants {
            sync_id: SYNC_ID,
            have,
        },
    );
    assert_eq!(
        reply,
        Body::Grants {
            sync_id: SYNC_ID,
            grants: vec![new_key],
            more: false,
        }
    );
}

#[test]
fn a_grant_of_the_wrong_length_is_malformed() {
    let mut world = World::new();
    let grant = grant_to_a(&world, &world.a.clone(), 1, 0);
    assert_eq!(grant.len(), GRANT_LENGTH);
    let mut longer = grant.clone();
    longer.push(0);
    let shorter = grant[..GRANT_LENGTH - 1].to_vec();
    let malformed = refused(ErrorCode::Malformed, Value::Null);
    assert_eq!(
        append_grants(&mut world, A, vec![longer, shorter, grant]),
        [malformed.clone(), malformed, stored(0)]
    );
}

#[test]
fn a_list_read_back_from_the_store_is_not_checked_for_signatures_again() {
    let world = World::new();
    let stored = world.relay.store().entries(&SYNC_ID).unwrap();
    let mut add_b = stored[1].bytes.clone();
    *add_b.last_mut().unwrap() ^= 1;
    let identity = world.identity.public_keys().fingerprint();

    let mut received = DeviceList::new(SYNC_ID, identity);
    received.receive(&stored[0].bytes).unwrap();
    assert_eq!(received.receive(&add_b), Err(Error::BadSignature));

    let mut read_back = DeviceList::new(SYNC_ID, identity);
    read_back
        .receive_unverified_from_own_store(&stored[0].bytes)
        .unwrap();
    let receipt = read_back.receive_unverified_from_own_store(&add_b).unwrap();
    assert_eq!(receipt.kept.len(), 1);
    assert!(
        read_back
            .state()
            .is_current(&world.b.public_keys().fingerprint())
    );
}

/// An entry that starts an epoch carries the identity's grant, signed too: that signature is
/// not checked again either, or an owner's long run of rotations would cost one check each at
/// every reload.
#[test]
fn a_list_read_back_from_the_store_is_not_checked_for_the_identitys_grants_again() {
    let world = World::new();
    let mut create = world.relay.store().entries(&SYNC_ID).unwrap()[0]
        .bytes
        .clone();
    let entry = Entry::decode(&create).unwrap();
    let (_, grant) = entry.body().key_check_and_grant().unwrap();
    let start = create
        .windows(grant.len())
        .position(|bytes| bytes == grant)
        .unwrap();
    // The end of the grant's signature.
    create[start + grant.len() - 1] ^= 1;
    let identity = world.identity.public_keys().fingerprint();

    let mut read_back = DeviceList::new(SYNC_ID, identity);
    let receipt = read_back
        .receive_unverified_from_own_store(&create)
        .unwrap();
    assert_eq!(receipt.kept.len(), 1);
}

/// The relay reads a list back from its store without checking signatures: a store whose
/// stored `addDevice` has a damaged signature still lets that device log in.
#[test]
fn the_relay_reads_a_list_back_without_checking_signatures() {
    let world = World::new();
    let store = world.relay.store();
    let record = store.database(&SYNC_ID).unwrap().unwrap();
    let mut entries = store.entries(&SYNC_ID).unwrap();
    *entries[1].bytes.last_mut().unwrap() ^= 1;
    let mut copy = MemoryStore::new();
    copy.put_database(record).unwrap();
    for entry in entries {
        copy.put_entry(&SYNC_ID, entry).unwrap();
    }
    let mut relay = Relay::new(Settings::new(ORIGIN), copy);
    let now = world.now;
    relay
        .connect(
            B,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            None,
            now,
            &SEEDED,
        )
        .unwrap();
    let mut world = World { relay, ..world };
    world.log_in(B, &world.b.clone());
}
