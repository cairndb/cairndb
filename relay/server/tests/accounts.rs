//! The app's accounts (`spec/sync.md` section 10.4): one limit over all of an account's
//! databases, a device that can still be removed under any limit, and the deletion of an
//! account's data.

mod common;

use cairndb_crypto::{Key, PrivateKeys, make_grant};
use cairndb_relay::{
    Account, BlobUpload, MAX_ACCOUNT_BYTES, Output, Relay, RelayStore, Reserve, Settings,
};
use cairndb_sync::device_list::{Body as EntryBody, Entry, EpochStart, Kind, LastBatch, device_id};
use cairndb_sync::protocol::{
    Body, DatabaseSync, ErrorCode, Message, NewDatabase, Outcome, Value, login,
};
use common::*;
use sha2::{Digest, Sha256};

/// The account whose database the tests use.
const ALICE: &[u8] = b"alice";
/// What grants and snapshot headers may use beyond a limit (section 14).
const RESERVE: u64 = 1 << 20;
const NOTHING: Account = Account {
    used: 0,
    limit: None,
    databases: 0,
};

impl World {
    fn alice(&self) -> Account {
        self.relay.account(ALICE).unwrap()
    }

    fn limit(&mut self, limit: Option<u64>) -> Account {
        self.relay.set_account_limit(ALICE, limit).unwrap()
    }

    fn write(&mut self, connection: u64, number: u64) -> Outcome {
        let keys = if connection == A { &self.a } else { &self.b };
        let id = device_id(&SYNC_ID, &keys.public_keys().fingerprint());
        let body = Body::PutBatches {
            sync_id: SYNC_ID,
            batches: vec![batch(id, number, 1, 0)],
        };
        let Body::Results { results } = self.request(connection, body) else {
            panic!("results");
        };
        results[0].clone()
    }

    fn upload(&mut self, content: &[u8]) -> Result<u64, ErrorCode> {
        let token = self.token(A);
        let address: [u8; 32] = Sha256::digest(content).into();
        let upload = BlobUpload {
            offset: 0,
            size: content.len() as u64,
            bytes: content,
            snapshot: false,
        };
        self.relay
            .put_blob(&token, None, &SYNC_ID, &address, upload, self.now)
    }

    /// A stranger creates the database `sync_id` for `account`.
    fn create_another(&mut self, sync_id: [u8; 16], account: &[u8]) -> Body {
        let new = NewDatabase {
            sync_id,
            identity: &keys(),
            device: keys(),
            device_ids: vec![[1; 16]],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        };
        let sync = DatabaseSync::create(new, &SEEDED).unwrap();
        let list = sync.device_list();
        let head = *list.state().heads().first().unwrap();
        self.request(
            X,
            Body::CreateDatabase {
                sync_id,
                entry: list.entry(&head).unwrap().encode(),
                grants: Vec::new(),
                admission: Some(account.to_vec()),
            },
        )
    }

    /// A removes B and gives itself `grants` grants of the new epoch.
    fn remove_b(&mut self, grants: usize) -> Vec<Outcome> {
        let b = self.b.public_keys().fingerprint();
        let body = EntryBody {
            sync_id: SYNC_ID,
            number: 3,
            parents: vec![Entry::decode(&self.add_b).unwrap().hash()],
            signer: self.a.public_keys().fingerprint(),
            kind: Kind::RemoveDevice {
                device: b,
                cutoffs: [(
                    device_id(&SYNC_ID, &b),
                    LastBatch {
                        number: 0,
                        hash: None,
                    },
                )]
                .into(),
                epoch: Some(EpochStart {
                    epoch: 2,
                    key_check: [0; 32],
                    identity_grant: grant(&self.a, &self.identity, 2),
                }),
            },
        };
        let entry = Entry::sign(body, &self.a, &SEEDED).unwrap().encode();
        let grants = (0..grants).map(|_| grant(&self.a, &self.a, 2)).collect();
        self.append(vec![entry], grants)
    }

    fn append(&mut self, entries: Vec<Vec<u8>>, grants: Vec<Vec<u8>>) -> Vec<Outcome> {
        let body = Body::AppendEntries {
            sync_id: SYNC_ID,
            entries,
            grants,
        };
        let Body::Results { results } = self.request(A, body) else {
            panic!("results");
        };
        results
    }
}

fn grant(maker: &PrivateKeys, to: &PrivateKeys, epoch: u32) -> Vec<u8> {
    let key = Key::from_bytes([1; 32]);
    make_grant(&SYNC_ID, epoch, &key, to.public_keys(), maker, &SEEDED).unwrap()
}

fn full() -> Outcome {
    refused(ErrorCode::QuotaExceeded, Value::Null)
}

