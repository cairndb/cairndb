//! Hostile devices against the relay's logic, over real keys and signatures: a forged list
//! entry, a batch at a wrong number, a delete of someone else's blob, a mailbox slot written
//! twice, and logins that must fail (`spec/sync.md` sections 4.1, 6.2, 6.7, 7.1, 9.4, 10.2).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;

use cairndb_crypto::{Key, PrivateKeys, RandomSource, Seeds, make_grant};
use cairndb_relay::{BlobUpload, MemoryStore, Output, Relay, RelayStore, Settings};
use cairndb_sync::batch::Header;
use cairndb_sync::device_list::{Body as EntryBody, Entry, Fingerprint, KeyBytes, Kind, device_id};
use cairndb_sync::protocol::{
    Body, DatabaseSync, ErrorCode, Message, NewDatabase, Outcome, Value, login,
};
use sha2::{Digest, Sha256};

/// `SplitMix64`, seeded: the same keys and nonces on every run.
struct Random(Cell<u64>);

impl RandomSource for Random {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        for byte in bytes {
            let mut z = self.0.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
            self.0.set(z);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            *byte = (z ^ (z >> 31)).to_le_bytes()[0];
        }
        Ok(())
    }
}

thread_local! {
    static RANDOM: Random = const { Random(Cell::new(0x5eed)) };
}

/// The test's random source.
const SEEDED: RandomRef = RandomRef;

/// Borrows the thread's [`Random`].
#[derive(Clone, Copy)]
struct RandomRef;

impl RandomSource for RandomRef {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        RANDOM.with(|random| random.fill_random(bytes))
    }
}

const ORIGIN: &str = "https://relay.example.org";
const SYNC_ID: [u8; 16] = [7; 16];

/// A relay holding a database that A created and to which A added B.
struct World {
    relay: Relay<MemoryStore>,
    a: Rc<PrivateKeys>,
    b: Rc<PrivateKeys>,
    add_b: Vec<u8>,
    now: u64,
    next_id: u32,
}

/// Connection ids: A's, B's, and a stranger's.
const A: u64 = 1;
const B: u64 = 2;
const X: u64 = 3;

fn keys() -> PrivateKeys {
    PrivateKeys::from_seeds(&Seeds::generate(&SEEDED).unwrap())
}

impl World {
    fn new() -> Self {
        Self::with(Settings::new(ORIGIN))
    }

