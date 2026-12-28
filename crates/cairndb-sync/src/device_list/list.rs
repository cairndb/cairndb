//! A device's copy of a database's device list: entries checked on receipt (`spec/sync.md`
//! section 6.2), kept aside while their parents are missing, and the state of those kept.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use cairndb_crypto::PublicKeys;

use super::checks::{Refused, check, check_form};
use super::entry::{Entry, Fingerprint, Hash, SyncId};
use super::graph::{Action, Graph, Refusal, Signer};
use super::state::State;
use crate::error::Error;

/// The most entries a device keeps aside per database while their parents are missing (6.2).
pub const MAX_ASIDE_ENTRIES: usize = 4096;
/// The most bytes of entries a device keeps aside per database (6.2): 16 MiB.
pub const MAX_ASIDE_BYTES: usize = 16 * 1024 * 1024;
/// The most exchanges an entry waits aside for its parents before it is dropped (6.2).
pub const MAX_ASIDE_EXCHANGES: u64 = 3;
/// The most refused entries a device remembers per database (6.2); beyond, the oldest is
/// forgotten.
pub const MAX_REFUSED_ENTRIES: usize = 4096;

/// A device's copy of one database's device list. It takes entries in any order and computes
/// the same state from the same set of entries.
#[derive(Debug)]
pub struct DeviceList {
    sync_id: SyncId,
    identity: Fingerprint,
    graph: Graph,
    entries: HashMap<Hash, Entry>,
    keys: HashMap<Fingerprint, PublicKeys>,
    aside: Aside,
    /// Entries refused for what their body says, with why, so that entries built on them are
    /// refused too, and the order they were refused in, to forget the oldest beyond
    /// [`MAX_REFUSED_ENTRIES`]. An entry refused because its signature does not check, or
    /// because it is not an entry at all, is not remembered: another copy of the same body,
    /// correctly signed, may still come.
    refused: HashMap<Hash, Error>,
    refused_order: VecDeque<Hash>,
    /// Entries refused during the current [`DeviceList::receive`] for what their body says,
    /// whose signature did not check: entries kept aside that were built on them are refused
    /// with them, but they are not kept once the call returns (anyone can make them).
    refused_now: HashSet<Hash>,
}

/// The entries kept aside while a parent is missing, by the order they came in, with the
/// entries waiting for each hash: their missing parents, and their own hash (another copy may
/// be kept or refused).
#[derive(Debug, Default)]
struct Aside {
    waiting: BTreeMap<u64, Waiter>,
    for_hash: HashMap<Hash, BTreeSet<u64>>,
    next: u64,
    bytes: usize,
    /// How many exchanges have ended.
    exchange: u64,
}

#[derive(Debug)]
struct Waiter {
    entry: Entry,
    hash: Hash,
    size: usize,
    /// The exchange it came in.
    exchange: u64,
    /// The hashes it is listed under in `for_hash`.
    listed: Vec<Hash>,
}

impl Aside {
    fn add(&mut self, waiter: Waiter) {
        let at = self.next;
        self.next += 1;
        self.bytes += waiter.size;
        for hash in &waiter.listed {
            self.for_hash.entry(*hash).or_default().insert(at);
        }
        self.waiting.insert(at, waiter);
    }

    fn remove(&mut self, at: u64) -> Option<Waiter> {
        let waiter = self.waiting.remove(&at)?;
        self.bytes -= waiter.size;
        for hash in &waiter.listed {
            if let Some(list) = self.for_hash.get_mut(hash) {
                list.remove(&at);
                if list.is_empty() {
                    self.for_hash.remove(hash);
                }
            }
        }
        Some(waiter)
    }

    /// Whether this very entry, same signature, waits.
    fn has_copy(&self, hash: &Hash, entry: &Entry) -> bool {
        self.for_hash.get(hash).is_some_and(|list| {
            list.iter()
                .any(|at| self.waiting[at].hash == *hash && self.waiting[at].entry == *entry)
        })
    }
}

