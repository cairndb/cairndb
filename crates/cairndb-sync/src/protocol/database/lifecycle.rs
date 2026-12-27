//! The device side of a database's lifetime (`spec/sync.md` sections 6.5, 7.7 to 7.9):
//! the entries of removals and resets (asked for in `change`), new keys for a copy, the
//! rotation a list needs, and what a removed device does.
//!
//! Each entry made here goes into the list, is stored, and goes into the outbox with its
//! grants, as entries from pairing do ([`DatabaseSync::append`]).

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{
    GrantHeader, Key, PrivateKeys, RandomSource, database_key_check, make_grant, open_grant,
};

use super::{AddAnswer, DatabaseSync, PairedAdd, Session};
use crate::SendError;
use crate::batch::Gatherer;
use crate::device_list::{
    Body, DeviceId, Entry, EpochStart, Fingerprint, Hash, KeyBytes, Kind, LastBatch, device_id,
};
use crate::error::Error;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, NewKeysReason, SealingHeld};
use crate::protocol::status::Notice;

/// The most parents an entry names (6.1).
pub(super) const MAX_PARENTS: usize = 256;

/// Where a database is in the steps of its lifetime that span several exchanges.
#[derive(Debug, Default)]
pub(super) struct Lifecycle {
    /// The identity's keys while a reset waits to be sent: the database logs in as the
    /// identity, sends its outbox, and forgets them (7.8 step 4).
    identity: Option<PrivateKeys>,
    /// This device's old keys while the entry that adds its new keys waits to be stored: the
    /// database logs in with them until then (7.9).
    pub(super) previous: Option<Previous>,
    /// Why new keys are needed, once asked for; cleared when they are given.
    new_keys_needed: Option<NewKeysReason>,
    /// Why new keys are needed once the change of keys under way ends. Not kept across a
    /// restart: the caller finds the writes that wait for it (`idNotOwned`, 7.9).
    newer_keys_needed: Option<NewKeysReason>,
    /// Where this device stands about its own removal.
    removal: Removal,
    /// The hash of the reset this device made, until the relay answers it.
    reset: Option<Hash>,
    /// This device's earlier keys: fingerprint and the report sequence when replaced.
    earlier_keys: Vec<(Fingerprint, u64)>,
    /// An entry of this device that starts an epoch (a removal, a rotation, a reset), refused
    /// for good and taken out of the list: nothing is sealed until one is stored, so that no
    /// write goes under a key a removed device holds.
    pub(super) epoch_refused: Option<SealingHeld>,
    /// The hash of the `rotate` this device made and has not seen stored yet.
    rotating: Option<Hash>,
    /// The relay refused that `rotate` for the list's many heads: until the list is fetched, no
    /// other is made and nothing is sealed.
    pub(super) rotation_outdated: bool,
}

/// Where a device stands about its own removal.
#[derive(Debug, Default)]
struct Removal {
    /// The device is removed but an entry of it waits in the outbox (it leaves by itself), or it
    /// is logged in as the identity: it stops once that is over.
    stop_when_sent: bool,
    /// The device list shows this device removed by another: if entries that arrive later show
    /// it current again (6.4), it is `reinstated`. Set from the list only, never from the
    /// relay's word.
    was_removed: bool,
    /// The device left by itself.
    left: bool,
}

/// The old keys, until the entry adding the new ones is stored.
#[derive(Debug)]
pub(super) struct Previous {
    keys: PrivateKeys,
    /// The hash of the `addDevice` of the new keys while it waits in the outbox; none after a
    /// restart once it has left the outbox, when the relay's answer is not known: the database
    /// then logs in with the new keys, and a login that works says the entry was stored.
    pub(super) add: Option<Hash>,
    /// The relay refused that entry, or the new keys' login (`notDevice`): the relay's word
    /// alone could make the device forget keys an entry the others hold names. The old keys log
    /// in and ask for the entry by hash; the new keys are given up only if the relay does not
    /// serve it.
    checking: Option<Checking>,
}

/// A refusal of the entry adding new keys, being checked against the list the relay serves.
#[derive(Clone, Copy, Debug)]
struct Checking {
    add: Hash,
    /// The relay's code, for the status if the refusal stands.
    code: ErrorCode,
    /// Whether a `fetchEntries` asking for the entry went in this session: only its reply
    /// decides.
    asked: bool,
}

impl Lifecycle {
    /// Whether no reset or change of keys is under way.
    pub(super) fn is_settled(&self) -> bool {
        self.identity.is_none() && self.previous.is_none()
    }

    /// Whether new keys are needed for `reason`.
    pub(super) fn needs_keys_for(&self, reason: NewKeysReason) -> bool {
        self.new_keys_needed == Some(reason)
    }

    /// Whether an entry of this device that starts an epoch was refused for good, and none
    /// stored since: nothing is sealed.
    pub(super) fn is_epoch_refused(&self) -> bool {
        self.epoch_refused.is_some()
    }

    /// When this device last changed its keys, as the report sequence then (at least the time
    /// in milliseconds): none before the first change.
    pub(super) fn last_key_change(&self) -> Option<u64> {
        self.earlier_keys
            .iter()
            .map(|&(_, sequence)| sequence)
            .max()
    }

    /// Whether `device` is one a refused removal of this device's named: it gets no grant.
    pub(super) fn holds_for(&self, device: &Fingerprint) -> bool {
        self.epoch_refused
            .as_ref()
            .is_some_and(|held| held.devices.contains(device))
    }

    /// Whether new keys are asked for and not given: nothing is sealed under this device's id.
    pub(super) fn is_new_keys_needed(&self) -> bool {
        self.new_keys_needed.is_some()
    }

    /// The identity's keys the database is logged in with, taken out.
    pub(super) fn take_identity(&mut self) -> Option<PrivateKeys> {
        self.identity.take()
    }

    /// Puts back the keys [`Lifecycle::take_identity`] gave.
    pub(super) fn put_identity(&mut self, identity: PrivateKeys) {
        self.identity = Some(identity);
    }

    /// Forgets the identity's keys; whether the database was logged in with them.
    pub(super) fn end_identity_session(&mut self) -> bool {
        self.identity.take().is_some()
    }