    fn with(settings: Settings) -> Self {
        let identity = keys();
        let a_seeds = Seeds::generate(&SEEDED).unwrap();
        let (a, b) = (PrivateKeys::from_seeds(&a_seeds), keys());
        let a_id = device_id(&SYNC_ID, &a.public_keys().fingerprint());
        let sync = DatabaseSync::create(
            NewDatabase {
                sync_id: SYNC_ID,
                identity: &identity,
                device: PrivateKeys::from_seeds(&a_seeds),
                device_ids: vec![a_id],
                epoch_key: Key::from_bytes([1; 32]),
                admission: None,
            },
            &SEEDED,
        )
        .unwrap();
        let list = sync.device_list();
        let create_hash = *list.state().heads().first().unwrap();
        let create = list.entry(&create_hash).unwrap().encode();
        let mut world = Self {
            relay: Relay::new(settings, MemoryStore::new()),
            add_b: Vec::new(),
            a: Rc::new(a),
            b: Rc::new(b),
            now: 1_000_000,
            next_id: 0,
        };
        for (connection, last) in [(A, 1), (B, 2), (X, 3)] {
            let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, last));
            world
                .relay
                .connect(connection, address, None, world.now, &SEEDED)
                .unwrap();
        }
        let created = world.request(
            A,
            Body::CreateDatabase {
                sync_id: SYNC_ID,
                entry: create,
                grants: Vec::new(),
                admission: None,
            },
        );
        assert_eq!(created, Body::Ok);
        world.log_in(A, &world.a.clone());
        world.add_b = world.add_device(&world.a.clone(), &world.b.clone(), 2, create_hash);
        world.log_in(B, &world.b.clone());
        world
    }

    /// Sends `body` from `connection` and returns the reply.
    fn request(&mut self, connection: u64, body: Body) -> Body {
        self.next_id += 1;
        let bytes = Message::new(self.next_id, body).encode();
        let out = self.relay.receive(connection, &bytes, self.now, &SEEDED);
        reply(&out, connection, self.next_id).expect("a reply")
    }

    fn log_in(&mut self, connection: u64, keys: &PrivateKeys) {
        let Body::Challenge { nonce, .. } = self.request(connection, Body::GetChallenge) else {
            panic!("a challenge");
        };
        let body = login(keys, ORIGIN, &nonce, SYNC_ID, &SEEDED).unwrap();
        let reply = self.request(connection, body);
        assert!(matches!(reply, Body::LoginResult { .. }), "{reply:?}");
    }

    /// `signer` adds `device` after `parent`, with a grant of epoch 1; returns the entry.
    fn add_device(
        &mut self,
        signer: &PrivateKeys,
        device: &PrivateKeys,
        number: u64,
        parent: [u8; 32],
    ) -> Vec<u8> {
        let entry = add_entry(signer, device, number, parent);
        let grant = make_grant(
            &SYNC_ID,
            1,
            &Key::from_bytes([1; 32]),
            device.public_keys(),
            signer,
            &SEEDED,
        )
        .unwrap();
        let results = self.request(
            A,
            Body::AppendEntries {
                sync_id: SYNC_ID,
                entries: vec![entry.clone()],
                grants: vec![grant],
            },
        );
        assert_eq!(
            results,
            Body::Results {
                results: vec![stored(0), stored(0)]
            }
        );
        entry
    }

    fn token(&mut self, connection: u64) -> [u8; 32] {
        let keys = if connection == A {
            self.a.clone()
        } else {
            self.b.clone()
        };
        let Body::Challenge { nonce, .. } = self.request(connection, Body::GetChallenge) else {
            panic!("a challenge");
        };
        let body = login(&keys, ORIGIN, &nonce, SYNC_ID, &SEEDED).unwrap();
        let Body::LoginResult { token, .. } = self.request(connection, body) else {
            panic!("a login");
        };
        token
    }
}

fn add_entry(signer: &PrivateKeys, device: &PrivateKeys, number: u64, parent: [u8; 32]) -> Vec<u8> {
    let body = EntryBody {
        sync_id: SYNC_ID,
        number,
        parents: vec![parent],
        signer: signer.public_keys().fingerprint(),
        kind: Kind::AddDevice {
            device_keys: KeyBytes::of(device.public_keys()),
        },
    };
    Entry::sign(body, signer, &SEEDED).unwrap().encode()
}

fn reply(out: &[Output], connection: u64, id: u32) -> Option<Body> {
    out.iter().find_map(|o| match o {
        Output::Send { to, message } if *to == connection => Message::decode(message)
            .ok()
            .filter(|m| m.request_id == id)
            .map(|m| m.body),
        _ => None,
    })
}

fn stored(again: u64) -> Outcome {
    Outcome {
        code: 0,
        value: Value::Uint(again),
    }
}

fn refused(code: ErrorCode, value: Value) -> Outcome {
    Outcome {
        code: code.code(),
        value,
    }
}

fn error(code: ErrorCode) -> Body {
    Body::Error {
        code: code.code(),
        value: Value::Null,
    }
}

/// A sealed batch as the relay sees it: the clear header, then filler for the seal.
fn batch(device: [u8; 16], number: u64, epoch: u32, fill: u8) -> Vec<u8> {
    let header = Header {
        suite: 1,
        sync_id: SYNC_ID,
        device_id: device,
        number,
        epoch,
    };
    let mut bytes = header.to_bytes().to_vec();
    bytes.extend([fill; 200]);
    bytes
}

