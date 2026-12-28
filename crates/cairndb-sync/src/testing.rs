//! What the batch and report tests share: hexadecimal from the vectors, keys from their seeds,
//! random sources that give known bytes, and a database's device list over real keys.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use cairndb_crypto::{
    Key, PrivateKeys, PublicKeys, RandomSource, Seeds, database_key_check, make_grant,
};
use serde_json::Value;

use crate::device_list::{
    Body, DeviceId, DeviceList, Entry, EpochStart, Fingerprint, Hash, KeyBytes, Kind, LastBatch,
    device_id,
};
use crate::keys::EpochKeys;

/// The bytes a vector writes as lower-case hexadecimal.
pub(crate) fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().expect("a hexadecimal string");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hexadecimal"))
        .collect()
}

/// The transaction of the vectors with compressed content, 64 bytes, and the same after its
/// length, 68 bytes.
pub(crate) fn repeated_transaction() -> (Vec<u8>, Vec<u8>) {
    let transaction: Vec<u8> = (0..64).map(|i| i * 3 + 1).collect();
    (
        transaction.clone(),
        [&[0, 0, 0, 64], &transaction[..]].concat(),
    )
}

/// The LZ4 block of `once`, 68 bytes, twice, written by hand: 68 literals, a match of 60 bytes
/// from `offset` back, which is 68 unless a vector wants a wrong one, and the last 8 bytes as
/// literals.
pub(crate) fn lz4_repeated(once: &[u8], offset: u16) -> Vec<u8> {
    [
        &[0xff, 68 - 15][..],
        once,
        &offset.to_le_bytes(),
        &[60 - 4 - 15, 8 << 4],
        &once[60..],
    ]
    .concat()
}

/// The LZ4 block of `length` zeros (274 or more), written by hand: one literal, a match of
/// offset 1, and a last sequence that is empty.
pub(crate) fn lz4_run(length: usize) -> Vec<u8> {
    let run = length - 1 - 19;
    let mut block = vec![0x1f, 0, 1, 0];
    block.resize(4 + run / 255, 255);
    block.extend_from_slice(&[u8::try_from(run % 255).unwrap(), 0]);
    block
}

/// Bytes as a vector writes them.
pub(crate) fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, b| {
        write!(text, "{b:02x}").expect("writing to a string");
        text
    })
}

/// Compares a built vector with its `file`. With `CAIRNDB_WRITE_VECTORS` set (natively), it
/// writes the file at `path` under `spec/vectors/` instead: first the fields every vector has
/// (`id`, `description`, `spec`, `kind`), then those of `first`, then the rest; nested objects
/// keep serde's order.
pub(crate) fn check_vector(built: &Value, file: &str, path: &str, first: &[&str]) {
    #[cfg(not(target_family = "wasm"))]
    if std::env::var_os("CAIRNDB_WRITE_VECTORS").is_some() {
        let full = format!("{}/../../spec/vectors/{path}", env!("CARGO_MANIFEST_DIR"));
        std::fs::write(full, ordered(built, first)).unwrap();
        return;
    }
    let _ = first;
    let read: Value = serde_json::from_str(file).unwrap();
    assert!(
        read == *built,
        "{path} is not what the code builds: run with CAIRNDB_WRITE_VECTORS to write it again"
    );
}

/// A vector's text, its fields in the order [`check_vector`] says.
#[cfg(not(target_family = "wasm"))]
fn ordered(vector: &Value, first: &[&str]) -> String {
    let object = vector.as_object().unwrap();
    let first = [&["id", "description", "spec", "kind"], first].concat();
    let rest = object
        .keys()
        .map(String::as_str)
        .filter(|key| !first.contains(key));
    let fields: Vec<String> = first
        .iter()
        .copied()
        .chain(rest)
        .map(|key| {
            let value = serde_json::to_string_pretty(&object[key])
                .unwrap()
                .replace('\n', "\n  ");
            format!("  {}: {value}", Value::from(key))
        })
        .collect();
    format!("{{\n{}\n}}\n", fields.join(",\n"))
}

/// A vector's bytes of a fixed length.
pub(crate) fn hex_array<const N: usize>(value: &Value) -> [u8; N] {
    hex(value).try_into().expect("the length the field names")
}