    /// This device's own leave goes into the list, or out of it again as the relay refused it.
    pub(super) fn leaves(&mut self, leaves: bool) {
        self.removal.left = leaves;
        if !leaves {
            self.removal.stop_when_sent = false;
        }
    }

    /// Whether the database logs in as the identity, to send a reset.
    pub(super) fn is_identity_session(&self) -> bool {
        self.identity.is_some()
    }
}

impl DatabaseSync {
    /// The keys the database logs in with: the identity's while a reset waits to be sent, the
    /// old keys while the new ones wait to be added, else the device's.
    pub(crate) fn login_keys(&self) -> &PrivateKeys {
        self.lifecycle
            .identity
            .as_ref()
            .or(self
                .lifecycle
                .previous
                .as_ref()
                .filter(|p| p.add.is_some() || p.checking.is_some())
                .map(|p| &p.keys))
            .unwrap_or(&self.device)
    }

    /// Whether this device is current in the list it holds.
    pub(super) fn is_current_device(&self) -> bool {
        self.list.state().is_current(&self.fingerprint)
    }

    /// Whether this device's own list says that it is one of the database, whatever the relay says.
    pub(crate) fn was_added(&self) -> bool {
        self.is_current_device() && !self.has_left()
    }

    /// Whether new keys are already asked for because another copy uses the ones this device has.
    pub(super) fn needs_equivocation_keys(&self) -> bool {
        self.lifecycle.needs_keys_for(NewKeysReason::Equivocation)
    }

    /// Asks the caller for new keys, once until they are given (7.9).
    pub(super) fn needs_new_keys(&mut self, reason: NewKeysReason) {
        if self.lifecycle.new_keys_needed.is_none() && self.lifecycle.previous.is_none() {
            self.lifecycle.new_keys_needed = Some(reason);
            self.queued.push(Action::NewKeysNeeded {
                sync_id: self.sync_id,
                reason,
            });
        }
    }

    /// [`Self::needs_new_keys`], also when a change of keys is under way: then once it ends.
    pub(super) fn needs_newer_keys(&mut self, reason: NewKeysReason) {
        if self.lifecycle.previous.is_some() {
            self.lifecycle.newer_keys_needed = Some(reason);
        }
        self.needs_new_keys(reason);
    }

    /// The core writes under an id the keys do not own (7.9): new keys, and until then nothing
    /// sealed or reported.
    pub(crate) fn id_not_owned(&mut self) {
        self.needs_new_keys(NewKeysReason::IdNotOwned);
    }

    /// After a restart: a leave the app asked for and not yet made, and a reset in the outbox. The
    /// identity signed that one already, so it is sent as this device, without the identity's
    /// keys; refused, it is asked for again and needs them ([`Action::IdentityNeeded`]).
    ///
    /// Batches are sealed only under the ids of the current keys: after a change of keys the
    /// ids of the old ones, still given so their batches waiting for the relay can go, are not
    /// this device's to write under.
    pub(super) fn resume_lifecycle(
        &mut self,
        new_keys_needed: Option<NewKeysReason>,
        earlier_keys: Vec<(Fingerprint, u64)>,
        sealing_held: Option<SealingHeld>,
    ) {
        if let Some(held) = sealing_held {
            self.set_error(held.error.name(), Some(held.error), None);
            self.lifecycle.epoch_refused = Some(held);
        }
        let current_ids = self.known_ids(&self.fingerprint);
        let kept: Vec<DeviceId> = self
            .own_ids
            .iter()
            .copied()
            .filter(|id| current_ids.contains(id))
            .collect();
        if !kept.is_empty() {
            self.own_ids = kept;
        }
        if self.lifecycle.previous.is_none() {
            self.lifecycle.new_keys_needed = new_keys_needed;
        }
        self.lifecycle.earlier_keys = earlier_keys;
        // It left before the restart, or its leave waits in the outbox.
        self.lifecycle.removal.left = self.list.entries().any(|entry| {
            matches!(&entry.body().kind, Kind::RemoveDevice { device, .. }
                if *device == self.fingerprint && entry.body().signer == self.fingerprint)
        });
        let identity = self.list.identity();
        let reset_waits = self.outbox_entries.iter().find_map(|bytes| {
            Entry::decode(bytes)
                .ok()
                .filter(|entry| {
                    entry.body().signer == identity
                        && matches!(entry.body().kind, Kind::Reset { .. })
                })
                .map(|entry| entry.hash())
        });
        if let Some(reset) = reset_waits {
            self.lifecycle.reset = Some(reset);
        }
    }

    /// The identity's keys again, for a reset or a recovery that waits for them after a restart
    /// (7.3, 7.8).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when neither waits for them or `identity` is not the list's
    /// identity.
    pub(crate) fn give_identity(&mut self, identity: PrivateKeys) -> Result<(), Error> {
        self.check_identity(&identity)?;
        if self.is_recovery_without_words() {
            self.go_on_recovering(identity);
        } else if self.is_words_needed() {
            self.take_words(identity);
        } else {
            return Err(Error::InvalidValue);
        }
        Ok(())
    }

    /// The database logs in as the identity, fetches the list the relay holds and sends a reset
    /// (7.8).
    pub(super) fn start_identity_session(&mut self, identity: PrivateKeys) {
        self.lifecycle.identity = Some(identity);
        self.entries_due = true;
        if self.session == Session::Stopped {
            self.error = None;
        }
        self.session = Session::Closed;
        self.in_flight = false;
        self.hold = 0;
    }

    /// Once the identity's session is over: a device removed meanwhile stops, any other logs in
    /// again as itself.
    pub(super) fn stop_or_relogin(&mut self) {
        if std::mem::take(&mut self.lifecycle.removal.stop_when_sent) {
            self.stop(ErrorCode::DeviceRemoved);
        } else {
            self.relogin();
        }
    }