#[test]
fn a_forged_entry_is_refused() {
    let mut world = World::new();
    let head = Entry::decode(&world.add_b).unwrap().hash();
    // A stranger signs an entry that names A as its signer.
    let stranger = keys();
    let mut forged = Entry::decode(&add_entry(&stranger, &keys(), 3, head)).unwrap();
    let body = EntryBody {
        signer: world.a.public_keys().fingerprint(),
        ..forged.body().clone()
    };
    let signed_by_stranger = Entry::sign(body, &stranger, &SEEDED).unwrap();
    forged = signed_by_stranger;
    // An entry whose parent the relay lacks, and one built on a device no entry adds.
    let orphan = add_entry(&world.a, &keys(), 3, [9; 32]);
    let by_stranger = add_entry(&stranger, &keys(), 3, head);
    let reply = world.request(
        A,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![forged.encode(), orphan, by_stranger],
            grants: Vec::new(),
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![
                refused(ErrorCode::BadSignature, Value::Null),
                refused(ErrorCode::UnknownParent, Value::Bytes(vec![9; 32])),
                refused(ErrorCode::BadSignature, Value::Null),
            ]
        }
    );
}

#[test]
fn a_removed_devices_entries_and_logins_are_refused() {
    let mut world = World::new();
    let head = Entry::decode(&world.add_b).unwrap().hash();
    let b_fingerprint = world.b.public_keys().fingerprint();
    let b_id = device_id(&SYNC_ID, &b_fingerprint);
    let removal = EntryBody {
        sync_id: SYNC_ID,
        number: 3,
        parents: vec![head],
        signer: world.a.public_keys().fingerprint(),
        kind: Kind::RemoveDevice {
            device: b_fingerprint,
            cutoffs: BTreeMap::from([(
                b_id,
                cairndb_sync::device_list::LastBatch {
                    number: 0,
                    hash: None,
                },
            )]),
            epoch: None,
        },
    };
    // A removal by someone other than the device removed needs an epoch; this one names none.
    let entry = Entry::sign(removal, &world.a, &SEEDED).unwrap().encode();
    let reply = world.request(
        A,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![entry],
            grants: Vec::new(),
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![refused(ErrorCode::InvalidEntry, Value::Null)]
        }
    );
    // B removes itself (a leave, no epoch): stored, and B's connection gets `goodbye`.
    let leave = EntryBody {
        sync_id: SYNC_ID,
        number: 3,
        parents: vec![head],
        signer: b_fingerprint,
        kind: Kind::RemoveDevice {
            device: b_fingerprint,
            cutoffs: BTreeMap::from([(
                b_id,
                cairndb_sync::device_list::LastBatch {
                    number: 0,
                    hash: None,
                },
            )]),
            epoch: None,
        },
    };
    let leave = Entry::sign(leave, &world.b, &SEEDED).unwrap().encode();
    world.next_id += 1;
    let bytes = Message::new(
        world.next_id,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![leave.clone()],
            grants: Vec::new(),
        },
    )
    .encode();
    let out = world.relay.receive(B, &bytes, world.now, &SEEDED);
    assert!(out.contains(&Output::Close {
        connection: B,
        code: 1000
    }));
    // Past the race window, B's entries and logins are refused.
    world.now += 11 * 60_000;
    let late = add_entry(&world.b, &keys(), 4, Entry::decode(&leave).unwrap().hash());
    let reply = world.request(
        A,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![late],
            grants: Vec::new(),
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![refused(ErrorCode::DeviceRemoved, Value::Null)]
        }
    );
    world
        .relay
        .connect(
            B,
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            None,
            world.now,
            &SEEDED,
        )
        .unwrap();
    let Body::Challenge { nonce, .. } = world.request(B, Body::GetChallenge) else {
        panic!("a challenge");
    };
    let body = login(&world.b.clone(), ORIGIN, &nonce, SYNC_ID, &SEEDED).unwrap();
    assert_eq!(world.request(B, body), error(ErrorCode::DeviceRemoved));
}