/// The private keys a vector's `seeds` make.
pub(crate) fn keys_from_seeds(seeds: &Value) -> PrivateKeys {
    let seed = |name: &str| Key::from_bytes(hex_array(&seeds[name]));
    PrivateKeys::from_seeds(&Seeds {
        ed25519: seed("ed25519"),
        mldsa65: seed("mldsa65"),
        xwing: seed("xwing"),
    })
}

/// Gives the bytes it was given, in order, then fails: a signature's 32 zero bytes (the
/// deterministic variant the vectors use) and a seal's nonce.
pub(crate) struct Scripted(RefCell<VecDeque<u8>>);

impl Scripted {
    pub(crate) fn new(parts: &[&[u8]]) -> Self {
        Self(RefCell::new(parts.concat().into()))
    }
}

impl RandomSource for Scripted {
    type Error = ();

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), ()> {
        let mut left = self.0.borrow_mut();
        if left.len() < bytes.len() {
            return Err(());
        }
        for byte in bytes {
            *byte = left.pop_front().expect("checked above");
        }
        Ok(())
    }
}

/// A random source that counts: reproducible, never repeating.
pub(crate) struct Counter(Cell<u64>);

impl Counter {
    pub(crate) fn new() -> Self {
        Self(Cell::new(0))
    }
}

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

/// The sync id of the test world's database.
pub(crate) const SYNC_ID: [u8; 16] = [9; 16];

/// The device id that device A's `create` lists for it.
pub(crate) const A_ID: [u8; 16] = [0xa1; 16];

/// A database's identity and devices A, B and C with real keys, and the entries that make its
/// device list: A created it with the key of epoch 1, `[1; 32]`.
pub(crate) struct World {
    pub(crate) random: Counter,
    pub(crate) identity: PrivateKeys,
    pub(crate) devices: Vec<PrivateKeys>,
}

impl World {
    pub(crate) fn new() -> Self {
        Self::with_devices(3)
    }

    /// A world with `count` devices: `'A'`, `'B'`, `'C'` and then those [`World::at`] names.
    pub(crate) fn with_devices(count: usize) -> Self {
        let random = Counter::new();
        let keys = || PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
        let identity = keys();
        let devices = (0..count).map(|_| keys()).collect();
        Self {
            random,
            identity,
            devices,
        }
    }

    /// Device `'A'`, `'B'` or `'C'`, or another letter in a larger world.
    pub(crate) fn device(&self, name: char) -> &PrivateKeys {
        &self.devices[usize::from(u8::try_from(name).unwrap() - b'A')]
    }

    /// The name of device `index` (0 is `'A'`), as the other helpers take it.
    pub(crate) fn at(index: usize) -> char {
        char::from(b'A' + u8::try_from(index).unwrap())
    }

    /// `signer` adds `device` after `parents`.
    pub(crate) fn add_after(
        &self,
        signer: char,
        device: char,
        number: u64,
        parents: &[&Entry],
    ) -> Entry {
        let kind = Kind::AddDevice {
            device_keys: KeyBytes::of(self.device(device).public_keys()),
        };
        self.sign(self.device(signer), number, parents, kind)
    }

    pub(crate) fn fingerprint(&self, name: char) -> Fingerprint {
        self.device(name).public_keys().fingerprint()
    }

    /// The device id an `addDevice` gives device `name`.
    pub(crate) fn id(&self, name: char) -> DeviceId {
        device_id(&SYNC_ID, &self.fingerprint(name))
    }

    pub(crate) fn epoch_key(epoch: u32) -> Key {
        Key::from_bytes([u8::try_from(epoch).unwrap(); 32])
    }

    pub(crate) fn sign(
        &self,
        signer: &PrivateKeys,
        number: u64,
        parents: &[&Entry],
        kind: Kind,
    ) -> Entry {
        let mut parents: Vec<Hash> = parents.iter().map(|entry| entry.hash()).collect();
        parents.sort_unstable();
        let body = Body {
            sync_id: SYNC_ID,
            number,
            parents,
            signer: signer.public_keys().fingerprint(),
            kind,
        };
        Entry::sign(body, signer, &self.random).unwrap()
    }

    fn identity_grant(&self, epoch: u32, maker: &PrivateKeys) -> Vec<u8> {
        make_grant(
            &SYNC_ID,
            epoch,
            &Self::epoch_key(epoch),
            self.identity.public_keys(),
            maker,
            &self.random,
        )
        .unwrap()
    }