    /// Makes a `reset` after the heads of the list, signed by `identity`, keeping this device and
    /// `keep` ([`DatabaseSync::reset`]).
    pub(super) fn make_reset<R: RandomSource + ?Sized>(
        &mut self,
        identity: &PrivateKeys,
        keep: &[Fingerprint],
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let state = self.list.state();
        let known = state.known_device_ids();
        let mut kept = keep.to_vec();
        kept.push(self.fingerprint);
        kept.sort_unstable();
        kept.dedup();
        if kept.iter().any(|d| !known.contains_key(d)) {
            return Err(SendError::Refused(Error::InvalidValue));
        }
        let mut cutoffs = BTreeMap::new();
        let points = self.points_that_count(&kept);
        for device in known.keys().filter(|d| !kept.contains(d)) {
            for id in self.known_ids(device) {
                cutoffs.insert(id, self.reset_cutoff(device, &id, &points));
            }
        }
        let epoch = state.highest_epoch() + 1;
        let kind = |start| Kind::Reset {
            keep: kept.clone(),
            cutoffs,
            epoch: start,
        };
        self.start_epoch(epoch, kind, &kept, Some(identity), random, out)?;
        self.lifecycle.reset = self
            .outbox_entries
            .back()
            .and_then(|bytes| Entry::decode(bytes).ok())
            .map(|entry| entry.hash());
        self.open_identity_grants(identity, random, out)
            .map_err(SendError::Random)
    }

    /// Takes the keys this device lacks from the identity's grants, which every epoch entry
    /// carries (6.5): a key only removed devices held reaches the others in no other way.
    pub(super) fn open_identity_grants<R: RandomSource + ?Sized>(
        &mut self,
        identity: &PrivateKeys,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        let mut opened = Vec::new();
        for (epoch, check) in self.all_missing_keys() {
            let key = self.list.entries().find_map(|entry| {
                let body = entry.body();
                let (named, grant) = body.key_check_and_grant()?;
                if body.epoch() != Some(epoch) || *named != check {
                    return None;
                }
                let maker = self.list.public_keys(&body.signer)?;
                open_grant(grant, identity, maker, &[check]).ok()
            });
            opened.extend(key.map(|(key, _)| (epoch, key)));
        }
        if opened.is_empty() {
            return Ok(());
        }
        let own = self.device.public_keys();
        for (epoch, key) in opened {
            // Kept as every other key is: as a grant to this device.
            let grant = make_grant(&self.sync_id, epoch, &key, own, &self.device, random)?;
            self.keys.insert(epoch, key);
            out.push(Action::StoreGrant {
                sync_id: self.sync_id,
                grant,
            });
        }
        self.key_came(out);
        Ok(())
    }

    /// Drops the grants of the outbox for an epoch that no entry starts any more, as the relay
    /// refused the entry of this device that did, and those to a device that is not current: one
    /// that no entry adds any more, or one removed since. The latter stay while the device may be
    /// current again: while a removal or a reset of this device waits for its answer, since the
    /// relay can refuse it, and when only the entry that adds the device does not stand (6.4).
    pub(super) fn drop_grants_without_entry(&mut self) {
        let list = &self.list;
        let state = list.state();
        let own_change = self.is_change_signed();
        let may_return = |device: &Fingerprint| {
            let mut ids = state.known_device_ids().get(device).into_iter().flatten();
            own_change || ids.any(|id| state.unfounded().contains(id))
        };
        self.outbox_grants.retain(|grant| {
            GrantHeader::read(grant).map_or(true, |header| {
                let recipient = &header.recipient;
                let gets_it = *recipient == list.identity()
                    || state.is_current(recipient)
                    || list.public_keys(recipient).is_some() && may_return(recipient);
                gets_it && !list.opening_key_checks(header.epoch).is_empty()
            })
        });
    }

    /// The devices whose `addDevice` is still to be sent, or among `again`, those the relay
    /// refused for now. Until it has that entry, the relay refuses the grants to the device too.
    /// Without them the new device could read nothing, not even say so: its reports are sealed
    /// under a key as well.
    pub(super) fn devices_to_add(&self, again: &[Vec<u8>]) -> BTreeSet<Fingerprint> {
        let entries = again.iter().chain(&self.outbox_entries);
        let entries = entries.filter_map(|bytes| Entry::decode(bytes).ok());
        let added = entries.filter_map(|entry| match &entry.body().kind {
            Kind::AddDevice { device_keys } => Some(device_keys.fingerprint()),
            _ => None,
        });
        added.collect()
    }

    /// The heads of the list as the relay holds it: own entries waiting in the outbox are
    /// replaced by their parents, since the relay ignores a head it does not know.
    pub(super) fn heads_without_outbox(&self) -> Vec<Hash> {
        let waiting: BTreeSet<Hash> = self
            .outbox_entries
            .iter()
            .filter_map(|bytes| Entry::decode(bytes).ok())
            .map(|entry| entry.hash())
            .collect();
        let mut heads = BTreeSet::new();
        let mut stack: Vec<Hash> = self.list.state().heads().iter().copied().collect();
        let mut seen = BTreeSet::new();
        while let Some(hash) = stack.pop() {
            if !seen.insert(hash) {
                continue;
            }
            match self.list.entry(&hash) {
                Some(entry) if waiting.contains(&hash) => {
                    stack.extend(entry.body().parents.iter().copied());
                }
                _ => {
                    heads.insert(hash);
                }
            }
        }
        heads.into_iter().collect()
    }