#[test]
fn batches_at_wrong_numbers_and_over_others_are_refused() {
    let mut world = World::new();
    let a_id = device_id(&SYNC_ID, &world.a.public_keys().fingerprint());
    let first = batch(a_id, 1, 1, 0);
    let results = world.request(
        B,
        Body::PutBatches {
            sync_id: SYNC_ID,
            batches: vec![
                batch(a_id, 3, 1, 0),
                first.clone(),
                first.clone(),
                batch(a_id, 1, 1, 1),
                batch(a_id, 2, 9, 0),
                batch([5; 16], 1, 1, 0),
            ],
        },
    );
    let conflict = Value::Bytes(Sha256::digest(&first).to_vec());
    assert_eq!(
        results,
        Body::Results {
            results: vec![
                refused(ErrorCode::Gap, Value::Uint(1)),
                stored(0),
                stored(1),
                refused(ErrorCode::Conflict, conflict),
                refused(ErrorCode::UnknownEpoch, Value::Uint(1)),
                refused(ErrorCode::UnknownDevice, Value::Null),
            ]
        }
    );
    // A stranger that never logged in gets nothing.
    let reply = world.request(
        X,
        Body::FetchBatches {
            sync_id: SYNC_ID,
            since: BTreeMap::new(),
            max_bytes: 1 << 20,
        },
    );
    assert_eq!(reply, error(ErrorCode::Unauthenticated));
}

#[test]
fn only_the_first_uploader_deletes_its_snapshot_content() {
    let mut world = World::new();
    let (a_token, b_token) = (world.token(A), world.token(B));
    let content = b"snapshot content".to_vec();
    let address: [u8; 32] = Sha256::digest(&content).into();
    let upload = |snapshot| BlobUpload {
        offset: 0,
        size: content.len() as u64,
        bytes: &content,
        snapshot,
    };
    let now = world.now;
    assert_eq!(
        world
            .relay
            .put_blob(&a_token, None, &SYNC_ID, &address, upload(true), now),
        Ok(content.len() as u64)
    );
    // B uploads the same bytes again: A stays the first uploader.
    world
        .relay
        .put_blob(&b_token, None, &SYNC_ID, &address, upload(false), now)
        .unwrap();
    assert_eq!(
        world
            .relay
            .delete_blob(&b_token, None, &SYNC_ID, &address, now),
        Err(ErrorCode::Conflict)
    );
    // An attachment, not snapshot content, is never deleted this way, even by its uploader.
    let other = b"an attachment".to_vec();
    let other_address: [u8; 32] = Sha256::digest(&other).into();
    let attachment = BlobUpload {
        offset: 0,
        size: other.len() as u64,
        bytes: &other,
        snapshot: false,
    };
    world
        .relay
        .put_blob(&a_token, None, &SYNC_ID, &other_address, attachment, now)
        .unwrap();
    assert_eq!(
        world
            .relay
            .delete_blob(&a_token, None, &SYNC_ID, &other_address, now),
        Err(ErrorCode::Conflict)
    );
    // Bytes that are not their address are refused and dropped.
    let wrong = BlobUpload {
        offset: 0,
        size: 3,
        bytes: b"abc",
        snapshot: true,
    };
    assert_eq!(
        world
            .relay
            .put_blob(&a_token, None, &SYNC_ID, &[0; 32], wrong, now),
        Err(ErrorCode::AddressMismatch)
    );
    assert_eq!(
        world
            .relay
            .blob_length(&a_token, None, &SYNC_ID, &[0; 32], now),
        Ok(None)
    );
    // A forged token gets nothing; A's own delete works.
    assert_eq!(
        world
            .relay
            .delete_blob(&[3; 32], None, &SYNC_ID, &address, now),
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        world
            .relay
            .delete_blob(&a_token, None, &SYNC_ID, &address, now),
        Ok(())
    );
}