#[test]
fn an_account_at_its_limit_reads_everything_and_adds_nothing() {
    let mut world = World::admitted(Settings::new(ORIGIN), Some(ALICE));
    assert_eq!(world.write(A, 1), stored(0));
    let used = world.relay.store().used(&SYNC_ID).unwrap();
    let account = Account {
        used,
        limit: None,
        databases: 1,
    };
    assert_eq!(world.alice(), account);

    // Exactly full, then far over: nothing is deleted, and nothing is added.
    for limit in [used, 10, 0] {
        assert_eq!(world.limit(Some(limit)).limit, Some(limit));
        assert_eq!(world.write(A, 2), full());
        assert_eq!(world.upload(b"file"), Err(ErrorCode::QuotaExceeded));
        assert_eq!(world.alice().used, used);
        let everything = Body::FetchBatches {
            sync_id: SYNC_ID,
            since: [].into(),
            max_bytes: 1 << 20,
        };
        let Body::Batches { batches, .. } = world.request(B, everything) else {
            panic!("batches");
        };
        assert_eq!(batches.len(), 1);
        // Sent again, the batch it holds is stored.
        assert_eq!(world.write(A, 1), stored(1));
    }
    world.limit(None);
    assert_eq!(world.write(A, 2), stored(0));
    assert_eq!(world.upload(b"file"), Ok(4));
}

#[test]
fn one_limit_covers_all_the_databases_of_an_account() {
    let settings = Settings {
        account_bytes: Some(10_000),
        ..Settings::new(ORIGIN)
    };
    let mut world = World::admitted(settings, Some(ALICE));
    assert_eq!(world.alice().limit, Some(10_000), "the default");
    let before = world.alice().used;
    assert_eq!(world.create_another([8; 16], ALICE), Body::Ok);
    assert_eq!(world.alice().databases, 2);
    // Room for one more batch, with what the other database holds.
    let size = batch([0; 16], 1, 1, 0).len() as u64;
    let filler = 10_000 - before - size;
    let mut store = world.relay.store().clone();
    let filler = vec![0; usize::try_from(filler).unwrap()];
    store.put_batch(&[8; 16], &[1; 16], 1, &filler).unwrap();
    let settings = Settings {
        account_bytes: Some(10_000),
        ..Settings::new(ORIGIN)
    };
    world.restart_on(store, settings);
    assert_eq!(world.write(A, 1), stored(0));
    assert_eq!(world.alice().used, 10_000);
    assert_eq!(world.write(A, 2), full());
    // Full: no new database for it, one for another account.
    let refusal = error(ErrorCode::QuotaExceeded);
    assert_eq!(world.create_another([9; 16], ALICE), refusal);
    assert_eq!(world.create_another([9; 16], b"bob"), Body::Ok);
    // Its own limit goes before the default.
    world.limit(Some(20_000));
    assert_eq!(world.write(A, 2), stored(0));
    assert_eq!(world.create_another([10; 16], ALICE), Body::Ok);
}

#[test]
fn an_account_with_a_limit_of_0_gets_no_database() {
    let settings = Settings {
        account_bytes: Some(0),
        ..Settings::new(ORIGIN)
    };
    let mut world = World::with(settings);
    let refusal = error(ErrorCode::QuotaExceeded);
    assert_eq!(world.create_another([8; 16], ALICE), refusal);
    world.limit(Some(1));
    assert_eq!(world.create_another([8; 16], ALICE), Body::Ok);
    // The database with no account has no limit but its own.
    assert_eq!(world.write(A, 1), stored(0));
}

/// A limit far below what is used leaves the whole reserve for a removal and its keys, and no
/// more than the reserve.
#[test]
fn a_device_can_be_removed_whatever_the_limit_and_the_reserve_has_an_end() {
    for limit in [2 << 20, 0] {
        let mut world = World::admitted(Settings::new(ORIGIN), Some(ALICE));
        world.upload(&vec![1; 3 << 20]).unwrap();
        world.limit(Some(limit));
        let used = world.alice().used;
        let results = world.remove_b(8);
        assert!(results.iter().all(|r| *r == stored(0)), "{results:?}");
        // Grants of one epoch to one device have a limit of their own, so fill the reserve in
        // the store.
        let now = world.alice().used - used;
        let size = now / 8;
        let account: [u8; 32] = Sha256::digest(ALICE).into();
        let mut store = world.relay.store().clone();
        assert_eq!(store.account(&account).unwrap().reserve.used, now);
        let used = Reserve {
            used: RESERVE - size,
            limit,
        };
        store.set_account_reserve(&account, used).unwrap();
        // B is removed, so only A logs in again.
        world.relay = Relay::new(Settings::new(ORIGIN), store);
        world.restart();
        world.log_in(A, &world.a.clone());
        let more = |world: &World| grant(&world.a, &world.a, 2);
        let (last, over) = (more(&world), more(&world));
        assert_eq!(world.append(Vec::new(), vec![last]), [stored(0)]);
        assert_eq!(world.append(Vec::new(), vec![over.clone()]), [full()]);
        // The same limit again gives no new reserve; another one does.
        world.limit(Some(limit));
        assert_eq!(world.append(Vec::new(), vec![over.clone()]), [full()]);
        world.limit(Some(limit + 1));
        assert_eq!(world.append(Vec::new(), vec![over]), [stored(0)]);
    }
}