    /// New keys for this device (7.9), after [`Action::NewKeysNeeded`], or when the core finds
    /// the database was copied or restored: an `addDevice` of `device` signed by the old keys,
    /// which are still current, with grants of every epoch key held. From then on the device
    /// writes only under the id derived from the new keys; until the relay stores the entry it
    /// logs in with the old ones, then [`Action::ForgetPreviousKeys`] says they may go.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`] when an
    /// entry already adds `device`, a reset or another change of keys is under way, or the list
    /// has more than 256 heads; the random source's error.
    pub(crate) fn replace_keys<R: RandomSource + ?Sized>(
        &mut self,
        device: PrivateKeys,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let refused = SendError::Refused;
        if !self.is_current_device() {
            return Err(refused(Error::DeviceRemoved));
        }
        let new = device.public_keys().fingerprint();
        if self.list.state().known_device_ids().contains_key(&new) || !self.lifecycle.is_settled() {
            return Err(refused(Error::InvalidValue));
        }
        let kind = Kind::AddDevice {
            device_keys: KeyBytes::of(device.public_keys()),
        };
        let entry = self.sign_entry(kind, &self.device, random)?;
        let mut grants = Vec::new();
        for (epoch, key) in self.keys.all() {
            let grant = make_grant(
                &self.sync_id,
                epoch,
                key,
                device.public_keys(),
                &self.device,
                random,
            )
            .map_err(SendError::Random)?;
            grants.push(grant);
        }
        let add = Entry::decode(&entry).map_err(refused)?.hash();
        self.append(vec![entry], grants.clone(), out)
            .map_err(refused)?;
        for grant in grants {
            out.push(Action::StoreGrant {
                sync_id: self.sync_id,
                grant,
            });
        }
        let old = std::mem::replace(&mut self.device, device);
        self.own_ids = vec![device_id(&self.sync_id, &new)];
        // Own transactions handed and not sealed are under ids it no longer seals under: the
        // caller moves them under the new id (`spec/storage.md` section 15.1) and hands them
        // again.
        self.gatherer = Gatherer::new(self.options.gather()).expect("checked by `Connection::new`");
        self.unsealed.clear();
        self.fetch_kept_back();
        self.reports.claim = None;
        self.fingerprint = new;
        self.lifecycle.previous = Some(Previous {
            keys: old,
            add: Some(add),
            checking: None,
        });
        self.lifecycle.new_keys_needed = None;
        self.lifecycle.newer_keys_needed = None;
        Ok(())
    }

    /// Whether this device may add a device through pairing now (section 9): it is current, it
    /// joined, and no change of keys is under way and no removal, leave or reset is
    /// pending: the entry would make the change's parents old at the relay.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`]
    /// otherwise.
    pub(crate) fn check_can_pair(&self) -> Result<(), Error> {
        if !self.is_current_device() {
            return Err(Error::DeviceRemoved);
        }
        if self.target.is_some() || !self.lifecycle.is_settled() || self.change.is_asked() {
            return Err(Error::InvalidValue);
        }
        Ok(())
    }