/// The hash goes on part by part, across block edges: the right bytes in odd-sized parts are
/// kept, and bytes that are not their address are found at the last part and dropped whole.
#[test]
fn a_blob_in_odd_parts_is_checked_at_its_last() {
    let mut world = World::new();
    let token = world.token(A);
    let now = world.now;
    let content: Vec<u8> = (0..=250u8).cycle().take(1000).collect();
    let address: [u8; 32] = Sha256::digest(&content).into();
    let mut wrong = content.clone();
    wrong[999] ^= 1;
    // The wrong bytes first: refused at their last part and dropped, so the right ones start
    // again from 0.
    for (bytes, expected) in [
        (&wrong, Err(ErrorCode::AddressMismatch)),
        (&content, Ok(1000)),
    ] {
        let mut offset = 0;
        let mut last = Ok(0);
        for part in bytes.chunks(37) {
            let upload = BlobUpload {
                offset,
                size: 1000,
                bytes: part,
                snapshot: false,
            };
            last = world
                .relay
                .put_blob(&token, None, &SYNC_ID, &address, upload, now);
            offset += part.len() as u64;
        }
        assert_eq!(last, expected);
    }
    let (stored, _) = world
        .relay
        .get_blob(&token, None, &SYNC_ID, &address, (0, None), now)
        .unwrap();
    assert_eq!(stored, content);
}

#[test]
fn a_mailbox_slot_is_written_once_and_lives_ten_minutes() {
    let mut world = World::new();
    let put = |body: &[u8]| Body::MailboxPut {
        mailbox: [4; 16],
        slot: 1,
        body: body.to_vec(),
    };
    // No login needed: the stranger writes first.
    assert_eq!(world.request(X, put(b"first")), Body::Ok);
    assert_eq!(world.request(X, put(b"first")), Body::Ok);
    assert_eq!(
        world.request(B, put(b"second")),
        error(ErrorCode::SlotTaken)
    );
    let get = Body::MailboxGet {
        mailbox: [4; 16],
        slot: 1,
    };
    assert_eq!(
        world.request(B, get.clone()),
        Body::MailboxBody {
            body: Some(b"first".to_vec())
        }
    );
    let bad_slot = Body::MailboxGet {
        mailbox: [4; 16],
        slot: 5,
    };
    assert_eq!(world.request(B, bad_slot), error(ErrorCode::Malformed));
    world.now += 10 * 60_000;
    assert_eq!(world.request(B, get), Body::MailboxBody { body: None });
    assert_eq!(world.request(B, put(b"second")), Body::Ok);
}

#[test]
fn logins_that_must_fail() {
    let mut world = World::new();
    // A login with no challenge left: the nonce went with A's own login.
    let body = login(&world.a.clone(), ORIGIN, &[0; 32], SYNC_ID, &SEEDED).unwrap();
    assert_eq!(world.request(A, body), error(ErrorCode::Unauthenticated));
    // A stranger's keys are no device of the database: refused, and the connection closed.
    let Body::Challenge { nonce, .. } = world.request(X, Body::GetChallenge) else {
        panic!("a challenge");
    };
    let body = login(&keys(), ORIGIN, &nonce, SYNC_ID, &SEEDED).unwrap();
    world.next_id += 1;
    let bytes = Message::new(world.next_id, body).encode();
    let out = world.relay.receive(X, &bytes, world.now, &SEEDED);
    assert_eq!(
        reply(&out, X, world.next_id),
        Some(error(ErrorCode::NotDevice))
    );
    assert!(out.contains(&Output::Close {
        connection: X,
        code: 1000
    }));
    // A login signed for another relay's origin.
    let Body::Challenge { nonce, .. } = world.request(B, Body::GetChallenge) else {
        panic!("a challenge");
    };
    let body = login(
        &world.b.clone(),
        "https://other.example",
        &nonce,
        SYNC_ID,
        &SEEDED,
    )
    .unwrap();
    assert_eq!(world.request(B, body), error(ErrorCode::BadLogin));
}

