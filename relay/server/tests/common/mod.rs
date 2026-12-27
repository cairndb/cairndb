//! What the tests of the relay's logic share: a relay in memory holding a database that A
//! created and to which A added B, real keys and signatures, and seeded random bytes.

#![allow(dead_code, reason = "each test file uses part of it")]

use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;

use cairndb_crypto::{Key, PrivateKeys, RandomSource, Seeds, make_grant};
use cairndb_relay::{MemoryStore, Output, Relay, Settings};
use cairndb_sync::batch::Header;
use cairndb_sync::device_list::{Body as EntryBody, Entry, KeyBytes, Kind, device_id};
use cairndb_sync::protocol::{
    Body, DatabaseSync, ErrorCode, Message, NewDatabase, Outcome, Value, login,
};

/// `SplitMix64`, seeded: the same keys and nonces on every run.
pub struct Random(pub Cell<u64>);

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
pub const SEEDED: RandomRef = RandomRef;

/// Borrows the thread's [`Random`].
#[derive(Clone, Copy)]
pub struct RandomRef;

impl RandomSource for RandomRef {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        RANDOM.with(|random| random.fill_random(bytes))
    }
}

pub const ORIGIN: &str = "https://relay.example.org";
pub const SYNC_ID: [u8; 16] = [7; 16];

/// A relay holding a database that A created and to which A added B.
pub struct World {
    pub relay: Relay<MemoryStore>,
    pub a: Rc<PrivateKeys>,
    pub b: Rc<PrivateKeys>,
    /// The identity's keys.
    pub identity: Rc<PrivateKeys>,
    pub add_b: Vec<u8>,
    pub now: u64,
    pub next_id: u32,
}

/// Connection ids: A's, B's, and a stranger's.
pub const A: u64 = 1;
pub const B: u64 = 2;
pub const X: u64 = 3;

pub fn keys() -> PrivateKeys {
    PrivateKeys::from_seeds(&Seeds::generate(&SEEDED).unwrap())
}

impl World {
    pub fn new() -> Self {
        Self::with(Settings::new(ORIGIN))
    }

    pub fn with(settings: Settings) -> Self {
        Self::admitted(settings, None)
    }

    /// As [`World::with`], the database created with `admission`, which it is counted under.
    pub fn admitted(settings: Settings, admission: Option<&[u8]>) -> Self {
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
            identity: Rc::new(identity),
            now: 1_000_000,
            next_id: 0,
        };
        world.connect();
        let created = world.request(
            A,
            Body::CreateDatabase {
                sync_id: SYNC_ID,
                entry: create,
                grants: Vec::new(),
                admission: admission.map(<[u8]>::to_vec),
            },
        );
        assert_eq!(created, Body::Ok);
        world.log_in(A, &world.a.clone());
        world.add_b = world.add_device(&world.a.clone(), &world.b.clone(), 2, create_hash);
        world.log_in(B, &world.b.clone());
        world
    }

    /// The relay stops and starts again on its store, and the devices connect again.
    pub fn restart(&mut self) {
        self.relay = Relay::new(Settings::new(ORIGIN), self.relay.store().clone());
        self.connect();
    }

    /// The relay starts again with `settings` on `store`; A and B log in.
    pub fn restart_on(&mut self, store: MemoryStore, settings: Settings) {
        self.relay = Relay::new(settings, store);
        self.connect();
        self.log_in(A, &self.a.clone());
        self.log_in(B, &self.b.clone());
    }

    /// Opens the connections, none logged in.
    fn connect(&mut self) {
        for (connection, last) in [(A, 1), (B, 2), (X, 3)] {
            let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, last));
            self.relay
                .connect(connection, address, None, self.now, &SEEDED)
                .unwrap();
        }
    }

    /// Sends `body` from `connection` and returns the reply.
    pub fn request(&mut self, connection: u64, body: Body) -> Body {
        self.next_id += 1;
        let bytes = Message::new(self.next_id, body).encode();
        let out = self.relay.receive(connection, &bytes, self.now, &SEEDED);
        reply(&out, connection, self.next_id).expect("a reply")
    }

    pub fn log_in(&mut self, connection: u64, keys: &PrivateKeys) {
        let Body::Challenge { nonce, .. } = self.request(connection, Body::GetChallenge) else {
            panic!("a challenge");
        };
        let body = login(keys, ORIGIN, &nonce, &[SYNC_ID], &SEEDED).unwrap();
        let reply = self.request(connection, body);
        assert!(matches!(reply, Body::LoginResult { .. }), "{reply:?}");
    }

    /// `signer` adds `device` after `parent`, with a grant of epoch 1; returns the entry.
    pub fn add_device(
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

    pub fn token(&mut self, connection: u64) -> [u8; 32] {
        let keys = if connection == A {
            self.a.clone()
        } else {
            self.b.clone()
        };
        let Body::Challenge { nonce, .. } = self.request(connection, Body::GetChallenge) else {
            panic!("a challenge");
        };
        let body = login(&keys, ORIGIN, &nonce, &[SYNC_ID], &SEEDED).unwrap();
        let Body::LoginResult { token, .. } = self.request(connection, body) else {
            panic!("a login");
        };
        token
    }
}

pub fn add_entry(
    signer: &PrivateKeys,
    device: &PrivateKeys,
    number: u64,
    parent: [u8; 32],
) -> Vec<u8> {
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

/// A report of the device of `keys` as the relay reads it, which is its clear header: filler stands
/// for the seal.
pub fn report(keys: &PrivateKeys) -> Vec<u8> {
    let mut report = vec![0x04, 0, 1];
    report.extend(SYNC_ID);
    report.extend(1_u32.to_be_bytes());
    report.extend(keys.public_keys().fingerprint());
    report.extend(1_u64.to_be_bytes());
    report.extend([7; 200]);
    report
}

pub fn reply(out: &[Output], connection: u64, id: u32) -> Option<Body> {
    out.iter().find_map(|o| match o {
        Output::Send { to, message } if *to == connection => Message::decode(message)
            .ok()
            .filter(|m| m.request_id == id)
            .map(|m| m.body),
        _ => None,
    })
}

pub fn stored(again: u64) -> Outcome {
    Outcome {
        code: 0,
        value: Value::Uint(again),
    }
}

pub fn refused(code: ErrorCode, value: Value) -> Outcome {
    Outcome {
        code: code.code(),
        value,
    }
}

pub fn error(code: ErrorCode) -> Body {
    Body::Error {
        code: code.code(),
        value: Value::Null,
    }
}

/// A sealed batch as the relay sees it: the clear header, then filler for the seal.
pub fn batch(device: [u8; 16], number: u64, epoch: u32, fill: u8) -> Vec<u8> {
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