/// What happened to a received entry that was not refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    /// The entries kept: the received one (unless it waits or was already held), then those it
    /// let out of waiting, in the order they were kept.
    pub kept: Vec<Hash>,
    /// Entries it let out of waiting that were then refused, with why.
    pub refused: Vec<(Hash, Error)>,
    /// What became of the received entry if a parent is missing.
    pub waiting: Option<Waiting>,
}

/// What becomes of an entry whose parents are not all held (6.2 step 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// It is kept aside until its parents arrive, for at most [`MAX_ASIDE_EXCHANGES`]
    /// exchanges; [`DeviceList::missing_parents`] says what to ask for.
    Aside,
    /// It was dropped, because the entries kept aside reached a limit; it comes again when its
    /// parents are asked for.
    Dropped,
}

impl DeviceList {
    /// An empty device list for the database `sync_id`, whose identity has the fingerprint
    /// `identity` (given at creation, or when joining, section 7.3). Only a `create` signed by
    /// that identity is accepted.
    #[must_use]
    pub fn new(sync_id: SyncId, identity: Fingerprint) -> Self {
        Self {
            sync_id,
            identity,
            graph: Graph::default(),
            entries: HashMap::new(),
            keys: HashMap::new(),
            aside: Aside::default(),
            refused: HashMap::new(),
            refused_order: VecDeque::new(),
            refused_now: HashSet::new(),
        }
    }

    /// The identity's fingerprint, as given when the list was made.
    #[must_use]
    pub fn identity(&self) -> Fingerprint {
        self.identity
    }

    /// Whether `maker` may grant `recipient` the key of `epoch` (`spec/encryption.md` section
    /// 8.3 step 4): it is the identity, or a device that was current at an entry that starts
    /// the epoch, at the entry that added the recipient (for an epoch already started there),
    /// or, when `missing` (the recipient lacks the epoch's key and asks for it), now. `None`
    /// when no entry held starts the epoch: the grant waits for it.
    #[must_use]
    pub fn may_grant(
        &self,
        maker: &Fingerprint,
        recipient: &Fingerprint,
        epoch: u32,
        missing: bool,
    ) -> Option<bool> {
        if *maker == self.identity {
            return self.graph.starts_epoch(epoch).then_some(true);
        }
        self.graph.may_grant(maker, recipient, epoch, missing)
    }

    /// The state of the entries held (6.4, 6.5).
    #[must_use]
    pub fn state(&self) -> &State {
        self.graph.state()
    }

    /// The entry held under `hash`.
    #[must_use]
    pub fn entry(&self, hash: &Hash) -> Option<&Entry> {
        self.entries.get(hash)
    }

    /// The key check values of the entries held that start `epoch` and are not void: one, or
    /// two on a forked list (`spec/sync.md` 6.5). A device that lacks the key of one of them
    /// waits for its grant.
    #[must_use]
    pub fn epoch_key_checks(&self, epoch: u32) -> Vec<[u8; 32]> {
        self.key_checks(epoch, false)
    }

    /// As [`DeviceList::epoch_key_checks`], with those of the void entries: a device that did
    /// not know yet that an entry is void sealed under its key, so the key serves to open what
    /// it sealed, and to be granted, never to seal (6.5).
    #[must_use]
    pub fn opening_key_checks(&self, epoch: u32) -> Vec<[u8; 32]> {
        self.key_checks(epoch, true)
    }

