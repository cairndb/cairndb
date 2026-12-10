//! A device list taking in real entries, signed with real keys and carrying real grants: the
//! checks of `spec/sync.md` 6.2 in their order, entries that wait for their parents, and the
//! same state whatever order the entries arrive in.

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{
    Key, PrivateKeys, PublicKeys, RandomSource, Seeds, database_key_check, make_grant,
};
use cairndb_sync::Error;
use cairndb_sync::device_list::{
    Body, DeviceList, Entry, EpochStart, Fingerprint, Hash, KeyBytes, Kind, LastBatch, Waiting,
    device_id,
};

const SYNC_ID: [u8; 16] = [9; 16];

/// A random source that counts: reproducible, never repeating.
struct Counter(Cell<u64>);

impl RandomSource for Counter {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        for chunk in bytes.chunks_mut(8) {
            let n = self.0.get() + 1;
            self.0.set(n);
            chunk.copy_from_slice(&n.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

struct World {
    random: Counter,
    identity: PrivateKeys,
    devices: BTreeMap<char, PrivateKeys>,
}

impl World {
    fn new() -> Self {
        let random = Counter(Cell::new(0));
        let identity = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
        let devices = ['A', 'B', 'C']
            .into_iter()
            .map(|name| {
                (
                    name,
                    PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap()),
                )
            })
            .collect();
        Self {
            random,
            identity,
            devices,
        }
    }

    fn identity_fingerprint(&self) -> Fingerprint {
        self.identity.public_keys().fingerprint()
    }

    fn public(&self, device: char) -> &PublicKeys {
        self.devices[&device].public_keys()
    }

    fn fingerprint(&self, device: char) -> Fingerprint {
        self.public(device).fingerprint()
    }

    /// The private keys of a signer: `'I'` for the identity.
    fn private(&self, signer: char) -> &PrivateKeys {
        if signer == 'I' {
            &self.identity
        } else {
            &self.devices[&signer]
        }
    }

    /// An epoch's fields, its grant made by `signer` to `recipient` (the identity, normally).
    fn epoch(&self, epoch: u32, signer: char, recipient: &PublicKeys) -> EpochStart {
        let key = Key::from_bytes([u8::try_from(epoch).unwrap(); 32]);
        let grant = make_grant(
            &SYNC_ID,
            epoch,
            &key,
            recipient,
            self.private(signer),
            &self.random,
        )
        .unwrap();
        EpochStart {
            epoch,
            key_check: database_key_check(&key, &SYNC_ID, epoch),
            identity_grant: grant,
        }
    }

    fn sign(&self, signer: char, number: u64, parents: &[&Entry], kind: Kind) -> Entry {
        let mut parents: Vec<Hash> = parents.iter().map(|entry| entry.hash()).collect();
        parents.sort_unstable();
        let body = Body {
            sync_id: SYNC_ID,
            number,
            parents,
            signer: self.private(signer).public_keys().fingerprint(),
            kind,
        };
        Entry::sign(body, self.private(signer), &self.random).unwrap()
    }

    fn create(&self) -> Entry {
        let a = self.fingerprint('A');
        let kind = Kind::Create {
            suite: 1,
            identity_keys: KeyBytes::of(self.identity.public_keys()),
            device_keys: KeyBytes::of(self.public('A')),
            device_ids: vec![device_id(&SYNC_ID, &a)],
            key_check: database_key_check(&Key::from_bytes([1; 32]), &SYNC_ID, 1),
            identity_grant: make_grant(
                &SYNC_ID,
                1,
                &Key::from_bytes([1; 32]),
                self.identity.public_keys(),
                &self.identity,
                &self.random,
            )
            .unwrap(),
        };
        self.sign('I', 1, &[], kind)
    }

    fn add(&self, signer: char, device: char, number: u64, parent: &Entry) -> Entry {
        let kind = Kind::AddDevice {
            device_keys: KeyBytes::of(self.public(device)),
        };
        self.sign(signer, number, &[parent], kind)
    }

    fn rotate(&self, signer: char, epoch: u32, number: u64, parent: &Entry) -> Entry {
        let kind = Kind::Rotate(self.epoch(epoch, signer, self.identity.public_keys()));
        self.sign(signer, number, &[parent], kind)
    }

    fn list(&self) -> DeviceList {
        DeviceList::new(SYNC_ID, self.identity_fingerprint())
    }
}

#[test]
fn entries_in_any_order_give_one_state() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('B', 'C', 3, &add_b);
    let rotate = world.rotate('A', 2, 4, &add_c);
    let entries = [&create, &add_b, &add_c, &rotate];

