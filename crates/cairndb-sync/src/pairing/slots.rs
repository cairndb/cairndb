//! What goes in a pairing mailbox's slots (`spec/sync.md` sections 9.1 and 9.2): bodies with a
//! MAC for scanned codes, commitments and their openings for typed codes, the payloads each
//! side sends, and the comparison code.

use std::collections::BTreeMap;

use cairndb_crypto::{
    HashLabel, Key, check_values_match, labelled_hash, pairing_mac, verify_pairing_mac,
};

use crate::cbor::Item;
use crate::device_list::{DeviceId, Fingerprint, Hash, KeyBytes, SyncId};
use crate::error::Error;

/// The largest body of a mailbox slot: 16 KiB (`spec/sync.md` section 14). Also the most a
/// `mailboxPut` or `mailboxBody` message may carry.
pub const MAX_MAILBOX_BYTES: usize = 16 << 10;

/// A scanned code's slot body: the CBOR `[payload, mac]`, with
/// `mac = HMAC-SHA-256(macKey, slot || payload)` (9.1).
#[must_use]
pub fn slot_body(mac_key: &Key, slot: u8, payload: &[u8]) -> Vec<u8> {
    Item::Array(vec![
        Item::Bytes(payload.to_vec()),
        Item::Bytes(pairing_mac(mac_key, slot, payload).to_vec()),
    ])
    .encode()
}

/// The payload of a scanned code's slot body, if the body is in its form and its MAC checks,
/// compared in constant time. `None` otherwise: the body is ignored (9.1).
#[must_use]
pub fn open_slot_body(mac_key: &Key, slot: u8, body: &[u8]) -> Option<Vec<u8>> {
    let (payload, mac) = pair(body)?;
    verify_pairing_mac(mac_key, slot, &payload, &mac).then_some(payload)
}

/// A typed code's commitment: `H("pairing-commit", payload || r)` (9.2).
#[must_use]
pub fn commitment(payload: &[u8], r: &[u8; 32]) -> Hash {
    labelled_hash(HashLabel::PairingCommit, &[payload, r].concat())
}

/// A typed code's opening of a commitment: the CBOR `[payload, r]` (9.2 steps 3 and 4).
#[must_use]
pub fn opening(payload: &[u8], r: &[u8; 32]) -> Vec<u8> {
    Item::Array(vec![Item::Bytes(payload.to_vec()), Item::Bytes(r.to_vec())]).encode()
}

/// The payload and random value of an opening, if it is in its form and matches `commitment`,
/// compared in constant time. `None` otherwise.
#[must_use]
pub fn open_commitment(body: &[u8], committed: &Hash) -> Option<(Vec<u8>, [u8; 32])> {
    let (payload, r) = pair(body)?;
    let r: [u8; 32] = r.try_into().ok()?;
    check_values_match(&commitment(&payload, &r), committed).then_some((payload, r))
}

/// The comparison code both sides show (9.2 step 6): the first four bytes of
/// `H("pairing-code", commitN || commitE || rN || rE)` as a big-endian number, modulo
/// 1,000,000, as six digits with leading zeros.
#[must_use]
pub fn comparison_code(
    commit_new: &Hash,
    commit_existing: &Hash,
    r_new: &[u8; 32],
    r_existing: &[u8; 32],
) -> String {
    let hash = labelled_hash(
        HashLabel::PairingCode,
        &[&commit_new[..], commit_existing, r_new, r_existing].concat(),
    );
    let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) % 1_000_000;
    format!("{number:06}")
}

/// The new device's payload, for both kinds of code: the CBOR `[deviceKeys]`.
#[must_use]
pub fn device_payload(keys: &KeyBytes) -> Vec<u8> {
    Item::Array(vec![keys.to_item()]).encode()
}

/// The keys of a new device's payload, in their form. They are checked as an entry's are (6.2)
/// before they are added.
///
/// # Errors
///
/// [`Error::Malformed`] when the payload is not in its form.
pub fn read_device_payload(payload: &[u8]) -> Result<KeyBytes, Error> {
    let Item::Array(items) = Item::decode(payload).map_err(|_| Error::Malformed)? else {
        return Err(Error::Malformed);
    };
    let [keys] = <[Item; 1]>::try_from(items).map_err(|_| Error::Malformed)?;
    KeyBytes::from_item(&keys)
}

/// A scanned code's answer, in slot 2 (9.1 step 2): the hash of the `addDevice` that adds the
/// new device, and the current device's batch vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// The hash of the `addDevice`.
    pub add_entry: Hash,
    /// The batch vector of the device that added it.
    pub held: BTreeMap<DeviceId, u64>,
}

impl Answer {
    /// The CBOR `[addEntry, held]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        Item::Array(vec![
            Item::Bytes(self.add_entry.to_vec()),
            vector(&self.held),
        ])
        .encode()
    }

    /// Reads an answer.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] when it is not in its form.
    pub fn read(payload: &[u8]) -> Result<Self, Error> {
        let Item::Array(items) = Item::decode(payload).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let [add_entry, held] = <[Item; 2]>::try_from(items).map_err(|_| Error::Malformed)?;
        Ok(Self {
            add_entry: fixed(&add_entry)?,
            held: read_vector(held)?,
        })
    }
}

/// A typed code's facts from the current device (9.2 step 2, `payloadE`): the sync id, the
/// identity's fingerprint and its batch vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The identity's fingerprint.
    pub identity: Fingerprint,
    /// The batch vector of the current device.
    pub held: BTreeMap<DeviceId, u64>,
}

impl Facts {
    /// The CBOR `[syncId, identity, held]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        Item::Array(vec![
            Item::Bytes(self.sync_id.to_vec()),
            Item::Bytes(self.identity.to_vec()),
            vector(&self.held),
        ])
        .encode()
    }

    /// Reads the facts.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] when they are not in their form.
    pub fn read(payload: &[u8]) -> Result<Self, Error> {
        let Item::Array(items) = Item::decode(payload).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let [sync_id, identity, held] =
            <[Item; 3]>::try_from(items).map_err(|_| Error::Malformed)?;
        Ok(Self {
            sync_id: fixed(&sync_id)?,
            identity: fixed(&identity)?,
            held: read_vector(held)?,
        })
    }
}

/// The two byte strings of a CBOR array of two, if the body is one and within a slot's 16 KiB
/// (section 14).
fn pair(body: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if body.len() > MAX_MAILBOX_BYTES {
        return None;
    }
    let Ok(Item::Array(items)) = Item::decode(body) else {
        return None;
    };
    match <[Item; 2]>::try_from(items).ok()? {
        [Item::Bytes(first), Item::Bytes(second)] => Some((first, second)),
        _ => None,
    }
}

fn vector(held: &BTreeMap<DeviceId, u64>) -> Item {
    Item::Map(
        held.iter()
            .map(|(id, n)| (Item::Bytes(id.to_vec()), Item::Unsigned(*n)))
            .collect(),
    )
}

fn read_vector(item: Item) -> Result<BTreeMap<DeviceId, u64>, Error> {
    let Item::Map(pairs) = item else {
        return Err(Error::Malformed);
    };
    pairs
        .into_iter()
        .map(|(id, n)| match n {
            Item::Unsigned(n) => Ok((fixed(&id)?, n)),
            _ => Err(Error::Malformed),
        })
        .collect()
}

fn fixed<const N: usize>(item: &Item) -> Result<[u8; N], Error> {
    match item {
        Item::Bytes(bytes) => bytes.as_slice().try_into().map_err(|_| Error::Malformed),
        _ => Err(Error::Malformed),
    }
}