    /// The `create`, by the identity, of A with the id [`A_ID`].
    pub(crate) fn create(&self) -> Entry {
        let kind = Kind::Create {
            suite: 1,
            identity_keys: KeyBytes::of(self.identity.public_keys()),
            device_keys: KeyBytes::of(self.device('A').public_keys()),
            device_ids: vec![A_ID],
            key_check: database_key_check(&Self::epoch_key(1), &SYNC_ID, 1),
            identity_grant: self.identity_grant(1, &self.identity),
        };
        self.sign(&self.identity, 1, &[], kind)
    }

    /// `signer` adds `device`.
    pub(crate) fn add(&self, signer: char, device: char, number: u64, parent: &Entry) -> Entry {
        let kind = Kind::AddDevice {
            device_keys: KeyBytes::of(self.device(device).public_keys()),
        };
        self.sign(self.device(signer), number, &[parent], kind)
    }

    /// `signer` removes `device`, keeping its id's batches up to `last`, and starts `epoch`.
    pub(crate) fn remove(
        &self,
        signer: char,
        device: char,
        last: LastBatch,
        epoch: u32,
        number: u64,
        parent: &Entry,
    ) -> Entry {
        let kind = Kind::RemoveDevice {
            device: self.fingerprint(device),
            cutoffs: [(self.id(device), last)].into(),
            epoch: Some(EpochStart {
                epoch,
                key_check: database_key_check(&Self::epoch_key(epoch), &SYNC_ID, epoch),
                identity_grant: self.identity_grant(epoch, self.device(signer)),
            }),
        };
        self.sign(self.device(signer), number, &[parent], kind)
    }

    /// `signer` starts `epoch` with `key` after `parent`, and grants the key to each of `to`.
    pub(crate) fn rotate(
        &self,
        signer: char,
        epoch: u32,
        key: &Key,
        number: u64,
        parent: &Entry,
        to: &[&PublicKeys],
    ) -> (Entry, Vec<Vec<u8>>) {
        let maker = self.device(signer);
        let grant = |to| make_grant(&SYNC_ID, epoch, key, to, maker, &self.random).unwrap();
        let kind = Kind::Rotate(EpochStart {
            epoch,
            key_check: database_key_check(key, &SYNC_ID, epoch),
            identity_grant: grant(self.identity.public_keys()),
        });
        let grants = to.iter().map(|keys| grant(keys)).collect();
        (self.sign(maker, number, &[parent], kind), grants)
    }

    /// The identity resets the list after `parent`, keeping A only and cutting `device`'s id
    /// off before its first batch, and starts `epoch`.
    pub(crate) fn reset(&self, device: char, epoch: u32, number: u64, parent: &Entry) -> Entry {
        self.reset_keeping(&['A'], device, epoch, number, parent)
    }

    /// As [`World::reset`], keeping the devices `keep`.
    pub(crate) fn reset_keeping(
        &self,
        keep: &[char],
        device: char,
        epoch: u32,
        number: u64,
        parent: &Entry,
    ) -> Entry {
        let mut keep: Vec<Fingerprint> = keep.iter().map(|&d| self.fingerprint(d)).collect();
        keep.sort_unstable();
        let kind = Kind::Reset {
            keep,
            cutoffs: [(
                self.id(device),
                LastBatch {
                    number: 0,
                    hash: None,
                },
            )]
            .into(),
            epoch: EpochStart {
                epoch,
                key_check: database_key_check(&Self::epoch_key(epoch), &SYNC_ID, epoch),
                identity_grant: self.identity_grant(epoch, &self.identity),
            },
        };
        self.sign(&self.identity, number, &[parent], kind)
    }

    /// A device list that holds `entries`, in order.
    pub(crate) fn list(&self, entries: &[&Entry]) -> DeviceList {
        let mut list = DeviceList::new(SYNC_ID, self.identity.public_keys().fingerprint());
        for entry in entries {
            list.receive(&entry.encode()).unwrap();
        }
        list
    }

    /// The keys of `epochs`.
    pub(crate) fn keys(epochs: &[u32]) -> EpochKeys {
        let mut keys = EpochKeys::new(SYNC_ID);
        for &epoch in epochs {
            keys.insert(epoch, Self::epoch_key(epoch));
        }
        keys
    }
}