    let mut in_order = world.list();
    for entry in entries {
        let receipt = in_order.receive(&entry.encode()).unwrap();
        assert_eq!(receipt.kept, vec![entry.hash()]);
    }
    let state = in_order.state();
    let current: Vec<Fingerprint> = ['A', 'B', 'C'].map(|d| world.fingerprint(d)).into();
    assert_eq!(state.current().iter().copied().collect::<Vec<_>>(), {
        let mut sorted = current.clone();
        sorted.sort_unstable();
        sorted
    });
    assert_eq!(state.epoch().unwrap().number, 2);
    assert_eq!(state.epoch().unwrap().entry, rotate.hash());
    assert_eq!(state.heads(), &BTreeSet::from([rotate.hash()]));
    let c_ids = &state.current_device_ids()[&world.fingerprint('C')];
    assert_eq!(c_ids, &vec![device_id(&SYNC_ID, &world.fingerprint('C'))]);
    assert!(in_order.public_keys(&world.fingerprint('C')).is_some());

    // Backwards: each entry waits for its parent, and the create lets them all in.
    let mut backwards = world.list();
    for entry in entries.iter().rev().take(3) {
        let receipt = backwards.receive(&entry.encode()).unwrap();
        assert_eq!(receipt.waiting, Some(Waiting::Aside));
    }
    assert_eq!(
        backwards.missing_parents().into_iter().collect::<Vec<_>>(),
        [create.hash()]
    );
    let receipt = backwards.receive(&create.encode()).unwrap();
    assert_eq!(receipt.kept.len(), 4);
    assert_eq!(receipt.refused, []);
    assert!(backwards.missing_parents().is_empty());
    assert_eq!(backwards.state(), in_order.state());

    // An entry already held changes nothing.
    let again = backwards.receive(&rotate.encode()).unwrap();
    assert!(again.kept.is_empty() && again.waiting.is_none());
}

#[test]
fn refusals_follow_the_checks_of_6_2() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let mut list = world.list();
    list.receive(&create.encode()).unwrap();
    list.receive(&add_b.encode()).unwrap();

    // A signature that does not check; the same body correctly signed is still taken.
    let rotate = world.rotate('B', 2, 3, &add_b);
    let mut bytes = rotate.encode();
    let end = bytes.len() - 1;
    bytes[end] ^= 1;
    assert_eq!(list.receive(&bytes), Err(Error::BadSignature));
    // Signed by another device than the one it names.
    let forged = Entry::sign(rotate.body().clone(), world.private('A'), &world.random).unwrap();
    assert_eq!(list.receive(&forged.encode()), Err(Error::BadSignature));
    list.receive(&rotate.encode()).unwrap();

    // Another database's entry.
    let other = DeviceList::new([8; 16], world.identity_fingerprint());
    assert_eq!(other.state().current().len(), 0);
    let mut other = other;
    assert_eq!(other.receive(&create.encode()), Err(Error::InvalidEntry));

    // A create by another identity than the one given.
    let mut stranger = DeviceList::new(SYNC_ID, world.fingerprint('C'));
    assert_eq!(stranger.receive(&create.encode()), Err(Error::InvalidEntry));