    fn key_checks(&self, epoch: u32, with_void: bool) -> Vec<[u8; 32]> {
        let void = self.state().void();
        let mut checks: Vec<[u8; 32]> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.body().epoch() == Some(epoch))
            .filter(|(hash, _)| with_void || !void.contains(*hash))
            .filter_map(|(_, entry)| entry.body().key_check_and_grant().map(|(check, _)| *check))
            .collect();
        checks.sort_unstable();
        checks.dedup();
        checks
    }

    /// The entries held, in no order.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    /// The hashes of the entries held, in no order.
    pub fn hashes(&self) -> impl Iterator<Item = &Hash> {
        self.entries.keys()
    }

    /// The list without the entry `hash` and every entry held that descends from it: built
    /// again from the other entries held, each taken in again after its parents, with the
    /// returned hashes left out (`hash` first). Entries kept aside are not carried over; they
    /// come again when their parents are asked for. The entries remembered as refused are
    /// carried over. A device takes back an entry of its own that the relay refused for good,
    /// so that its list stays the one the others hold.
    #[must_use]
    pub fn without(&self, hash: &Hash) -> (Self, Vec<Hash>) {
        let mut left_out = vec![*hash];
        let mut out: HashSet<Hash> = HashSet::from([*hash]);
        let mut grew = true;
        while grew {
            grew = false;
            for (held, entry) in &self.entries {
                if !out.contains(held) && entry.body().parents.iter().any(|p| out.contains(p)) {
                    out.insert(*held);
                    left_out.push(*held);
                    grew = true;
                }
            }
        }
        let mut list = Self::new(self.sync_id, self.identity);
        // The entries refused before stay refused: the relay may serve them again.
        list.refused.clone_from(&self.refused);
        list.refused_order.clone_from(&self.refused_order);
        let mut waiting: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|(held, _)| !out.contains(*held))
            .map(|(_, entry)| entry)
            .collect();
        waiting.sort_by_key(|entry| entry.body().number);
        loop {
            let before = waiting.len();
            waiting.retain(|entry| {
                if entry
                    .body()
                    .parents
                    .iter()
                    .all(|parent| list.entries.contains_key(parent))
                {
                    // Each was taken in once already, so it is taken in again.
                    let _ = list.receive(&entry.encode());
                    false
                } else {
                    true
                }
            });
            if waiting.is_empty() || waiting.len() == before {
                break;
            }
        }
        (list, left_out)
    }

    /// The public keys of a device or of the identity, once an entry that carries them is held.
    #[must_use]
    pub fn public_keys(&self, fingerprint: &Fingerprint) -> Option<&PublicKeys> {
        self.keys.get(fingerprint)
    }

    /// The parents of entries kept aside that are not held: what to ask the relay for. There
    /// may be more of them than one request can carry (64 in `fetchEntries`, section 14); the caller asks
    /// in parts.
    #[must_use]
    pub fn missing_parents(&self) -> BTreeSet<Hash> {
        let waiting: HashSet<Hash> = self.aside.waiting.values().map(|w| w.hash).collect();
        self.aside
            .waiting
            .values()
            .flat_map(|waiter| &waiter.entry.body().parents)
            .filter(|parent| !self.graph.contains(parent) && !waiting.contains(*parent))
            .copied()
            .collect()
    }

    /// Ends an exchange with the relay: entries that have waited aside through
    /// [`MAX_ASIDE_EXCHANGES`] exchanges, this one included, without their parents arriving
    /// are dropped (6.2). The device has no clock of its own for this: the caller says when an
    /// exchange ends. Returns how many were dropped.
    pub fn end_exchange(&mut self) -> usize {
        self.aside.exchange += 1;
        let expired: Vec<u64> = self
            .aside
            .waiting
            .iter()
            .filter(|(_, w)| self.aside.exchange - w.exchange >= MAX_ASIDE_EXCHANGES)
            .map(|(&at, _)| at)
            .collect();
        for &at in &expired {
            self.aside.remove(at);
        }
        expired.len()
    }

    /// Takes in a received entry with the checks of 6.2, in its order: its form, kind and
    /// suite, sync id and lists; its parents (if one is missing, it waits); its signature under
    /// its signer's keys as its ancestors give them, and the public keys it carries; then
    /// whether it is authorised (6.3), with the identity's grant of the epoch it starts. Entries
    /// that waited for it are taken in after it.
    ///
    /// # Errors
    ///
    /// The received entry's refusal: [`Error::Malformed`], [`Error::UnsupportedVersion`],
    /// [`Error::UnsupportedSuite`]; [`Error::BadSignature`] when its signature does not check
    /// under its signer's keys, or no ancestor gives its signer keys; [`Error::DeviceRemoved`]
    /// when its signer is a device that is not current in the state of its ancestors (the
    /// entry's signer, not necessarily this device); or [`Error::InvalidEntry`] when it is of
    /// another database, not authorised, or built on an entry that was refused. Entries kept
    /// aside that were built on a refused entry are refused with it, and not reported one by one.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Receipt, Error> {
        self.take_in(bytes, Signature::Check)
    }

    /// For the relay only, never on a device, whose storage others may change: takes in an
    /// entry that this list's owner took in with [`DeviceList::receive`] before and kept in
    /// storage that only it writes, as the relay rebuilds a list from its store. Every check of
    /// [`DeviceList::receive`] runs but the entry's own signature and, in an entry that starts an
    /// epoch, the identity's grant: both passed then, or the entry would have been refused and
    /// not kept, and would pass again. A signature costs far more than the rest, and a relay
    /// rebuilds a list each time its cache dropped it. An entry from anywhere else goes through
    /// [`DeviceList::receive`]. Only with the feature `relay-store`, which only the relay
    /// enables: a device build cannot reach it.
    ///
    /// # Errors
    ///
    /// As [`DeviceList::receive`], but never [`Error::BadSignature`] for the entry's own
    /// signature.
    #[cfg(feature = "relay-store")]
    #[doc(hidden)]
    pub fn receive_unverified_from_own_store(&mut self, bytes: &[u8]) -> Result<Receipt, Error> {
        self.take_in(bytes, Signature::Checked)
    }

    fn take_in(&mut self, bytes: &[u8], signature: Signature) -> Result<Receipt, Error> {
        let entry = Entry::decode(bytes)?;
        if entry.body().sync_id != self.sync_id {
            return Err(Error::InvalidEntry);
        }
        let hash = entry.hash();
        let mut receipt = Receipt::default();
        if self.graph.contains(&hash) {
            return Ok(receipt);
        }
        if let Some(&error) = self.refused.get(&hash) {
            return Err(error);
        }
        self.refused_now.clear();
        let result = if let Err(error) = check_form(&entry) {
            Err(Refused::from(error))
        } else if self.has_refused_parent(&entry) {
            Err(Refused::from(Error::InvalidEntry))
        } else if entry.body().parents.iter().any(|p| !self.graph.contains(p)) {
            // Copies with other signatures wait too: one with a bad signature cannot push out
            // the one its signer made.
            if !self.aside.has_copy(&hash, &entry) {
                receipt.waiting = Some(self.set_aside(entry, hash, bytes.len()));
            }
            return Ok(receipt);
        } else {
            self.check_and_keep(&entry, hash, signature)
        };
        match result {
            Ok(()) => {
                receipt.kept.push(hash);
                self.release_waiting(hash, &mut receipt);
                self.refused_now.clear();
                Ok(receipt)
            }
            Err(refused) => {
                self.remember(hash, refused);
                self.release_waiting(hash, &mut Receipt::default());
                self.refused_now.clear();
                Err(refused.error)
            }
        }
    }

    /// Remembers a lasting refusal: for good if the entry's signature checked (the oldest is
    /// forgotten beyond [`MAX_REFUSED_ENTRIES`]), otherwise for the current call only.
    fn remember(&mut self, hash: Hash, refused: Refused) {
        if refused.lasting && refused.signed {
            if self.refused.insert(hash, refused.error).is_none() {
                self.refused_order.push_back(hash);
            }
            while self.refused_order.len() > MAX_REFUSED_ENTRIES {
                let oldest = self.refused_order.pop_front().expect("over the limit");
                self.refused.remove(&oldest);
            }
        } else if refused.lasting {
            self.refused_now.insert(hash);
        }
    }

    fn has_refused_parent(&self, entry: &Entry) -> bool {
        entry
            .body()
            .parents
            .iter()
            .any(|p| self.refused.contains_key(p) || self.refused_now.contains(p))
    }

    /// Keeps an entry aside, or drops it when the limits are reached (the newest is dropped).
    fn set_aside(&mut self, entry: Entry, hash: Hash, size: usize) -> Waiting {
        if self.aside.waiting.len() >= MAX_ASIDE_ENTRIES
            || self.aside.bytes + size > MAX_ASIDE_BYTES
        {
            return Waiting::Dropped;
        }
        let mut listed: Vec<Hash> = entry
            .body()
            .parents
            .iter()
            .filter(|parent| !self.graph.contains(parent))
            .copied()
            .collect();
        listed.push(hash);
        self.aside.add(Waiter {
            entry,
            hash,
            size,
            exchange: self.aside.exchange,
            listed,
        });
        Waiting::Aside
    }

    /// Takes in the entries kept aside that `settled`, just kept or refused, lets out: those
    /// whose parents are now all held, or one of whose parents was refused, and other copies
    /// of it; then those these let out, until none is left.
    fn release_waiting(&mut self, settled: Hash, receipt: &mut Receipt) {
        let mut settled = VecDeque::from([settled]);
        while let Some(hash) = settled.pop_front() {
            let Some(list) = self.aside.for_hash.get(&hash) else {
                continue;
            };
            let list: Vec<u64> = list.iter().copied().collect();
            for at in list {
                let Some(waiter) = self.aside.waiting.get(&at) else {
                    continue;
                };
                let ready = self.graph.contains(&waiter.hash)
                    || self.refused.contains_key(&waiter.hash)
                    || self.refused_now.contains(&waiter.hash)
                    || self.has_refused_parent(&waiter.entry)
                    || waiter
                        .entry
                        .body()
                        .parents
                        .iter()
                        .all(|p| self.graph.contains(p));
                if !ready {
                    continue;
                }
                let Waiter { entry, hash, .. } = self.aside.remove(at).expect("it waits");
                if let Some(outcome) = self.release(&entry, hash, receipt) {
                    settled.push_back(outcome);
                }
            }
        }
    }

    /// Takes in one entry let out of waiting. Returns its hash if it was kept or refused for
    /// what its body says, which may let others out.
    fn release(&mut self, entry: &Entry, hash: Hash, receipt: &mut Receipt) -> Option<Hash> {
        if self.graph.contains(&hash) {
            return None; // another copy was kept
        }
        if let Some(&error) = self.refused.get(&hash) {
            receipt.refused.push((hash, error));
            return None;
        }
        if self.refused_now.contains(&hash) {
            receipt.refused.push((hash, Error::InvalidEntry));
            return None;
        }
        let result = if self.has_refused_parent(entry) {
            Err(Refused::from(Error::InvalidEntry))
        } else {
            self.check_and_keep(entry, hash, Signature::Check)
        };
        match result {
            Ok(()) => {
                receipt.kept.push(hash);
                Some(hash)
            }
            Err(refused) => {
                self.remember(hash, refused);
                // A copy with a bad signature is refused alone: another copy may wait.
                receipt.refused.push((hash, refused.error));
                refused.lasting.then_some(hash)
            }
        }
    }

    /// Steps 3 and 4 of 6.2 for an entry whose parents are all held, then keeps it.
    ///
    /// The signature is checked first, under the keys a held entry gives its signer (a
    /// fingerprint names one set of keys), so an entry that is not its signer's costs no state.
    /// Only then is the state of its ancestors taken out, to check that one of them adds the
    /// signer, and to authorise the entry. So a signature that does not check, by a device that
    /// a held entry adds but none of the entry's ancestors does, is refused as any bad
    /// signature is: for this copy only, and entries waiting on it stay aside until they expire
    /// (6.2), though no copy of it could pass.
    fn check_and_keep(
        &mut self,
        entry: &Entry,
        hash: Hash,
        signature: Signature,
    ) -> Result<(), Refused> {
        let verify = signature == Signature::Check;
        let checked = check(
            entry,
            hash,
            &self.sync_id,
            &self.identity,
            verify,
            |fingerprint| self.keys.get(fingerprint),
        )?;
        let before = self.graph.before(&entry.body().parents);
        if let Signer::Device(signer) = checked.node.signer
            && !matches!(checked.node.action, Action::Create { .. })
            && !before.state().ever_added.contains(&signer)
        {
            // No ancestor gives its signer keys: no signature of its can check (6.2 step 3).
            self.graph.put_back(before);
            return Err(Refused {
                error: Error::BadSignature,
                lasting: true,
                signed: false,
            });
        }
        self.graph
            .insert_after(before, checked.node, checked.identity_grant_passes)
            .map_err(|refusal| Refused {
                error: match refusal {
                    Refusal::InvalidEntry => Error::InvalidEntry,
                    Refusal::DeviceRemoved => Error::DeviceRemoved,
                },
                lasting: true,
                signed: true,
            })?;
        for (fingerprint, keys) in checked.new_keys {
            self.keys.entry(fingerprint).or_insert(keys);
        }
        self.entries.insert(hash, entry.clone());
        Ok(())
    }
}

