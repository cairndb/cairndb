//! A device's copy of a database's device list: entries checked on receipt (`spec/sync.md`
//! section 6.2), kept aside while their parents are missing, and the state of those kept.

use std::collections::{BTreeSet, HashMap, HashSet};

use cairndb_crypto::PublicKeys;

use super::checks::{Refused, check, check_form};
use super::entry::{Entry, Fingerprint, Hash, SyncId};
use super::graph::{Graph, Refusal};
use super::state::State;
use crate::error::Error;

/// The most entries a device keeps aside per database while their parents are missing (6.2).
pub const MAX_ASIDE_ENTRIES: usize = 4096;
/// The most bytes of entries a device keeps aside per database (6.2): 16 MiB.
pub const MAX_ASIDE_BYTES: usize = 16 * 1024 * 1024;

/// A device's copy of one database's device list. It takes entries in any order and computes
/// the same state from the same set of entries.
#[derive(Debug)]
pub struct DeviceList {
    sync_id: SyncId,
    identity: Fingerprint,
    graph: Graph,
    entries: HashMap<Hash, Entry>,
    keys: HashMap<Fingerprint, PublicKeys>,
    aside: Vec<Aside>,
    aside_bytes: usize,
    /// Entries refused for what their body says, with why, so that entries built on them are
    /// refused too. An entry refused because its signature does not check, or because it is
    /// not an entry at all, is not remembered: another copy of the same body, correctly signed,
    /// may still come.
    refused: HashMap<Hash, Error>,
    /// Entries refused during the current [`DeviceList::receive`] for what their body says,
    /// whose signature did not check: entries kept aside that were built on them are refused
    /// with them, but they are not kept once the call returns (anyone can make them).
    refused_now: HashSet<Hash>,
}

#[derive(Debug)]
struct Aside {
    entry: Entry,
    hash: Hash,
    size: usize,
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
    /// It is kept aside until its parents arrive; [`DeviceList::missing_parents`] says what to
    /// ask for.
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
            aside: Vec::new(),
            aside_bytes: 0,
            refused: HashMap::new(),
            refused_now: HashSet::new(),
        }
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

    /// The public keys of a device or of the identity, once an entry that carries them is held.
    #[must_use]
    pub fn public_keys(&self, fingerprint: &Fingerprint) -> Option<&PublicKeys> {
        self.keys.get(fingerprint)
    }

    /// The parents of entries kept aside that are not held: what to ask the relay for. There
    /// may be more than one request may carry (64 in `fetchEntries`, section 14); the caller asks
    /// in parts.
    #[must_use]
    pub fn missing_parents(&self) -> BTreeSet<Hash> {
        let waiting: HashSet<Hash> = self.aside.iter().map(|waiting| waiting.hash).collect();
        self.aside
            .iter()
            .flat_map(|waiting| &waiting.entry.body().parents)
            .filter(|parent| !self.graph.contains(parent) && !waiting.contains(*parent))
            .copied()
            .collect()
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
            let copy = |aside: &Aside| aside.hash == hash && aside.entry == entry;
            if !self.aside.iter().any(copy) {
                receipt.waiting = Some(self.set_aside(entry, hash, bytes.len()));
            }
            return Ok(receipt);
        } else {
            self.check_and_keep(&entry, hash)
        };
        match result {
            Ok(()) => {
                receipt.kept.push(hash);
                self.release_waiting(&mut receipt);
                self.graph.refresh();
                self.refused_now.clear();
                Ok(receipt)
            }
            Err(refused) => {
                self.remember(hash, refused);
                self.release_waiting(&mut Receipt::default());
                self.refused_now.clear();
                Err(refused.error)
            }
        }
    }

    /// Remembers a lasting refusal: for good if the entry's signature checked, otherwise for
    /// the current call only.
    fn remember(&mut self, hash: Hash, refused: Refused) {
        if refused.lasting && refused.signed {
            self.refused.insert(hash, refused.error);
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
        if self.aside.len() >= MAX_ASIDE_ENTRIES || self.aside_bytes + size > MAX_ASIDE_BYTES {
            return Waiting::Dropped;
        }
        self.aside_bytes += size;
        self.aside.push(Aside { entry, hash, size });
        Waiting::Aside
    }

    /// Takes in every entry kept aside whose parents are now all held, or one of whose parents
    /// was refused, until none is left.
    fn release_waiting(&mut self, receipt: &mut Receipt) {
        loop {
            let Some(at) = self.aside.iter().position(|waiting| {
                self.has_refused_parent(&waiting.entry)
                    || self.refused.contains_key(&waiting.hash)
                    || self.refused_now.contains(&waiting.hash)
                    || waiting
                        .entry
                        .body()
                        .parents
                        .iter()
                        .all(|p| self.graph.contains(p))
            }) else {
                return;
            };
            let Aside { entry, hash, size } = self.aside.swap_remove(at);
            self.aside_bytes -= size;
            if self.graph.contains(&hash) {
                continue; // another copy was kept
            }
            if let Some(&error) = self.refused.get(&hash) {
                receipt.refused.push((hash, error));
                continue;
            }
            if self.refused_now.contains(&hash) {
                receipt.refused.push((hash, Error::InvalidEntry));
                continue;
            }
            let result = if self.has_refused_parent(&entry) {
                Err(Refused::from(Error::InvalidEntry))
            } else {
                self.check_and_keep(&entry, hash)
            };
            match result {
                Ok(()) => receipt.kept.push(hash),
                Err(refused) => {
                    self.remember(hash, refused);
                    // A copy with a bad signature is refused alone: another copy may wait.
                    receipt.refused.push((hash, refused.error));
                }
            }
        }
    }

    /// Steps 3 and 4 of 6.2 for an entry whose parents are all held, then keeps it.
    fn check_and_keep(&mut self, entry: &Entry, hash: Hash) -> Result<(), Refused> {
        let parents = &entry.body().parents;
        let checked = check(entry, hash, &self.sync_id, &self.identity, |fingerprint| {
            let known =
                *fingerprint == self.identity || self.graph.known_before(parents, fingerprint);
            known.then(|| self.keys.get(fingerprint)).flatten()
        })?;
        self.graph
            .insert(checked.node, checked.identity_grant_passes)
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