    // An epoch whose identity grant goes to someone else, and entries built on it: one that
    // waited for it is refused with it, one that comes after is refused on arrival.
    let kind = Kind::Rotate(world.epoch(3, 'A', world.public('C')));
    let bad_grant = world.sign('A', 4, &[&rotate], kind);
    let waited = world.add('A', 'C', 5, &bad_grant);
    let receipt = list.receive(&waited.encode()).unwrap();
    assert_eq!(receipt.waiting, Some(Waiting::Aside));
    assert_eq!(list.missing_parents().len(), 1);
    assert_eq!(list.receive(&bad_grant.encode()), Err(Error::InvalidEntry));
    assert!(list.missing_parents().is_empty());
    assert_eq!(list.receive(&waited.encode()), Err(Error::InvalidEntry));
    let on_top = world.rotate('A', 3, 5, &bad_grant);
    assert_eq!(list.receive(&on_top.encode()), Err(Error::InvalidEntry));

    // A grant of another epoch than the entry's.
    let mut wrong_epoch = world.epoch(3, 'A', world.identity.public_keys());
    wrong_epoch.identity_grant = world
        .epoch(4, 'A', world.identity.public_keys())
        .identity_grant;
    let wrong = world.sign('A', 4, &[&rotate], Kind::Rotate(wrong_epoch));
    assert_eq!(list.receive(&wrong.encode()), Err(Error::InvalidEntry));

    // A removes B; B's later entry on the removal is from a device removed there.
    let b = world.fingerprint('B');
    let mut cutoffs = BTreeMap::new();
    cutoffs.insert(
        device_id(&SYNC_ID, &b),
        LastBatch {
            number: 0,
            hash: None,
        },
    );
    let remove = world.sign(
        'A',
        4,
        &[&rotate],
        Kind::RemoveDevice {
            device: b,
            cutoffs,
            epoch: Some(world.epoch(3, 'A', world.identity.public_keys())),
        },
    );
    list.receive(&remove.encode()).unwrap();
    assert!(list.state().removed().contains(&b));
    let late = world.add('B', 'C', 5, &remove);
    assert_eq!(list.receive(&late.encode()), Err(Error::DeviceRemoved));

    // A device no ancestor adds signs: no keys there check its signature, for any copy. The
    // refusal is not kept (anyone can make such entries), so an entry built on it waits, and is
    // refused with it when it comes again.
    let unknown = world.add('C', 'C', 5, &remove);
    assert_eq!(list.receive(&unknown.encode()), Err(Error::BadSignature));
    let after_unknown = world.rotate('A', 4, 6, &unknown);
    let receipt = list.receive(&after_unknown.encode()).unwrap();
    assert_eq!(receipt.waiting, Some(Waiting::Aside));
    assert_eq!(list.receive(&unknown.encode()), Err(Error::BadSignature));
    assert!(list.missing_parents().is_empty());

    // A parent that comes before another parent is not a head.
    let mut body = world.rotate('A', 4, 5, &remove).body().clone();
    body.parents = vec![add_b.hash(), remove.hash()];
    body.parents.sort_unstable();
    let not_heads = Entry::sign(body, world.private('A'), &world.random).unwrap();
    assert_eq!(list.receive(&not_heads.encode()), Err(Error::InvalidEntry));

    // Parents out of order.
    let mut body = world.rotate('A', 4, 5, &remove).body().clone();
    body.parents = vec![add_b.hash(), remove.hash()];
    body.parents.sort_unstable();
    body.parents.reverse();
    let unsorted = Entry::sign(body, world.private('A'), &world.random).unwrap();
    assert_eq!(list.receive(&unsorted.encode()), Err(Error::InvalidEntry));

    assert_eq!(list.receive(&[0x80]), Err(Error::Malformed));
}

/// `[1, body, signature]` in deterministic CBOR, for entries whose signature is never checked.
fn wrap(body: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut out = vec![0x83, 0x01];
    for bytes in [body, signature] {
        // Byte strings of these entries are from 24 to 65,535 bytes long.
        if let Ok(length) = u8::try_from(bytes.len()) {
            out.extend([0x58, length]);
        } else {
            out.push(0x59);
            out.extend(u16::try_from(bytes.len()).unwrap().to_be_bytes());
        }
        out.extend(bytes);
    }
    out
}