/// A session that comes back with its old expiry, as when a power cut takes the write that
/// ended it, opens nothing to a removed device or for a deleted account: what a token may do is
/// checked against the device list and the database, not only the session.
#[test]
fn an_old_session_opens_nothing_after_a_removal_or_an_accounts_deletion() {
    for deleted in [false, true] {
        let mut world = World::admitted(Settings::new(ORIGIN), Some(ALICE));
        let token = world.token(B);
        let hash = Sha256::digest(token).into();
        let old = world.relay.store().session(&hash).unwrap().unwrap();
        let expected = if deleted {
            world.relay.delete_account(ALICE, world.now).unwrap();
            ErrorCode::UnknownDatabase
        } else {
            world.remove_b(0);
            ErrorCode::DeviceRemoved
        };
        let mut store = world.relay.store().clone();
        assert_ne!(store.session(&hash).unwrap().as_ref(), Some(&old));
        store.put_session(&hash, old).unwrap();
        let mut relay = Relay::new(Settings::new(ORIGIN), store);
        let length = relay.blob_length(&token, None, &SYNC_ID, &[0; 32], world.now);
        assert_eq!(length, Err(expected));
    }
}

#[test]
fn a_deleted_account_is_gone_for_its_devices_and_no_one_else() {
    let mut world = World::admitted(Settings::new(ORIGIN), Some(ALICE));
    world.limit(Some(50_000));
    world.write(A, 1);
    assert_eq!(world.create_another([9; 16], b"bob"), Body::Ok);
    let token = world.token(A);
    let out = world.relay.delete_account(ALICE, world.now).unwrap();
    for connection in [A, B] {
        let goodbye = out.iter().any(|o| {
            matches!(o, Output::Send { to, message } if *to == connection
                && matches!(Message::decode(message).unwrap().body,
                    Body::Goodbye { code, .. } if code == ErrorCode::SessionExpired.code()))
        });
        let closed = out.contains(&Output::Close {
            connection,
            code: 1000,
        });
        assert!(goodbye && closed, "{connection}");
    }
    assert!(
        !out.iter()
            .any(|o| matches!(o, Output::Close { connection, .. } if *connection == X))
    );
    assert_eq!(world.alice(), NOTHING, "its limit too");
    assert_eq!(world.relay.account(b"bob").unwrap().databases, 1);
    let blob = world
        .relay
        .blob_length(&token, None, &SYNC_ID, &[0; 32], world.now);
    assert!(blob.is_err(), "no session is left");
    // The devices' next login tells them; they keep their copies.
    let a = world.a.clone();
    let Body::Challenge { nonce, .. } = world.request(X, Body::GetChallenge) else {
        panic!("a challenge");
    };
    let again = login(&a, ORIGIN, &nonce, &[SYNC_ID], &SEEDED).unwrap();
    assert_eq!(world.request(X, again), error(ErrorCode::UnknownDatabase));
    // Again, or for an account never seen: nothing to do.
    assert_eq!(world.relay.delete_account(ALICE, world.now), Ok(vec![]));
}

#[test]
fn a_limit_too_large_to_keep_is_refused() {
    let mut world = World::new();
    let largest = MAX_ACCOUNT_BYTES;
    assert_eq!(world.limit(Some(largest)).limit, Some(largest));
    let over = world.relay.set_account_limit(ALICE, Some(largest + 1));
    assert_eq!(over, Err(ErrorCode::Malformed));
    assert_eq!(world.alice().limit, Some(largest));
}

/// An account that used its reserve and is within its limit again has the whole reserve, also when
/// a report, which no limit holds back, then takes it past the limit.
#[test]
fn a_reserve_is_whole_again_once_the_account_is_within_its_limit() {
    let mut world = World::admitted(Settings::new(ORIGIN), Some(ALICE));
    let used = world.alice().used;
    let account: [u8; 32] = Sha256::digest(ALICE).into();
    let mut store = world.relay.store().clone();
    let spent = Reserve {
        used: RESERVE,
        limit: used,
    };
    store.set_account_limit(&account, Some(used)).unwrap();
    store.set_account_reserve(&account, spent).unwrap();
    let mut settings = Settings::new(ORIGIN);
    world.restart_on(store.clone(), settings.clone());
    let put = Body::PutReport {
        sync_id: SYNC_ID,
        report: report(&world.a),
    };
    assert_eq!(world.request(A, put), Body::Ok);
    assert!(world.alice().used > used, "past the limit");
    let more = grant(&world.a, &world.a, 1);
    assert_eq!(world.append(Vec::new(), vec![more.clone()]), [stored(0)]);

    // A reserve used past another limit says nothing of this one: the operator lowered the default.
    store.set_account_limit(&account, None).unwrap();
    settings.account_bytes = Some(used - 1);
    world.restart_on(store, settings);
    assert_eq!(world.append(Vec::new(), vec![more]), [stored(0)]);
}