#[test]
fn a_removed_device_races_its_removal_within_the_window_only() {
    let mut world = World::new();
    let head = Entry::decode(&world.add_b).unwrap().hash();
    let a_fingerprint = world.a.public_keys().fingerprint();
    let a_id = device_id(&SYNC_ID, &a_fingerprint);
    let leave = |signer: &PrivateKeys, device: Fingerprint, id, last: u64| {
        let body = EntryBody {
            sync_id: SYNC_ID,
            number: 3,
            parents: vec![head],
            signer: signer.public_keys().fingerprint(),
            kind: Kind::RemoveDevice {
                device,
                cutoffs: BTreeMap::from([(
                    id,
                    cairndb_sync::device_list::LastBatch {
                        number: last,
                        hash: (last > 0).then_some([2; 32]),
                    },
                )]),
                epoch: None,
            },
        };
        Entry::sign(body, signer, &SEEDED).unwrap().encode()
    };
    // A leaves; within the window, A's racing removal of itself made in its own state, a
    // second entry on the same parent, is still taken.
    let first = leave(&world.a.clone(), a_fingerprint, a_id, 0);
    let reply = world.request(
        B,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![first],
            grants: Vec::new(),
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![stored(0)]
        }
    );
    // Another removal of A by A, with another cut-off, made in A's own state: racing.
    world.now += 5 * 60_000;
    let racing = leave(&world.a.clone(), a_fingerprint, a_id, 1);
    let reply = world.request(
        B,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![racing],
            grants: Vec::new(),
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![stored(0)]
        }
    );
    // Past the window it is refused.
    world.now += 6 * 60_000;
    let late = leave(&world.a.clone(), a_fingerprint, a_id, 2);
    let reply = world.request(
        B,
        Body::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![late],
            grants: Vec::new(),
        },
    );
    assert_eq!(
        reply,
        Body::Results {
            results: vec![refused(ErrorCode::DeviceRemoved, Value::Null)]
        }
    );
}

#[test]
fn a_refused_upload_stores_nothing_and_parts_cannot_pass_the_quota() {
    let mut world = World::with(Settings {
        quota_bytes: Some(20_000),
        max_blob_bytes: 15_000,
        ..Settings::new(ORIGIN)
    });
    let token = world.token(A);
    let now = world.now;
    let part = |offset, size, bytes: &'static [u8]| BlobUpload {
        offset,
        size,
        bytes,
        snapshot: true,
    };
    // A first part not at 0 is refused and leaves no blob behind.
    assert_eq!(
        world
            .relay
            .put_blob(&token, None, &SYNC_ID, &[1; 32], part(1, 9_000, b"x"), now),
        Err(ErrorCode::Malformed)
    );
    assert_eq!(
        world
            .relay
            .blob_length(&token, None, &SYNC_ID, &[1; 32], now),
        Ok(None)
    );
    assert_eq!(
        world
            .relay
            .put_blob(&token, None, &SYNC_ID, &[1; 32], part(0, 15_001, b"x"), now),
        Err(ErrorCode::TooLarge)
    );
    // A blob counts at its full size from its first part.
    assert_eq!(
        world
            .relay
            .put_blob(&token, None, &SYNC_ID, &[1; 32], part(0, 9_000, b"x"), now),
        Ok(1)
    );
    assert_eq!(
        world
            .relay
            .put_blob(&token, None, &SYNC_ID, &[2; 32], part(0, 9_000, b"x"), now),
        Err(ErrorCode::QuotaExceeded)
    );
}