#[test]
fn refusals_reach_what_waits_on_them() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let mut list = world.list();
    list.receive(&create.encode()).unwrap();

    // An entry with lists out of order is refused on arrival, before it would wait.
    let mut body = world.rotate('A', 2, 3, &add_b).body().clone();
    body.parents = vec![[0xff; 32], add_b.hash()];
    let unsorted = Entry::sign(body, world.private('A'), &world.random).unwrap();
    assert_eq!(list.receive(&unsorted.encode()), Err(Error::InvalidEntry));

    // An add whose keys fail encryption.md section 7 (an Ed25519 key of small order), and an
    // entry built on it that arrived first: the add's refusal takes the waiting entry with it.
    let mut keys = KeyBytes::of(world.public('C'));
    keys.ed25519 = [0; 32];
    let bad_keys = world.sign('A', 2, &[&create], Kind::AddDevice { device_keys: keys });
    let waits = world.rotate('A', 2, 3, &bad_keys);
    let receipt = list.receive(&waits.encode()).unwrap();
    assert_eq!(receipt.waiting, Some(Waiting::Aside));
    assert_eq!(list.receive(&bad_keys.encode()), Err(Error::InvalidEntry));
    assert!(list.missing_parents().is_empty());

    // A copy with a bad signature waits beside the true one and cannot push it out.
    let rotate = world.rotate('B', 2, 3, &add_b);
    let mut forged = rotate.encode();
    let end = forged.len() - 1;
    forged[end] ^= 1;
    assert_eq!(list.receive(&forged).unwrap().waiting, Some(Waiting::Aside));
    assert_eq!(
        list.receive(&rotate.encode()).unwrap().waiting,
        Some(Waiting::Aside)
    );
    let receipt = list.receive(&add_b.encode()).unwrap();
    assert!(receipt.kept.contains(&rotate.hash()));
    assert_eq!(list.state().epoch().unwrap().entry, rotate.hash());
}

#[test]
fn refusals_do_not_depend_on_the_order() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let rotate = world.rotate('B', 2, 3, &add_b);
    let kind = Kind::Rotate(world.epoch(2, 'A', world.public('C')));
    let bad_grant = world.sign('A', 3, &[&add_b], kind);
    let on_bad = world.add('A', 'C', 4, &bad_grant);
    let add_c = world.add('A', 'C', 4, &rotate);
    let entries = [&create, &add_b, &rotate, &bad_grant, &on_bad, &add_c];

    let mut states = Vec::new();
    let mut order: Vec<usize> = (0..entries.len()).collect();
    for round in 0..12_usize {
        // A different order each round: rotate, and swap a pair.
        order.rotate_left(round % entries.len());
        order.swap(round % entries.len(), (round * 7 + 3) % entries.len());
        let mut list = world.list();
        let mut refused = std::collections::BTreeSet::new();
        for &i in &order {
            match list.receive(&entries[i].encode()) {
                Ok(receipt) => refused.extend(receipt.refused.iter().map(|(hash, _)| *hash)),
                Err(_) => {
                    refused.insert(entries[i].hash());
                }
            }
        }
        // `on_bad` may have been refused with `bad_grant` without a report of its own.
        refused.insert(on_bad.hash());
        assert!(refused.contains(&bad_grant.hash()), "order {order:?}");
        assert_eq!(refused.len(), 2, "order {order:?}");
        assert!(list.missing_parents().is_empty());
        states.push(list.state().clone());
    }
    assert!(states.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(states[0].current().len(), 3);
}

