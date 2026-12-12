//! The device side of a database's lifetime (`spec/sync.md` sections 6.5, 7.7 to 7.9):
//! removing devices, leaving, a reset with the recovery words, new keys for a copy, the
//! rotation a list needs, and a removed device's daily login.
//!
//! Each entry made here goes into the list, is stored, and goes into the outbox with its
//! grants, as entries from pairing do ([`DatabaseSync::append`]).

use std::collections::BTreeMap;

use cairndb_crypto::{Key, PrivateKeys, RandomSource, database_key_check, make_grant};

use super::{DatabaseSync, Session};
use crate::SendError;
use crate::device_list::{
    Body, Cutoff, DeviceId, Entry, EpochStart, Fingerprint, Hash, KeyBytes, Kind, LastBatch,
    device_id,
};
use crate::error::Error;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::status::Notice;

/// The cut-off the list already holds for a device id, if any.
type ExistingCutoff<'a> = dyn Fn(&DeviceId) -> Option<Cutoff> + 'a;

/// How long a removed device waits between logins, to learn whether a reset kept it (7.8).
pub(crate) const REMOVED_RETRY: u64 = 24 * 60 * 60 * 1000;

/// The most parents an entry names (6.1).
const MAX_PARENTS: usize = 256;

/// Where a database is in the steps of its lifetime that span several exchanges.
#[derive(Debug, Default)]
pub(super) struct Lifecycle {
    /// The identity's keys while a reset waits to be sent: the database logs in as the
    /// identity, sends its outbox, and forgets them (7.8 step 4).
    identity: Option<PrivateKeys>,
    /// This device's old keys while the entry that adds its new keys waits to be stored: the
    /// database logs in with them until then (7.9).
    previous: Option<Previous>,
    /// Why new keys are needed, once asked for; cleared when they are given.
    new_keys_needed: Option<NewKeysReason>,
    /// Where this device stands about its own removal.
    removal: Removal,
    /// This removed device made a reset that keeps it: `reinstated` once the relay stores it.
    reinstate_when_sent: bool,
    /// The hash of the reset this device made, until the relay answers it.
    reset: Option<Hash>,
    /// This device's earlier keys: fingerprint and the report sequence when replaced.
    earlier_keys: Vec<(Fingerprint, u64)>,
    /// An entry of this device that starts an epoch (a removal, a rotation, a reset), refused
    /// for good and taken out of the list: nothing is sealed until one is stored, so that no
    /// write goes under a key a removed device holds.
    epoch_refused: Option<Hash>,
    /// When a removed device logs in again (7.8).
    retry_login_at: Option<u64>,
    /// The hash of the `rotate` this device made and has not seen stored yet.
    rotating: Option<Hash>,
    /// A reset waits in the outbox but the identity's keys are gone (a restart): the database
    /// does not log in until [`DatabaseSync::give_identity`].
    identity_needed: bool,
    /// The app asked to leave; the `removeDevice` is made once nothing waits to be sent.
    leaving: bool,
}

/// Where a device stands about its own removal.
#[derive(Debug, Default)]
struct Removal {
    /// The device is removed but its own removal waits in the outbox (it leaves by itself):
    /// it stops once the outbox is sent.
    stop_when_sent: bool,
    /// The device was removed: a reset that keeps it is `reinstated` (7.8).
    was_removed: bool,
    /// The device left by itself: once stopped, it does not log in daily to learn of a reset.
    left: bool,
}

/// The old keys, until the entry adding the new ones is stored.
#[derive(Debug)]
struct Previous {
    keys: PrivateKeys,
    /// The hash of the `addDevice` of the new keys while it waits in the outbox; none after a
    /// restart once it has left the outbox, when the relay's answer is not known: the database
    /// then logs in with the new keys, and a login that works says the entry was stored.
    add: Option<Hash>,
}

impl Lifecycle {
    /// Whether no reset or change of keys is under way.
    pub(super) fn is_settled(&self) -> bool {
        self.identity.is_none() && self.previous.is_none() && !self.identity_needed
    }

    /// Whether a reset waits for the identity's keys, given again after a restart.
    pub(super) fn is_identity_needed(&self) -> bool {
        self.identity_needed
    }

    /// Whether an entry of this device that starts an epoch was refused for good, and none
    /// stored since: nothing is sealed.
    pub(super) fn is_epoch_refused(&self) -> bool {
        self.epoch_refused.is_some()
    }