#[test]
fn a_sign_out_ends_sessions_and_heads_need_one() {
    let mut world = World::new();
    let token = world.token(A);
    // Heads of a database not opened on the connection: as with no session.
    assert_eq!(
        world.request(
            X,
            Body::GetHeads {
                sync_ids: vec![SYNC_ID, SYNC_ID]
            }
        ),
        error(ErrorCode::Unauthenticated)
    );
    let Body::Heads { databases } = world.request(
        B,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID, SYNC_ID],
        },
    ) else {
        panic!("heads")
    };
    assert_eq!(databases.len(), 1);
    // The app signs A out: its connection closes and its token stops working at once.
    let out = world
        .relay
        .end_sessions(&world.a.public_keys().fingerprint(), world.now);
    assert!(out.contains(&Output::Close {
        connection: A,
        code: 1000
    }));
    assert_eq!(
        world
            .relay
            .blob_length(&token, None, &SYNC_ID, &[1; 32], world.now + 1),
        Err(ErrorCode::Unauthenticated)
    );
}

#[test]
fn a_session_ends_at_its_expiry_and_is_swept() {
    const DAY: u64 = 24 * 60 * 60 * 1_000;
    let mut world = World::new();
    let token = world.token(A);
    let hash: [u8; 32] = Sha256::digest(token).into();
    let expires = world.now + DAY;
    // Pings keep A and B open until their sessions expire; X, silent, is closed.
    while world.now + 60_000 < expires {
        world.now += 60_000;
        world.request(A, Body::Ping);
        world.request(B, Body::Ping);
        world.relay.tick(world.now);
    }
    assert_eq!(world.relay.wakes_at(), Some(expires));
    let out = world.relay.tick(expires);
    for connection in [A, B] {
        assert!(out.contains(&Output::Close {
            connection,
            code: 1000
        }));
    }
    assert_eq!(world.relay.store().session(&hash).unwrap(), None, "swept");
}

/// A connection with no login is closed a minute after its last mailbox request: a pairing's
/// mailbox reads keep it open, pings and challenges do not. Logged-in connections stay.
#[test]
fn a_connection_with_no_login_is_closed_after_a_minute() {
    let mut world = World::new();
    let get = Body::MailboxGet {
        mailbox: [4; 16],
        slot: 1,
    };
    // Five minutes of mailbox reads every 8 seconds, with pings from A and B: all stay open.
    for _ in 0..40 {
        world.now += 8_000;
        world.request(X, get.clone());
        world.request(A, Body::Ping);
        world.request(B, Body::Ping);
        let out = world.relay.tick(world.now);
        assert!(
            !out.iter().any(|o| matches!(o, Output::Close { .. })),
            "{out:?}"
        );
    }
    // Then only pings and challenges: X is closed a minute after its last read, A and B are not.
    let last_read = world.now;
    let mut closed = Vec::new();
    while world.now < last_read + 80_000 {
        world.now += 5_000;
        for connection in [A, B, X] {
            if !closed.contains(&connection) {
                world.request(connection, Body::Ping);
            }
        }
        if closed.is_empty() {
            world.request(X, Body::GetChallenge);
        }
        // The relay asks to be woken no later than the minute's end.
        assert!(
            world
                .relay
                .wakes_at()
                .is_some_and(|at| at <= last_read + 60_000)
                || !closed.is_empty()
        );
        for output in world.relay.tick(world.now) {
            if let Output::Close { connection, code } = output {
                assert_eq!((connection, code), (X, 1001));
                assert!(world.now >= last_read + 60_000);
                closed.push(connection);
            }
        }
    }
    assert_eq!(closed, [X]);
}

#[test]
fn a_device_list_cache_of_no_bytes_still_answers() {
    let mut world = World::with(Settings {
        device_list_cache_bytes: 0,
        ..Settings::new(ORIGIN)
    });
    let Body::Heads { databases } = world.request(
        B,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID],
        },
    ) else {
        panic!("heads")
    };
    assert_eq!(databases.len(), 1);
}