#[test]
fn waiting_entries_are_limited() {
    use cairndb_sync::device_list::{MAX_ASIDE_BYTES, MAX_ASIDE_ENTRIES};

    let world = World::new();
    let create = world.create();
    let signature = vec![0; 3373];
    // Bodies waiting for parent `n`: a small one (a device leaving by itself) and a large one
    // (a rotation, with its grant).
    let leaving = |n: usize| Body {
        sync_id: SYNC_ID,
        number: 2,
        parents: vec![parent(n)],
        signer: world.fingerprint('A'),
        kind: Kind::RemoveDevice {
            device: world.fingerprint('A'),
            cutoffs: BTreeMap::new(),
            epoch: None,
        },
    };
    let mut rotation = world.rotate('A', 2, 2, &create).body().clone();

    // By count: 4,096 small entries wait, the next is dropped.
    let mut list = world.list();
    for n in 0..=MAX_ASIDE_ENTRIES {
        let receipt = list
            .receive(&wrap(&leaving(n).encode(), &signature))
            .unwrap();
        let want = if n < MAX_ASIDE_ENTRIES {
            Waiting::Aside
        } else {
            Waiting::Dropped
        };
        assert_eq!(receipt.waiting, Some(want), "entry {n}");
    }
    assert_eq!(list.missing_parents().len(), MAX_ASIDE_ENTRIES);

    // By size: rotations fill 16 MiB before 4,096 entries.
    let mut list = world.list();
    let mut size = 0;
    for n in 0.. {
        rotation.parents = vec![parent(n)];
        let bytes = wrap(&rotation.encode(), &signature);
        let receipt = list.receive(&bytes).unwrap();
        size += bytes.len();
        if size > MAX_ASIDE_BYTES {
            assert_eq!(receipt.waiting, Some(Waiting::Dropped), "entry {n}");
            break;
        }
        assert_eq!(receipt.waiting, Some(Waiting::Aside), "entry {n}");
    }
}

#[test]
fn the_identity_is_never_added_as_a_device() {
    let world = World::new();
    let create = world.create();
    let add_identity = world.sign(
        'A',
        2,
        &[&create],
        Kind::AddDevice {
            device_keys: KeyBytes::of(world.identity.public_keys()),
        },
    );
    let mut list = world.list();
    list.receive(&create.encode()).unwrap();
    assert_eq!(
        list.receive(&add_identity.encode()),
        Err(Error::InvalidEntry)
    );
}

#[test]
fn waiting_entries_expire_after_three_exchanges() {
    use cairndb_sync::device_list::MAX_ASIDE_EXCHANGES;

    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let mut list = world.list();

    // An entry waits through two exchanges, and is kept when its parent comes in the third.
    assert_eq!(
        list.receive(&add_b.encode()).unwrap().waiting,
        Some(Waiting::Aside)
    );
    for _ in 1..MAX_ASIDE_EXCHANGES {
        assert_eq!(list.end_exchange(), 0);
    }
    let receipt = list.receive(&create.encode()).unwrap();
    assert_eq!(receipt.kept, vec![create.hash(), add_b.hash()]);

    // One whose parent never comes is dropped at the end of the third exchange it waited
    // through, and its slot is free again.
    let orphan = world.add('B', 'C', 9, &world.rotate('A', 2, 8, &add_b));
    assert_eq!(
        list.receive(&orphan.encode()).unwrap().waiting,
        Some(Waiting::Aside)
    );
    for _ in 1..MAX_ASIDE_EXCHANGES {
        assert_eq!(list.end_exchange(), 0);
    }
    assert_eq!(list.missing_parents().len(), 1);
    assert_eq!(list.end_exchange(), 1);
    assert!(list.missing_parents().is_empty());
}

#[test]
fn a_long_chain_received_backwards_is_kept_at_once() {
    let world = World::new();
    let mut chain = vec![world.create()];
    for epoch in 2..=40 {
        let number = u64::from(epoch);
        chain.push(world.rotate('A', epoch, number, chain.last().unwrap()));
    }
    let mut list = world.list();
    for entry in chain.iter().skip(1).rev() {
        assert_eq!(
            list.receive(&entry.encode()).unwrap().waiting,
            Some(Waiting::Aside)
        );
    }
    let receipt = list.receive(&chain[0].encode()).unwrap();
    let hashes: Vec<Hash> = chain.iter().map(Entry::hash).collect();
    assert_eq!(receipt.kept, hashes);
    assert_eq!(list.state().epoch().unwrap().number, 40);
}

/// A parent hash that no list holds.
fn parent(n: usize) -> Hash {
    let mut parent = [0; 32];
    parent[..8].copy_from_slice(&u64::try_from(n).unwrap().to_be_bytes());
    parent
}