    /// Whether new keys are asked for and not given: nothing is sealed under this device's id.
    pub(super) fn is_new_keys_needed(&self) -> bool {
        self.new_keys_needed.is_some()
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
                .filter(|p| p.add.is_some())
                .map(|p| &p.keys))
            .unwrap_or(&self.device)
    }

    /// Whether this device is current in the list it holds.
    pub(super) fn is_current_device(&self) -> bool {
        self.list.state().is_current(&self.fingerprint)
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

    /// Removes the current devices `devices` (7.7): one `removeDevice` each, in one request,
    /// each naming as cut-offs the last batch this device holds of each of the device's ids,
    /// and starting a new epoch granted to the identity (inside the entry) and to every other
    /// device current before it. The last one's epoch is the one sealed under.
    ///
    /// The cut-offs come from the batches held now: an app that wants as little of a removed
    /// device's work set aside as can be asks for an exchange first and removes once the status
    /// is up to date.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`] when
    /// `devices` is empty, names this device (it leaves with [`DatabaseSync::leave`]), a device
    /// twice or one that is not current, when a reset is under way, or when the list has more
    /// than 256 heads; the random source's error. Entries made before a random failure stay
    /// made and go to the relay.
    pub(crate) fn remove_devices<R: RandomSource + ?Sized>(
        &mut self,
        devices: &[Fingerprint],
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let refused = SendError::Refused;
        if !self.is_current_device() {
            return Err(refused(Error::DeviceRemoved));
        }
        let state = self.list.state();
        let mut seen = devices.to_vec();
        seen.sort_unstable();
        seen.dedup();
        if devices.is_empty()
            || seen.len() != devices.len()
            || devices
                .iter()
                .any(|d| *d == self.fingerprint || !state.is_current(d))
            || !self.lifecycle.is_settled()
        {
            return Err(refused(Error::InvalidValue));
        }
        for device in devices {
            let state = self.list.state();
            let cutoffs = self.cutoffs_of(device, None);
            let recipients: Vec<Fingerprint> = state
                .current()
                .iter()
                .filter(|d| *d != device)
                .copied()
                .collect();
            let epoch = state.highest_epoch() + 1;
            let kind = |start| Kind::RemoveDevice {
                device: *device,
                cutoffs,
                epoch: Some(start),
            };
            self.start_epoch(epoch, kind, &recipients, None, random, out)?;
        }
        Ok(())
    }

    /// This device leaves by itself (7.7): a `removeDevice` naming itself, with no epoch, and as
    /// cut-offs the last batch it sealed under each of its ids. Another device rotates (6.5). The
    /// database stops once the entry is sent.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`] while
    /// a reset or a change of keys is under way; the random source's error.
    pub(crate) fn leave<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let refused = SendError::Refused;
        if !self.is_current_device() {
            return Err(refused(Error::DeviceRemoved));
        }
        if !self.lifecycle.is_settled() {
            return Err(refused(Error::InvalidValue));
        }
        self.lifecycle.leaving = true;
        self.leave_if_ready(random, out).map_err(SendError::Random)
    }

    /// Makes the `removeDevice` of a leave the app asked for, once every own transaction is
    /// sealed and acknowledged (`pendingUp` is 0, batches under replaced keys' ids included),
    /// so its cut-offs name only batches the relay holds: the relay refuses this device's
    /// logins once the removal is stored. This device's earlier keys are the app's to remove
    /// (7.9): another copy may still use them.
    ///
    /// # Errors
    ///
    /// The random source's error; it is tried again at the next event.
    pub(super) fn leave_if_ready<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if !self.lifecycle.leaving
            || self.pending_up() > 0
            || !self.lifecycle.is_settled()
            || !self.is_current_device()
            || self.list.state().heads().len() > MAX_PARENTS
        {
            return Ok(());
        }
        let ids = self.known_ids(&self.fingerprint);
        let cutoffs = ids
            .into_iter()
            .map(|id| {
                let last = self.chains.get(&id).map_or(
                    LastBatch {
                        number: 0,
                        hash: None,
                    },
                    |chain| LastBatch {
                        number: chain.number,
                        hash: (chain.number > 0).then_some(chain.hash),
                    },
                );
                (id, last)
            })
            .collect();
        let kind = Kind::RemoveDevice {
            device: self.fingerprint,
            cutoffs,
            epoch: None,
        };
        let entry = match self.sign_entry(kind, &self.device, random) {
            Ok(entry) => entry,
            Err(SendError::Random(error)) => return Err(error),
            Err(SendError::Refused(error)) => {
                self.lifecycle.leaving = false;
                self.set_error(error.name(), None, None);
                return Ok(());
            }
        };
        self.lifecycle.leaving = false;
        // Marked before the entry goes into the list, which stops the device's daily login.
        self.lifecycle.removal.left = true;
        if let Err(error) = self.append(vec![entry], Vec::new(), out) {
            self.lifecycle.removal.left = false;
            self.set_error(error.name(), None, None);
        }
        Ok(())
    }

    /// After a restart: a leave the app asked for and not yet made, and a reset in the outbox
    /// whose identity keys are gone ([`Action::IdentityNeeded`]).
    ///
    /// Batches are sealed only under the ids of the current keys: after a change of keys the
    /// ids of the old ones, still given so their batches waiting for the relay can go, are not
    /// this device's to write under.
    pub(super) fn resume_lifecycle(
        &mut self,
        leaving: bool,
        new_keys_needed: Option<NewKeysReason>,
        earlier_keys: Vec<(Fingerprint, u64)>,
    ) {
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
        self.lifecycle.leaving = leaving && self.is_current_device();
        let identity = self.list.identity();
        let reset_waits = self.outbox_entries.iter().any(|bytes| {
            Entry::decode(bytes).is_ok_and(|entry| {
                entry.body().signer == identity && matches!(entry.body().kind, Kind::Reset { .. })
            })
        });
        if reset_waits {
            self.lifecycle.identity_needed = true;
            self.queued.push(Action::IdentityNeeded {
                sync_id: self.sync_id,
            });
        }
    }

    /// The identity's keys again, for a reset that waits in the outbox after a restart (7.8):
    /// the database logs in as the identity, sends it, and forgets them.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when no reset waits for them or `identity` is not the list's
    /// identity.
    pub(crate) fn give_identity(&mut self, identity: PrivateKeys) -> Result<(), Error> {
        if !self.lifecycle.identity_needed
            || identity.public_keys().fingerprint() != self.list.identity()
        {
            return Err(Error::InvalidValue);
        }
        self.lifecycle.identity_needed = false;
        self.lifecycle.identity = Some(identity);
        if self.session == Session::Stopped {
            self.error = None;
        }
        self.session = Session::Closed;
        self.hold = 0;
        Ok(())
    }

    /// A reset with the recovery words (7.8): a `reset` signed by the identity, keeping this
    /// device and `keep`, naming as cut-offs of every other device known in the list the last
    /// batch this device holds of each of its ids (for a device removed before, its cut-off),
    /// and starting a new epoch granted to the identity and to the kept devices. The database
    /// then logs in as the identity, sends it, forgets the identity's keys, and logs in again
    /// as itself. The caller keeps the recovery words if the app keeps them (decision 222).
    ///
    /// The reset is made from the entries and batches this device holds; an app asks for an
    /// exchange first when it can.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when `identity` is not the list's identity, `keep` names a device
    /// no entry adds, no entry adds this device (a device that recovers on a new install joins
    /// first), a reset or a change of keys is under way, or the list has more than 256 heads;
    /// the random source's error.
    pub(crate) fn reset<R: RandomSource + ?Sized>(
        &mut self,
        identity: PrivateKeys,
        keep: &[Fingerprint],
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let refused = SendError::Refused;
        let state = self.list.state();
        let known = state.known_device_ids();
        let mut kept = keep.to_vec();
        kept.push(self.fingerprint);
        kept.sort_unstable();
        kept.dedup();
        if identity.public_keys().fingerprint() != self.list.identity()
            || kept.iter().any(|d| !known.contains_key(d))
            || !self.lifecycle.is_settled()
        {
            return Err(refused(Error::InvalidValue));
        }
        let mut cutoffs = BTreeMap::new();
        for device in known.keys().filter(|d| !kept.contains(d)) {
            let existing = |id: &DeviceId| state.cutoffs().get(id).cloned();
            cutoffs.extend(self.cutoffs_of(device, Some(&existing)));
        }
        let epoch = state.highest_epoch() + 1;
        let kind = |start| Kind::Reset {
            keep: kept.clone(),
            cutoffs,
            epoch: start,
        };
        let was_removed = std::mem::take(&mut self.lifecycle.removal.was_removed);
        if let Err(error) = self.start_epoch(epoch, kind, &kept, Some(&identity), random, out) {
            self.lifecycle.removal.was_removed = was_removed;
            return Err(error);
        }
        self.lifecycle.reinstate_when_sent = was_removed;
        self.lifecycle.reset = self
            .outbox_entries
            .back()
            .and_then(|bytes| Entry::decode(bytes).ok())
            .map(|entry| entry.hash());
        // The relay takes the reset from the identity: log in as it, send, then as this device.
        self.lifecycle.identity = Some(identity);
        if self.session != Session::Closed {
            self.session = Session::Closed;
            self.in_flight = false;
        }
        self.hold = 0;
        Ok(())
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
        self.fingerprint = new;
        self.lifecycle.previous = Some(Previous {
            keys: old,
            add: Some(add),
        });
        self.lifecycle.new_keys_needed = None;
        Ok(())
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
        let starts_epoch = self
            .list
            .entry(hash)
            .is_some_and(|entry| entry.body().epoch().is_some());
        if starts_epoch {
            if code == 0 {
                self.lifecycle.epoch_refused = None;
            } else {
                // The removal (or rotation, or reset) did not happen: no write goes under the
                // epoch key it replaced, which a removed device may hold, until the app acts.
                self.lifecycle.epoch_refused = Some(*hash);
                let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::InvalidEntry);
                self.set_error(code.name(), Some(code), None);
            }
        }
        if code != 0 {
            self.forget_own_entry(hash, out);
        }
        if self.lifecycle.reset == Some(*hash) {
            self.lifecycle.reset = None;
            if code != 0 {
                // Refused for good: not reinstated; the error says why.
                self.lifecycle.reinstate_when_sent = false;
                let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::InvalidEntry);
                self.set_error(code.name(), Some(code), None);
            }
        }
        if self.lifecycle.rotating == Some(*hash) && code != 0 {
            self.lifecycle.rotating = None;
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
        } else {
            let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::InvalidEntry);
            self.set_error(code.name(), Some(code), None);
            self.new_keys_refused(out);
        }
    }

    /// Takes an own entry the relay refused for good out of the device list, with the entries
    /// built on it, and out of the outbox ([`Action::ForgetEntries`]).
    fn forget_own_entry(&mut self, hash: &Hash, out: &mut Vec<Action>) {
        if self.list.entry(hash).is_none() {
            return;
        }
        let (list, left_out) = self.list.without(hash);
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
    }

    /// The relay refused the entry adding the new keys for good (at once, or learned at a
    /// login with them after a restart): it leaves the list, the old keys are the database's
    /// again, and other keys are asked for. Nothing is sealed under the old id meanwhile.
    pub(crate) fn new_keys_refused(&mut self, out: &mut Vec<Action>) {
        let Some(previous) = self.lifecycle.previous.take() else {
            return;
        };
        let new = self.fingerprint;
        let add = previous.add.or_else(|| {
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
        }
        let old = previous.keys.public_keys().fingerprint();
        self.device = previous.keys;
        self.fingerprint = old;
        self.own_ids = self.known_ids(&old);
        self.lifecycle.new_keys_needed = None;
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
            .is_some_and(|p| p.add.is_none())
    }

    /// The session opened: after a restart, a login with the new keys says the relay stored
    /// the entry adding them, so the old ones may go.
    pub(super) fn lifecycle_logged_in(&mut self) {
        if self.is_confirming_keys() {
            let mut out = Vec::new();
            self.keys_replaced(&mut out);
            self.queued.extend(out);
        }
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
        if !self.outbox_entries.is_empty() {
            return;
        }
        if self.lifecycle.identity.take().is_some() {
            if std::mem::take(&mut self.lifecycle.reinstate_when_sent) {
                self.notice(Notice::Reinstated);
            }
            self.relogin();
        }
        if std::mem::take(&mut self.lifecycle.removal.stop_when_sent) {
            self.stop(ErrorCode::DeviceRemoved);
        }
    }

    /// Logs in again on the same connection, with the keys [`DatabaseSync::login_keys`] gives.
    fn relogin(&mut self) {
        if self.session == Session::Open {
            self.session = Session::Closed;
        }
    }

    /// After the list changed: this device removed (it stops, or once its own removal is sent),
    /// or kept again by a reset (`reinstated`).
    pub(super) fn removal_after_list_change(&mut self) {
        let removed = self.list.state().removed().contains(&self.fingerprint);
        if removed {
            self.lifecycle.removal.was_removed = !self.lifecycle.removal.left;
            if self.outbox_entries.is_empty() {
                self.stop(ErrorCode::DeviceRemoved);
            } else {
                self.lifecycle.removal.stop_when_sent = true;
            }
        } else if self.is_current_device()
            && std::mem::take(&mut self.lifecycle.removal.was_removed)
        {
            self.lifecycle.retry_login_at = None;
            self.lifecycle.removal.stop_when_sent = false;
            self.notice(Notice::Reinstated);
            if self.session == Session::Stopped {
                self.session = Session::Closed;
                self.error = None;
            }
        }
    }

    /// The database was stopped because this device is removed: it logs in once a day to learn
    /// whether a reset kept it (7.8).
    pub(super) fn stopped_removed(&mut self) {
        self.lifecycle.removal.was_removed = !self.lifecycle.removal.left;
    }

    /// Timers of the lifetime: a removed device's daily login.
    pub(crate) fn lifecycle_tick(&mut self, now: u64) {
        if self.session != Session::Stopped || !self.lifecycle.removal.was_removed {
            self.lifecycle.retry_login_at = None;
            return;
        }
        match self.lifecycle.retry_login_at {
            None => self.lifecycle.retry_login_at = Some(now.saturating_add(REMOVED_RETRY)),
            Some(at) if now >= at => {
                self.lifecycle.retry_login_at = None;
                self.session = Session::Closed;
            }
            Some(_) => {}
        }
    }

    /// When a removed device logs in again.
    pub(super) fn lifecycle_wakes_at(&self) -> Option<u64> {
        self.lifecycle.retry_login_at
    }

    /// Adds a `rotate` when the list needs one (6.5): no epoch entry of the highest epoch saw
    /// every removal point, for example after a device left by itself. Any current device does
    /// it; if two do at once, the lowest hash wins.
    ///
    /// # Errors
    ///
    /// The random source's error; the rotation is tried again at the next event.
    pub(super) fn rotate_if_needed<R: RandomSource + ?Sized>(
        &mut self,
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
        let state = self.list.state();
        if !state.needs_rotation()
            || !state.is_current(&self.fingerprint)
            || !self.lifecycle.is_settled()
            || state.heads().len() > MAX_PARENTS
        {
            return Ok(());
        }
        let recipients: Vec<Fingerprint> = state.current().iter().copied().collect();
        let epoch = state.highest_epoch() + 1;
        match self.start_epoch(epoch, Kind::Rotate, &recipients, None, random, out) {
            Ok(()) => {
                self.lifecycle.rotating = self.list.state().heads().iter().next_back().copied();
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
    fn start_epoch<R: RandomSource + ?Sized>(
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
        if let Some(grant) = own {
            out.push(Action::StoreGrant {
                sync_id: self.sync_id,
                grant,
            });
        }
        Ok(())
    }

    /// Signs an entry of `kind` after the heads of the list, with `keys`.
    fn sign_entry<R: RandomSource + ?Sized>(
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
    fn known_ids(&self, device: &Fingerprint) -> Vec<DeviceId> {
        self.list
            .state()
            .known_device_ids()
            .get(device)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The cut-offs of every id of `device`: the last batch held of each, contiguous from the
    /// first; with `existing`, an id's cut-off already in the list is kept, or lowered to what
    /// is held when it is disputed.
    fn cutoffs_of(
        &self,
        device: &Fingerprint,
        existing: Option<&ExistingCutoff<'_>>,
    ) -> BTreeMap<DeviceId, LastBatch> {
        self.known_ids(device)
            .into_iter()
            .map(|id| {
                let cutoff = existing.and_then(|existing| existing(&id));
                let last = match cutoff {
                    Some(cutoff) if !cutoff.is_disputed() => LastBatch {
                        number: cutoff.number,
                        hash: cutoff.hashes.first().copied(),
                    },
                    Some(cutoff) => self.last_held(id, cutoff.number.saturating_sub(1)),
                    None => self.last_held(id, u64::MAX),
                };
                (id, last)
            })
            .collect()
    }

    /// The last batch of `id` held with every batch before it, at most `cap`: the larger of
    /// the batches received and, for an id this device wrote under (its own, or its old keys'
    /// after a change of keys), the last batch the relay holds: its chain's end when no batch
    /// of it waits (a batch the relay never takes is dropped and the chain goes back, 7.5),
    /// else the batch before the first that waits.
    fn last_held(&self, id: DeviceId, cap: u64) -> LastBatch {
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

    /// The last batch of `id` received with every batch before it, at most `cap`.
    fn last_received(&self, id: DeviceId, cap: u64) -> LastBatch {
        let mut number = self.processed.get(&id).copied().unwrap_or(0);
        while self.held.contains_key(&(id, number + 1)) {
            number += 1;
        }
        number = number.min(cap);
        while number > 0 {
            if let Some(link) = self.held.get(&(id, number)) {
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