/// Whether an entry's own signature is checked as it is taken in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Signature {
    /// Checked: the entry comes from outside.
    Check,
    /// Not checked again: the list's owner checked it before and kept it
    /// (`DeviceList::receive_unverified_from_own_store`, feature `relay-store`).
    #[cfg_attr(not(feature = "relay-store"), allow(dead_code))]
    Checked,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_list::{Body, Kind};
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn refusals_are_remembered_up_to_the_limit() {
        let mut list = DeviceList::new([0; 16], [0; 32]);
        let refused = Refused {
            error: Error::InvalidEntry,
            lasting: true,
            signed: true,
        };
        let hash = |n: usize| {
            let mut hash = [0; 32];
            hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
            hash
        };
        for n in 0..=MAX_REFUSED_ENTRIES {
            list.remember(hash(n), refused);
            // The same entry again takes no second place.
            list.remember(hash(n), refused);
        }
        assert_eq!(list.refused.len(), MAX_REFUSED_ENTRIES);
        assert_eq!(list.refused_order.len(), MAX_REFUSED_ENTRIES);
        assert!(!list.refused.contains_key(&hash(0)));
        assert!(list.refused.contains_key(&hash(1)));
        assert!(list.refused.contains_key(&hash(MAX_REFUSED_ENTRIES)));

        // A refusal whose signature did not check lasts only for the call.
        list.remember(
            hash(usize::MAX),
            Refused {
                signed: false,
                ..refused
            },
        );
        assert!(!list.refused.contains_key(&hash(usize::MAX)));

        // An entry built on a forgotten refusal waits aside, as one whose parent is missing; one
        // built on a remembered refusal is refused at once.
        let built_on = |parent: Hash| {
            let body = Body {
                sync_id: [0; 16],
                number: 2,
                parents: vec![parent],
                signer: [7; 32],
                kind: Kind::RemoveDevice {
                    device: [7; 32],
                    cutoffs: BTreeMap::new(),
                    epoch: None,
                },
            }
            .encode();
            let mut bytes = vec![0x83, 0x01, 0x58, u8::try_from(body.len()).unwrap()];
            bytes.extend(body);
            bytes.extend([0x59, 0x0d, 0x2d]);
            bytes.extend([0; 3373]);
            bytes
        };
        let receipt = list.receive(&built_on(hash(0))).unwrap();
        assert_eq!(receipt.waiting, Some(Waiting::Aside));
        assert_eq!(list.receive(&built_on(hash(1))), Err(Error::InvalidEntry));
    }
}