    /// Adds the device whose keys came through pairing, once the app confirmed it (9.1 step 2,
    /// 9.2 step 6): an `addDevice` signed by this device, with grants of every epoch key held,
    /// to take into the list, store and send. Returns the entry's hash.
    ///
    /// # Errors
    ///
    /// As [`DatabaseSync::check_can_pair`]; [`Error::InvalidValue`] also when the keys are not
    /// valid public keys or an entry already adds them, or the list has more than 256 heads;
    /// the random source's error.
    pub(crate) fn add_paired_device<R: RandomSource + ?Sized>(
        &mut self,
        keys: &KeyBytes,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<Hash, SendError<R::Error>> {
        let refused = SendError::Refused;
        self.check_can_pair().map_err(refused)?;
        let public = keys.check().map_err(|_| refused(Error::InvalidValue))?;
        if self
            .list
            .state()
            .known_device_ids()
            .contains_key(&keys.fingerprint())
        {
            return Err(refused(Error::InvalidValue));
        }
        let kind = Kind::AddDevice {
            device_keys: keys.clone(),
        };
        let entry = self.sign_entry(kind, &self.device, random)?;
        let mut grants = Vec::new();
        for (epoch, key) in self.keys.all() {
            let grant = make_grant(&self.sync_id, epoch, key, &public, &self.device, random)
                .map_err(SendError::Random)?;
            grants.push(grant);
        }
        let hash = Entry::decode(&entry).map_err(refused)?.hash();
        // Recorded first, so the outbox the app keeps names it with the entry.
        let paired = PairedAdd {
            fingerprint: keys.fingerprint(),
            answer: None,
            restored: false,
        };
        self.paired_adds.insert(hash, paired);
        if let Err(error) = self.append(vec![entry], grants, out) {
            self.paired_adds.remove(&hash);
            return Err(refused(error));
        }
        Ok(hash)
    }

    /// The relay's answer to a paired device's `addDevice`, once: stored or not. `None` while
    /// it has not answered, nor while the list on which the entry is made again is fetched.
    pub(crate) fn take_paired_add(&mut self, hash: &Hash) -> Option<AddAnswer> {
        let answer = self.paired_adds.get(hash)?.answer.as_ref()?;
        let fetches = self.entries_due || self.in_flight || self.session != Session::Open;
        if matches!(answer, AddAnswer::Outdated(_)) && fetches {
            return None;
        }
        self.paired_adds.remove(hash)?.answer
    }

    /// The paired devices' `addDevice` entries made before a restart that the relay answered:
    /// each device's fingerprint, and whether the relay stored it.
    pub(crate) fn take_restored_adds(&mut self) -> Vec<(Fingerprint, bool)> {
        let answered: Vec<Hash> = self
            .paired_adds
            .iter()
            .filter(|(_, add)| add.restored && add.answer.is_some())
            .map(|(&hash, _)| hash)
            .collect();
        answered
            .iter()
            .filter_map(|hash| self.paired_adds.remove(hash))
            .filter_map(|add| Some((add.fingerprint, matches!(add.answer?, AddAnswer::Stored))))
            .collect()
    }

    /// Forgets the paired `addDevice` entries made in this run that no pairing waits for any
    /// more (it was cancelled or ran out of time).
    pub(crate) fn keep_paired_adds(&mut self, waited: &BTreeSet<Hash>) {
        self.paired_adds
            .retain(|hash, add| add.restored || waited.contains(hash));
    }

    /// After a restart: the paired `addDevice` entries still in the outbox wait for the
    /// relay's answer; one that left it was answered, stored if the list holds it.
    pub(super) fn restore_paired_adds(&mut self, hashes: &[Hash]) {
        let in_outbox: BTreeMap<Hash, Fingerprint> = self
            .outbox_entries
            .iter()
            .filter_map(|bytes| Entry::decode(bytes).ok())
            .filter_map(|entry| match &entry.body().kind {
                Kind::AddDevice { device_keys } => Some((entry.hash(), device_keys.fingerprint())),
                _ => None,
            })
            .collect();
        for hash in hashes {
            let (fingerprint, answer) = match (in_outbox.get(hash), self.list.entry(hash)) {
                (Some(&fingerprint), _) => (fingerprint, None),
                (None, Some(entry)) => match &entry.body().kind {
                    Kind::AddDevice { device_keys } => {
                        (device_keys.fingerprint(), Some(AddAnswer::Stored))
                    }
                    _ => continue,
                },
                (None, None) => continue,
            };
            let add = PairedAdd {
                fingerprint,
                answer,
                restored: true,
            };
            self.paired_adds.insert(*hash, add);
        }
    }

    /// Goes on after a restart in the middle of a change of keys: `previous` are the old keys.
    /// If the outbox still holds the `addDevice` of the new ones, the database logs in with
    /// the old keys until the relay stores it. If it has left the outbox, the relay answered
    /// but whether it stored it is not known: the database logs in with the new keys, and
    /// [`Action::ForgetPreviousKeys`] follows only once that login works; if the relay does
    /// not know them (`notDevice`) the database stops, keeping both keys.
    pub(super) fn resume_previous_keys(&mut self, previous: PrivateKeys) -> Result<(), Error> {
        let add = self
            .outbox_entries
            .iter()
            .filter_map(|bytes| Entry::decode(bytes).ok())
            .find(|entry| match &entry.body().kind {
                Kind::AddDevice { device_keys } => device_keys.fingerprint() == self.fingerprint,
                _ => false,
            })
            .map(|entry| entry.hash());
        if self
            .known_ids(&previous.public_keys().fingerprint())
            .is_empty()
        {
            return Err(Error::InvalidValue);
        }
        self.lifecycle.previous = Some(Previous {
            keys: previous,
            add,
            checking: None,
        });
        Ok(())
    }

    /// The relay's answer for an entry of the outbox (`appended`): a reset or the entry adding
    /// new keys may finish.
    ///
    /// An entry refused for good leaves the device list, with those built on it, so the list
    /// stays the one the others hold. The `addDevice` of new keys refused for good brings the
    /// old keys back for logging in, still sealing nothing under their id (another holder uses
    /// it, 7.9), and asks for other keys ([`NewKeysReason::KeysRefused`]); a reset is possible
    /// meanwhile.
    pub(super) fn own_entry_answered(&mut self, hash: &Hash, code: u64, out: &mut Vec<Action>) {
        let outdated = code == ErrorCode::ListChanged.code();
        if let Some(add) = self.paired_adds.get_mut(hash) {
            let kind = self.list.entry(hash).map(|entry| &entry.body().kind);
            add.answer = Some(match kind {
                _ if code == 0 => AddAnswer::Stored,
                Some(Kind::AddDevice { device_keys }) if outdated => {
                    AddAnswer::Outdated(device_keys.clone())
                }
                _ => AddAnswer::Refused,
            });
        }
        // Another device's entry, passed on because the relay lacked it: its refusal is the
        // relay's business, not a reason to change this device's list.
        let made_here = self.list.entry(hash).is_some_and(|entry| {
            let signer = entry.body().signer;
            // Also one that keys replaced since signed, when a restart came before the answer.
            self.is_own_key(&signer)
                || (signer == self.list.identity() && self.lifecycle.reset == Some(*hash))
        });
        if self.passed_on.remove(hash) || !made_here {
            return;
        }
        let adds_new_keys = self
            .lifecycle
            .previous
            .as_ref()
            .is_some_and(|previous| previous.add == Some(*hash));
        if adds_new_keys && code != 0 {
            // Not forgotten on the relay's word: checked against the list it serves first.
            let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::InvalidEntry);
            self.check_new_keys_refusal(*hash, code);
            return;
        }
        let entry = self.list.entry(hash).cloned();
        if code == 0
            && let Some(entry) = &entry
        {
            self.change_stored(entry, out);
        }
        // One made on a list with too many heads is made again on the newest.
        let starts_epoch = entry.is_some_and(|entry| entry.body().epoch().is_some());
        if starts_epoch && !outdated {
            if code == 0 {
                self.end_epoch_refusal(true);
            } else {
                // The rotation did not happen: no write goes under the epoch key it replaced,
                // which a removed device may hold.
                let before = self.list.state();
                let (after, _) = self.list.without(hash);
                let devices: Vec<Fingerprint> = before
                    .known_device_ids()
                    .keys()
                    .filter(|d| !before.is_current(d) && after.state().is_current(d))
                    .copied()
                    .collect();
                let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::InvalidEntry);
                // Added to any hold already there: every device a refused entry removed
                // stays out of what is sealed.
                let mut held = self.lifecycle.epoch_refused.take().unwrap_or(SealingHeld {
                    entries: Vec::new(),
                    devices: Vec::new(),
                    rotation: false,
                    error: code,
                });
                let rotation = self
                    .list
                    .entry(hash)
                    .is_some_and(|entry| matches!(entry.body().kind, Kind::Rotate(_)));
                held.entries.push(*hash);
                held.devices.extend(devices);
                held.devices.sort_unstable();
                held.devices.dedup();
                held.rotation |= rotation;
                held.error = code;
                self.lifecycle.epoch_refused = Some(held.clone());
                out.push(Action::SealingHeld {
                    sync_id: self.sync_id,
                    held: Some(held),
                });
                self.set_error(code.name(), Some(code), None);
            }
        }
        if code != 0 {
            self.forget_own_entry(hash, out);
        }
        if self.lifecycle.reset == Some(*hash) {
            self.lifecycle.reset = None;
        }
        if self.lifecycle.rotating == Some(*hash) && code != 0 {
            self.lifecycle.rotating = None;
            self.lifecycle.rotation_outdated = outdated;
        }
        let Some(previous) = &self.lifecycle.previous else {
            return;
        };
        if previous.add != Some(*hash) {
            return;
        }
        if code == 0 {
            self.keys_replaced(out);
            self.relogin();
        }
    }

    /// The relay refused the entry `add` that adds the new keys, with `code`: the old keys log
    /// in and ask for it by hash, and the answer decides ([`DatabaseSync::new_keys_checked`]).
    fn check_new_keys_refusal(&mut self, add: Hash, code: ErrorCode) {
        let Some(previous) = self.lifecycle.previous.as_mut() else {
            return;
        };
        previous.add = None;
        previous.checking = Some(Checking {
            add,
            code,
            asked: false,
        });
        self.relogin();
    }

    /// The entry adding the new keys was built on one the relay refused with `code`, and left the
    /// list with it: checked as if it was refused itself.
    pub(super) fn check_new_keys_left_out(&mut self, code: ErrorCode) {
        let add = self.lifecycle.previous.as_ref().and_then(|p| p.add);
        if let Some(add) = add.filter(|add| self.list.entry(add).is_none()) {
            self.check_new_keys_refusal(add, code);
        }
    }

    /// The entry adding the new keys, while a refusal of it is checked: asked for by hash at
    /// the next `fetchEntries`.
    pub(super) fn wanted_new_keys_entry(&mut self) -> Option<Hash> {
        let checking = self.lifecycle.previous.as_mut()?.checking.as_mut()?;
        checking.asked = self.session == Session::Open;
        Some(checking.add)
    }

    /// The relay's `entries`, while a refusal of the entry adding new keys is checked: if they
    /// hold it, the relay stores it after all, and the old keys may go; if the reply asked for
    /// it and is the last, the refusal stands ([`DatabaseSync::new_keys_refused`]).
    pub(super) fn new_keys_checked(
        &mut self,
        entries: &[Vec<u8>],
        more: bool,
        out: &mut Vec<Action>,
    ) {
        let Some(checking) = self.lifecycle.previous.as_ref().and_then(|p| p.checking) else {
            return;
        };
        if !checking.asked {
            return;
        }
        let served = entries
            .iter()
            .any(|bytes| Entry::decode(bytes).is_ok_and(|entry| entry.hash() == checking.add));
        if served {
            self.keys_replaced(out);
            self.relogin();
        } else if !more {
            self.set_error(checking.code.name(), Some(checking.code), None);
            self.new_keys_refused(out);
        }
    }

    /// The new keys' login after a restart was refused with `notDevice`: checked as a refusal
    /// of the entry that adds them, from the list.
    pub(crate) fn new_keys_login_refused(&mut self, out: &mut Vec<Action>) {
        let new = self.fingerprint;
        let add = self
            .list
            .entries()
            .find(|entry| {
                matches!(&entry.body().kind, Kind::AddDevice { device_keys }
                    if device_keys.fingerprint() == new)
            })
            .map(Entry::hash);
        if let Some(add) = add {
            self.check_new_keys_refusal(add, ErrorCode::NotDevice);
        } else {
            let code = ErrorCode::NotDevice;
            self.set_error(code.name(), Some(code), None);
            self.new_keys_refused(out);
        }
    }

    /// Takes an own entry the relay refused for good out of the device list, with the entries
    /// built on it, and out of the outbox ([`Action::ForgetEntries`]).
    pub(super) fn forget_own_entry(&mut self, hash: &Hash, out: &mut Vec<Action>) {
        if self.list.entry(hash).is_none() {
            return;
        }
        let (list, left_out) = self.list.without(hash);
        // The keys of epochs those entries started go too: no entry names them any more, so
        // nothing is sealed under them, and no device is granted them.
        let started: Vec<(u32, [u8; 32])> = left_out
            .iter()
            .filter_map(|left| self.list.entry(left))
            .filter_map(|entry| {
                let epoch = entry.body().epoch()?;
                let (check, _) = entry.body().key_check_and_grant()?;
                Some((epoch, *check))
            })
            .collect();
        for (epoch, check) in &started {
            if !list.opening_key_checks(*epoch).contains(check) {
                self.keys.forget(*epoch, check);
            }
        }
        self.list = list;
        self.outbox_entries.retain(|bytes| {
            Entry::decode(bytes).map_or(true, |entry| !left_out.contains(&entry.hash()))
        });
        out.push(Action::ForgetEntries {
            sync_id: self.sync_id,
            hashes: left_out,
        });
        self.after_list_change();
    }

    /// The relay stored the entry adding the new keys: the old ones may go, and are kept by
    /// fingerprint as this device's earlier keys.
    fn keys_replaced(&mut self, out: &mut Vec<Action>) {
        let Some(previous) = self.lifecycle.previous.take() else {
            return;
        };
        let fingerprint = previous.keys.public_keys().fingerprint();
        let sequence = self.reports.sequence;
        self.lifecycle.earlier_keys.push((fingerprint, sequence));
        out.push(Action::ForgetPreviousKeys {
            sync_id: self.sync_id,
            fingerprint,
            sequence,
        });
        if let Some(reason) = self.lifecycle.newer_keys_needed.take() {
            self.needs_new_keys(reason);
        }
    }

    /// The relay refused the entry adding the new keys for good (at once, or learned at a
    /// login with them after a restart): it leaves the list, the old keys are the database's
    /// again, and other keys are asked for. Nothing is sealed under the old id meanwhile.
    pub(crate) fn new_keys_refused(&mut self, out: &mut Vec<Action>) {
        let Some(previous) = self.lifecycle.previous.take() else {
            return;
        };
        let new = self.fingerprint;
        let checked = previous.checking.map(|checking| checking.add);
        let add = previous.add.or(checked).or_else(|| {
            self.outbox_entries
                .iter()
                .filter_map(|bytes| Entry::decode(bytes).ok())
                .chain(self.list.entries().cloned())
                .find(|entry| {
                    matches!(&entry.body().kind, Kind::AddDevice { device_keys }
                        if device_keys.fingerprint() == new)
                })
                .map(|entry| entry.hash())
        });
        if let Some(add) = add {
            self.forget_own_entry(&add, out);
            self.drop_grants_without_entry();
            self.keep_outbox(out);
        }
        let old = previous.keys.public_keys().fingerprint();
        self.device = previous.keys;
        self.fingerprint = old;
        self.own_ids = self.known_ids(&old);
        self.lifecycle.new_keys_needed = None;
        self.lifecycle.newer_keys_needed = None;
        self.needs_new_keys(NewKeysReason::KeysRefused);
        if self.session != Session::Stopped {
            self.session = Session::Closed;
        }
    }

    /// Whether the database logs in with new keys after a restart, to learn whether the relay
    /// stored the entry adding them.
    pub(crate) fn is_confirming_keys(&self) -> bool {
        self.lifecycle
            .previous
            .as_ref()
            .is_some_and(|p| p.add.is_none() && p.checking.is_none())
    }

    /// The session opened: after a restart, a login with the new keys says the relay stored
    /// the entry adding them, so the old ones may go.
    pub(super) fn lifecycle_logged_in(&mut self) {
        if let Some(checking) = self
            .lifecycle
            .previous
            .as_mut()
            .and_then(|p| p.checking.as_mut())
        {
            checking.asked = false;
            self.entries_due = true;
        }
        if self.is_confirming_keys() {
            let mut out = Vec::new();
            self.keys_replaced(&mut out);
            self.queued.extend(out);
        }
    }

    /// Whether `fingerprint` is of this device's keys: now, or before a change of keys.
    pub(super) fn is_own_key(&self, fingerprint: &Fingerprint) -> bool {
        let previous = self.lifecycle.previous.as_ref();
        *fingerprint == self.fingerprint
            || previous.is_some_and(|p| p.keys.public_keys().fingerprint() == *fingerprint)
            || self
                .lifecycle
                .earlier_keys
                .iter()
                .any(|(f, _)| f == fingerprint)
    }

    /// This device's earlier keys no other copy reports under: a report under them newer than
    /// the replacement is another copy's (7.9).
    pub(super) fn own_earlier_keys(&self) -> Vec<Fingerprint> {
        self.lifecycle
            .earlier_keys
            .iter()
            .filter(|(fingerprint, sequence)| {
                self.reports
                    .latest(fingerprint)
                    .is_none_or(|latest| latest.sequence <= *sequence)
            })
            .map(|(fingerprint, _)| *fingerprint)
            .collect()
    }

    /// The outbox was answered: a reset sent as the identity is over, and a device that left
    /// stops.
    pub(super) fn outbox_answered(&mut self) {
        // A reset the relay refused is made again in the same session.
        // So is an entry that adds this device.
        if !self.outbox_entries.is_empty() || self.is_identity_entry_due() {
            return;
        }
        if self.lifecycle.identity.take().is_some() {
            self.relogin();
        }
        if std::mem::take(&mut self.lifecycle.removal.stop_when_sent) {
            self.stop(ErrorCode::DeviceRemoved);
        }
    }

    /// Logs in again on the same connection, with the keys [`DatabaseSync::login_keys`] gives.
    pub(super) fn relogin(&mut self) {
        if self.session == Session::Open {
            self.session = Session::Closed;
        }
    }

    /// Ends the hold on sealing after refused own epoch entries when the relay serves every one
    /// after all, or when no device they removed is current any more and no refused rotation
    /// waits; `stored`: an own epoch entry was just stored, which is what a refused rotation
    /// waits for. The caller is told of each change, to keep the hold.
    fn end_epoch_refusal(&mut self, stored: bool) {
        let Some(held) = &mut self.lifecycle.epoch_refused else {
            return;
        };
        let state = self.list.state();
        // A refused rotation is done once an own epoch entry is stored, or another device's
        // rotation gave the list a current epoch again.
        let rotation_done =
            held.rotation && (stored || (!state.needs_rotation() && state.epoch().is_some()));
        if rotation_done {
            held.rotation = false;
        }
        let served = held
            .entries
            .iter()
            .all(|entry| self.list.entry(entry).is_some());
        let ends = served
            || (!held.rotation && !held.devices.iter().any(|device| state.is_current(device)));
        let now = if ends {
            self.lifecycle.epoch_refused = None;
            None
        } else if rotation_done {
            Some(held.clone())
        } else {
            return;
        };
        self.queued.push(Action::SealingHeld {
            sync_id: self.sync_id,
            held: now,
        });
    }

    /// After the list changed: this device removed (it stops, or once its own removal is sent),
    /// or current again (`reinstated`): only an entry that shows its add stands after all, such
    /// as a removal of the device that added it which saw the add, does that (6.4). A relay
    /// that checks (6.7) never holds a list where that can happen.
    pub(super) fn removal_after_list_change(&mut self) {
        self.end_epoch_refusal(false);
        let removal = &mut self.lifecycle.removal;
        if self.list.state().removed().contains(&self.fingerprint) {
            removal.was_removed = !removal.left;
            if self.outbox_entries.is_empty() && self.lifecycle.identity.is_none() {
                self.stop(ErrorCode::DeviceRemoved);
            } else {
                removal.stop_when_sent = true;
            }
        } else if self.list.state().is_current(&self.fingerprint)
            && std::mem::take(&mut removal.was_removed)
        {
            removal.stop_when_sent = false;
            self.notice(Notice::Reinstated);
            if self.session == Session::Stopped {
                self.session = Session::Closed;
                self.error = None;
            }
        }
    }

    /// Whether this device left by itself (7.7): it never logs in again.
    #[must_use]
    pub fn has_left(&self) -> bool {
        self.lifecycle.removal.left
    }

    /// Adds a `rotate` when the list needs one (6.5): no epoch entry of the highest epoch saw
    /// every removal point, for example after a device left by itself. Any current device does
    /// it; if two do at once, the lowest hash wins. A device that no other gave the current
    /// epoch's key for three exchanges adds one too: every device current gets the new key.
    ///
    /// # Errors
    ///
    /// The random source's error; the rotation is tried again at the next event.
    pub(super) fn rotate_if_needed<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if let Some(hash) = self.lifecycle.rotating
            && self
                .outbox_entries
                .iter()
                .any(|bytes| Entry::decode(bytes).is_ok_and(|entry| entry.hash() == hash))
        {
            return Ok(());
        }
        self.lifecycle.rotating = None;
        let keyless = self.is_left_without_a_key(now) && self.target.is_none();
        let state = self.list.state();
        if !(state.needs_rotation() || keyless)
            || self.is_new_epoch_pending()
            || self.lifecycle.rotation_outdated
            || !state.is_current(&self.fingerprint)
            || !self.lifecycle.is_settled()
            // The relay does not know this device yet.
            || self.is_recovering()
            || state.heads().len() > MAX_PARENTS
        {
            return Ok(());
        }
        let recipients: Vec<Fingerprint> = state.current().iter().copied().collect();
        let epoch = state.highest_epoch() + 1;
        match self.start_epoch(epoch, Kind::Rotate, &recipients, None, random, out) {
            Ok(()) => {
                self.lifecycle.rotating = self.list.state().heads().iter().next_back().copied();
                if keyless {
                    self.rotated_without_a_key(now);
                }
                Ok(())
            }
            Err(SendError::Random(error)) => Err(error),
            Err(SendError::Refused(error)) => {
                self.set_error(error.name(), None, None);
                Ok(())
            }
        }
    }

    /// Makes an entry that starts `epoch` with a new random key: `kind` given the epoch's
    /// fields, signed by `identity` if given (a reset) or by this device, with grants of the key
    /// to `recipients`. Takes it into the list, keeps the key, stores this device's grant, and
    /// puts the entry and grants in the outbox.
    pub(super) fn start_epoch<R: RandomSource + ?Sized>(
        &mut self,
        epoch: u32,
        kind: impl FnOnce(EpochStart) -> Kind,
        recipients: &[Fingerprint],
        identity: Option<&PrivateKeys>,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let rand = SendError::Random;
        let mut bytes = [0; 32];
        random.fill_random(&mut bytes).map_err(rand)?;
        let key = Key::from_bytes(bytes);
        zeroize::Zeroize::zeroize(&mut bytes);
        let signer = identity.unwrap_or(&self.device);
        let identity_keys = self
            .list
            .public_keys(&self.list.identity())
            .ok_or(SendError::Refused(Error::InvalidValue))?;
        let identity_grant =
            make_grant(&self.sync_id, epoch, &key, identity_keys, signer, random).map_err(rand)?;
        let start = EpochStart {
            epoch,
            key_check: database_key_check(&key, &self.sync_id, epoch),
            identity_grant,
        };
        let entry = self.sign_entry(kind(start), signer, random)?;
        let mut grants = Vec::new();
        let mut own = None;
        for recipient in recipients {
            let Some(keys) = self.list.public_keys(recipient) else {
                continue;
            };
            let grant =
                make_grant(&self.sync_id, epoch, &key, keys, signer, random).map_err(rand)?;
            if *recipient == self.fingerprint {
                own = Some(grant.clone());
            }
            grants.push(grant);
        }
        self.append(vec![entry], grants, out)
            .map_err(SendError::Refused)?;
        self.keys.insert(epoch, key);
        // A report sealed under the epoch this one replaces would go out under a key a removed
        // device may hold: it is made again under the new epoch.
        self.reports.epoch_started();
        if let Some(grant) = own {
            out.push(Action::StoreGrant {
                sync_id: self.sync_id,
                grant,
            });
        }
        Ok(())
    }

    /// Signs an entry of `kind` after the heads of the list, with `keys`.
    pub(super) fn sign_entry<R: RandomSource + ?Sized>(
        &self,
        kind: Kind,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Vec<u8>, SendError<R::Error>> {
        let parents: Vec<Hash> = self.list.state().heads().iter().copied().collect();
        if parents.is_empty() || parents.len() > MAX_PARENTS {
            return Err(SendError::Refused(Error::InvalidValue));
        }
        let number = parents
            .iter()
            .filter_map(|parent| self.list.entry(parent))
            .map(|entry| entry.body().number)
            .max()
            .unwrap_or(0)
            + 1;
        let body = Body {
            sync_id: self.sync_id,
            number,
            parents,
            signer: keys.public_keys().fingerprint(),
            kind,
        };
        Entry::sign(body, keys, random)
            .map(|entry| entry.encode())
            .map_err(SendError::Random)
    }

    /// The device ids of `device` in the list.
    pub(super) fn known_ids(&self, device: &Fingerprint) -> Vec<DeviceId> {
        self.list
            .state()
            .known_device_ids()
            .get(device)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The cut-offs of every id of `device` that a removal names: the last batch held of each,
    /// contiguous from the first.
    pub(super) fn cutoffs_of(&self, device: &Fingerprint) -> BTreeMap<DeviceId, LastBatch> {
        self.known_ids(device)
            .into_iter()
            .map(|id| (id, self.last_held(id, u64::MAX)))
            .collect()
    }

    /// The last batch of `id` held with every batch before it, at most `cap`: the larger of
    /// the batches received and, for an id this device wrote under (its own, or its old keys'
    /// after a change of keys), the last batch the relay holds: its chain's end when no batch
    /// of it waits (a batch the relay never takes is dropped and the chain goes back, 7.5),
    /// else the batch before the first that waits.
    pub(super) fn last_held(&self, id: DeviceId, cap: u64) -> LastBatch {
        let cap = self
            .given_up(&id)
            .map_or(cap, |from| cap.min(from.saturating_sub(1)));
        let received = self.last_received(id, cap);
        let first_waiting = self
            .unacked
            .iter()
            .filter(|batch| batch.device_id() == id)
            .min_by_key(|batch| batch.number());
        let own = match (first_waiting, self.chains.get(&id)) {
            (None, Some(chain)) if chain.number > 0 => Some((chain.number, chain.hash)),
            (Some(batch), _) if batch.number() > 1 => batch
                .previous()
                .map(|previous| (batch.number() - 1, previous)),
            _ => None,
        };
        match own {
            Some((number, hash)) if number <= cap && number > received.number => LastBatch {
                number,
                hash: Some(hash),
            },
            _ => received,
        }
    }

    /// The last batch of `id` received with every batch before it, at most `cap`. The frontier
    /// batch of the snapshot this device started from counts as received, with every batch
    /// before it (8.4, "Counts").
    fn last_received(&self, id: DeviceId, cap: u64) -> LastBatch {
        let mut number = self.processed.get(&id).copied().unwrap_or(0);
        while self.held.contains_key(&(id, number + 1)) {
            number += 1;
        }
        number = number.min(cap);
        while number > 0 {
            // A quarantined batch is not proven to be the id's (9.4 step 7: only the accepted
            // batch after it, naming it, proves it): only batches taken in are named.
            if let Some(link) = self.received_link(id, number)
                && !link.quarantined
            {
                return LastBatch {
                    number,
                    hash: Some(link.hash),
                };
            }
            number -= 1;
        }
        LastBatch {
            number: 0,
            hash: None,
        }
    }
}
