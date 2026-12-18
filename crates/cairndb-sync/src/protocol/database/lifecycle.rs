//! The device side of a database's lifetime (`spec/sync.md` sections 6.5, 7.7 to 7.9):
//! removing devices, leaving, a reset with the recovery words, new keys for a copy, the
//! rotation a list needs, and a removed device's daily login.
//!
//! Each entry made here goes into the list, is stored, and goes into the outbox with its
//! grants, as entries from pairing do ([`DatabaseSync::append`]).

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{Key, PrivateKeys, RandomSource, database_key_check, make_grant};

use super::{DatabaseSync, PairedAdd, Session};
use crate::SendError;
use crate::batch::Gatherer;
use crate::device_list::{
    Body, Cutoff, DeviceId, Entry, EpochStart, Fingerprint, Hash, KeyBytes, Kind, LastBatch,
    device_id,
};
use crate::error::Error;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, NewKeysReason, SealingHeld};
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
    pub(super) previous: Option<Previous>,
    /// Why new keys are needed, once asked for; cleared when they are given.
    new_keys_needed: Option<NewKeysReason>,
    /// Where this device stands about its own removal.
    removal: Removal,
    /// This removed device made a reset that keeps it: `reinstated` once the relay stores it.
    reinstate_when_sent: bool,
    /// The hash of the reset this device made, until the relay answers it.
    reset: Option<Hash>,
    /// A reset the app asked for, made once the relay's entries are fetched as the identity.
    pending_reset: Option<PendingReset>,
    /// The grants of the reset this device made, while the relay has not answered it (not kept
    /// across a restart).
    reset_grants: Vec<Vec<u8>>,
    /// The grants of a reset the relay refused for good, for the outbox to drop.
    refused_grants: Vec<Vec<u8>>,
    /// This device's earlier keys: fingerprint and the report sequence when replaced.
    earlier_keys: Vec<(Fingerprint, u64)>,
    /// An entry of this device that starts an epoch (a removal, a rotation, a reset), refused
    /// for good and taken out of the list: nothing is sealed until one is stored, so that no
    /// write goes under a key a removed device holds.
    pub(super) epoch_refused: Option<SealingHeld>,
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
#[allow(clippy::struct_excessive_bools)] // each flag is one independent fact about the removal
struct Removal {
    /// The device is removed but its own removal waits in the outbox (it leaves by itself):
    /// it stops once the outbox is sent.
    stop_when_sent: bool,
    /// The device list shows this device removed: a reset that keeps it is `reinstated` (7.8).
    /// Set from the list only, never from the relay's word.
    was_removed: bool,
    /// The relay refused this device with `deviceRemoved`, at login or for a request: the
    /// database stops and logs in once a day (7.8), also when the app asks for an exchange. Its
    /// list may not hold the removal yet.
    relay_says_removed: bool,
    /// The device left by itself: once stopped, it does not log in daily to learn of a reset.
    left: bool,
    /// How many removals of this device by others the list holds that a later reset saw and
    /// that leave it current: one more says a reset brought it back (`reinstated`), even when
    /// the list never showed it removed, because the relay said so first (7.8).
    undone: usize,
    /// This device is making a reset: a removal of it the reset undoes is `reinstated` only
    /// once the relay stores it.
    resetting: bool,
}

/// A reset the app asked for, before the relay's entries are fetched.
#[derive(Debug)]
struct PendingReset {
    /// The devices the app chose to keep, besides this one.
    keep: Vec<Fingerprint>,
    /// Those of them current in the list the app was shown: if one is not current once the
    /// relay's entries are in, the list changed under the person's choice.
    shown_current: Vec<Fingerprint>,
    /// Every device the list the app was shown knows: a device current once the relay's
    /// entries are in that is not among them was never shown, and the reset would cut it off.
    shown_known: BTreeSet<Fingerprint>,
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
        self.identity.is_none() && self.previous.is_none() && !self.identity_needed
    }

    /// Whether the app asked this device to leave and the entry is not made yet.
    pub(super) fn is_leaving(&self) -> bool {
        self.leaving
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

    /// The identity's keys, taken out (a test's restart).
    #[cfg(test)]
    pub(super) fn take_identity(&mut self) -> Option<PrivateKeys> {
        self.identity.take()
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

    /// The core writes under an id the keys do not own (7.9): new keys, and until then nothing
    /// sealed or reported.
    pub(crate) fn id_not_owned(&mut self) {
        self.needs_new_keys(NewKeysReason::IdNotOwned);
    }

    /// Removes the current devices `devices` (7.7): one `removeDevice` each, in one request,
    /// each naming as cut-offs the last batch this device holds of each of the device's ids,
    /// and starting a new epoch granted to the identity (inside the entry) and to every device
    /// current before it that the request does not remove. The last one's epoch is the one
    /// sealed under.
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
            // None of the devices this request removes gets the key of any of its epochs.
            let recipients: Vec<Fingerprint> = state
                .current()
                .iter()
                .filter(|d| !devices.contains(d))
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
        self.lifecycle.leaving = leaving && self.is_current_device();
        self.lifecycle.removal.undone = self.removals_undone();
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
            // Whether the reset brings this device back is read from the list without it, so
            // `reinstated` still comes once the relay stores it.
            let (before, _) = self.list.without(&reset);
            self.lifecycle.reinstate_when_sent =
                before.state().removed().contains(&self.fingerprint);
            self.lifecycle.reset = Some(reset);
            // Its grants are the identity's in the outbox: if the relay refuses the reset for
            // good, they are not sent again.
            self.lifecycle.reset_grants = self
                .outbox_grants
                .iter()
                .filter(|grant| {
                    cairndb_crypto::GrantHeader::read(grant)
                        .is_ok_and(|header| header.maker == identity)
                })
                .cloned()
                .collect();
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
        self.entries_due = true;
        if self.session == Session::Stopped {
            self.error = None;
        }
        self.session = Session::Closed;
        self.hold = 0;
        Ok(())
    }

    /// A reset with the recovery words (7.8). The database logs in as the identity and fetches
    /// the list the relay holds; then [`DatabaseSync::make_pending_reset`] makes one `reset`
    /// from it, signed by the identity, keeping this device and `keep`, naming as cut-offs of
    /// every other device known in the list the last batch this device holds of each of its ids
    /// (for a device removed before, its cut-off), and starting a new epoch granted to the
    /// identity and to the kept devices. The database sends it, forgets the identity's keys, and
    /// logs in again as itself. The caller keeps the recovery words if the app keeps them
    /// (decision 222). Until the reset is made nothing is stored: after a restart before then
    /// the app asks again.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when `identity` is not the list's identity, `keep` names a device
    /// no entry adds, no entry adds this device (a device that recovers on a new install joins
    /// first), or a reset or a change of keys is under way.
    pub(crate) fn reset<R: RandomSource + ?Sized>(
        &mut self,
        identity: PrivateKeys,
        keep: &[Fingerprint],
        _random: &R,
        _out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let refused = SendError::Refused;
        let state = self.list.state();
        let known = state.known_device_ids();
        if identity.public_keys().fingerprint() != self.list.identity()
            || !known.contains_key(&self.fingerprint)
            || keep.iter().any(|d| !known.contains_key(d))
            || !self.lifecycle.is_settled()
        {
            return Err(refused(Error::InvalidValue));
        }
        let mut chosen = keep.to_vec();
        chosen.sort_unstable();
        chosen.dedup();
        chosen.retain(|d| *d != self.fingerprint);
        let shown_current = chosen
            .iter()
            .copied()
            .filter(|d| state.is_current(d))
            .collect();
        let shown_known = known.keys().copied().collect();
        self.lifecycle.pending_reset = Some(PendingReset {
            keep: chosen,
            shown_current,
            shown_known,
        });
        // Log in as the identity, fetch what the relay holds, make the one reset from that list,
        // send it, then log in as this device.
        self.lifecycle.identity = Some(identity);
        self.entries_due = true;
        if self.session != Session::Closed {
            self.session = Session::Closed;
            self.in_flight = false;
        }
        self.hold = 0;
        Ok(())
    }

    /// Whether a reset waits to be made once the relay's entries are fetched.
    pub(super) fn is_reset_pending(&self) -> bool {
        self.lifecycle.pending_reset.is_some()
    }

    /// While logged in as the identity, once the relay served every entry it holds: makes the
    /// one reset the app asked for, from that list (7.8 step 2). If a device the app chose was
    /// current in the list the app was shown and is not any more, or a device is current that
    /// the list the app was shown did not know (the reset would cut it off unseen), the list
    /// changed under the person's choice: nothing is signed, the identity's session ends, and
    /// [`Notice::ResetNotMade`] says why. No device the app did not choose is ever kept.
    ///
    /// # Errors
    ///
    /// The random source's error; it is tried again before the next request.
    pub(super) fn make_pending_reset<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if self.entries_due || self.in_flight {
            return Ok(());
        }
        let Some(pending) = self.lifecycle.pending_reset.take() else {
            return Ok(());
        };
        let state = self.list.state();
        if pending.shown_current.iter().any(|d| !state.is_current(d))
            || state
                .current()
                .iter()
                .any(|d| !pending.shown_known.contains(d))
        {
            self.reset_not_made("listChanged");
            return Ok(());
        }
        let Some(identity) = self.lifecycle.identity.take() else {
            return Ok(());
        };
        let made = self.make_reset(&identity, &pending.keep, random, out);
        match made {
            Ok(()) => {
                self.lifecycle.identity = Some(identity);
                Ok(())
            }
            Err(SendError::Random(error)) => {
                self.lifecycle.identity = Some(identity);
                self.lifecycle.pending_reset = Some(pending);
                Err(error)
            }
            Err(SendError::Refused(error)) => {
                // More than 256 heads, or a chosen device no entry adds any more.
                self.lifecycle.identity = Some(identity);
                self.reset_not_made(error.name());
                Ok(())
            }
        }
    }

    /// The reset is not made: the identity's keys go, the database logs in as itself again, and
    /// the app learns why, with the list as it is now in the status.
    fn reset_not_made(&mut self, reason: &'static str) {
        self.lifecycle.pending_reset = None;
        self.lifecycle.identity = None;
        self.notice(Notice::ResetNotMade { reason });
        if std::mem::take(&mut self.lifecycle.removal.stop_when_sent) {
            self.stop(ErrorCode::DeviceRemoved);
        } else {
            self.relogin();
        }
    }

    /// Makes a `reset` after the heads of the list, signed by `identity`, keeping this device and
    /// `keep` ([`DatabaseSync::reset`]).
    fn make_reset<R: RandomSource + ?Sized>(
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
        let by_cascade = self.removed_by_trusted_cascade();
        for device in known.keys().filter(|d| !kept.contains(d)) {
            let existing = |id: &DeviceId| self.trusted_cutoff(id, &by_cascade);
            cutoffs.extend(self.cutoffs_of(device, Some(&existing)));
        }
        let epoch = state.highest_epoch() + 1;
        let kind = |start| Kind::Reset {
            keep: kept.clone(),
            cutoffs,
            epoch: start,
        };
        let removal = &mut self.lifecycle.removal;
        let was_removed = std::mem::take(&mut removal.was_removed);
        let undone = removal.undone;
        let grants_before = self.outbox_grants.len();
        self.lifecycle.removal.resetting = true;
        let made = self.start_epoch(epoch, kind, &kept, Some(identity), random, out);
        self.lifecycle.removal.resetting = false;
        if let Err(error) = made {
            self.lifecycle.removal.was_removed = was_removed;
            self.lifecycle.removal.undone = undone;
            return Err(error);
        }
        self.lifecycle.reinstate_when_sent |= was_removed;
        if self.is_current_device() {
            self.lifecycle.removal.stop_when_sent = false;
        }
        self.lifecycle.reset_grants = self
            .outbox_grants
            .iter()
            .skip(grants_before)
            .cloned()
            .collect();
        self.lifecycle.reset = self
            .outbox_entries
            .back()
            .and_then(|bytes| Entry::decode(bytes).ok())
            .map(|entry| entry.hash());
        Ok(())
    }

    /// The grants of a reset the relay refused for good, once: they are not sent again.
    pub(super) fn take_refused_reset_grants(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.lifecycle.refused_grants)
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
        self.fingerprint = new;
        self.lifecycle.previous = Some(Previous {
            keys: old,
            add: Some(add),
            checking: None,
        });
        self.lifecycle.new_keys_needed = None;
        Ok(())
    }

    /// Whether this device may add a device through pairing now (section 9): it is current, it
    /// joined, and no reset, change of keys or leave is under way.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`]
    /// otherwise.
    pub(crate) fn check_can_pair(&self) -> Result<(), Error> {
        if !self.is_current_device() {
            return Err(Error::DeviceRemoved);
        }
        if self.target.is_some() || !self.lifecycle.is_settled() || self.lifecycle.is_leaving() {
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
    /// it has not answered.
    pub(crate) fn take_paired_add(&mut self, hash: &Hash) -> Option<bool> {
        let answer = self.paired_adds.get(hash)?.answer?;
        self.paired_adds.remove(hash);
        Some(answer)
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
            .filter_map(|add| Some((add.fingerprint, add.answer?)))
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
                    Kind::AddDevice { device_keys } => (device_keys.fingerprint(), Some(true)),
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
        if let Some(add) = self.paired_adds.get_mut(hash) {
            add.answer = Some(code == 0);
        }
        // Another device's entry, passed on because the relay lacked it: its refusal is the
        // relay's business, not a reason to change this device's list.
        let made_here = self.list.entry(hash).is_some_and(|entry| {
            let signer = entry.body().signer;
            let previous = self
                .lifecycle
                .previous
                .as_ref()
                .map(|p| p.keys.public_keys().fingerprint());
            signer == self.fingerprint
                || Some(signer) == previous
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
        let starts_epoch = self
            .list
            .entry(hash)
            .is_some_and(|entry| entry.body().epoch().is_some());
        if starts_epoch {
            if code == 0 {
                self.end_epoch_refusal(true);
            } else {
                // The removal (or rotation, or reset) did not happen: no write goes under the
                // epoch key it replaced, which a removed device may hold, nor under a later one
                // granted to that device, until the app removes it again or resets.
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
            let grants = std::mem::take(&mut self.lifecycle.reset_grants);
            if code != 0 {
                self.lifecycle.refused_grants = grants;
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
    fn forget_own_entry(&mut self, hash: &Hash, out: &mut Vec<Action>) {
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
            if !list.epoch_key_checks(*epoch).contains(check) {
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
            .is_some_and(|p| p.add.is_none() && p.checking.is_none())
    }

    /// The session opened: after a restart, a login with the new keys says the relay stored
    /// the entry adding them, so the old ones may go.
    pub(super) fn lifecycle_logged_in(&mut self) {
        self.lifecycle.removal.relay_says_removed = false;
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
    /// or kept again by a reset (`reinstated`).
    pub(super) fn removal_after_list_change(&mut self) {
        self.end_epoch_refusal(false);
        let removed = self.list.state().removed().contains(&self.fingerprint);
        let undone = self.removals_undone();
        let newly_undone = undone > self.lifecycle.removal.undone;
        self.lifecycle.removal.undone = undone;
        if newly_undone && !removed && self.is_current_device() {
            // Current only through an own reset the relay has not stored: `reinstated` waits for
            // it (7.8).
            let through_own_reset = self.lifecycle.reset.is_some_and(|reset| {
                !self
                    .list
                    .without(&reset)
                    .0
                    .state()
                    .is_current(&self.fingerprint)
            });
            if self.lifecycle.removal.resetting || through_own_reset {
                self.lifecycle.reinstate_when_sent = true;
            } else {
                // A reset made elsewhere brought this device back, whether its list showed it
                // removed or only the relay said so.
                self.lifecycle.removal.was_removed = true;
            }
        }
        if removed {
            self.lifecycle.removal.was_removed = !self.lifecycle.removal.left;
            // A reset waiting to be made may bring it back: it stops once that is settled.
            if self.outbox_entries.is_empty() && self.lifecycle.pending_reset.is_none() {
                self.stop(ErrorCode::DeviceRemoved);
            } else {
                self.lifecycle.removal.stop_when_sent = true;
            }
        } else if self.is_current_device()
            && std::mem::take(&mut self.lifecycle.removal.was_removed)
        {
            self.lifecycle.removal.relay_says_removed = false;
            self.lifecycle.retry_login_at = None;
            self.lifecycle.removal.stop_when_sent = false;
            self.notice(Notice::Reinstated);
            if self.session == Session::Stopped {
                self.session = Session::Closed;
                self.error = None;
            }
        }
    }

    /// The database was stopped because this device is removed, in its list or on the relay's
    /// word: it logs in once a day to learn whether a reset kept it (7.8).
    pub(super) fn stopped_removed(&mut self) {
        self.lifecycle.removal.relay_says_removed = !self.lifecycle.removal.left;
    }

    /// Whether this device is removed, in its list or on the relay's word: it logs in only once
    /// a day, even when the app asks for an exchange (7.8).
    pub(super) fn is_removed(&self) -> bool {
        self.lifecycle.removal.relay_says_removed
            || self.list.state().removed().contains(&self.fingerprint)
    }

    /// How many removals of this device by another device or a reset the list holds that a
    /// later reset saw (6.4 step 1).
    fn removals_undone(&self) -> usize {
        let state = self.list.state();
        let own_ids = self.known_ids(&self.fingerprint);
        self.list
            .entries()
            .filter(|entry| match &entry.body().kind {
                Kind::RemoveDevice { device, .. } => {
                    *device == self.fingerprint && entry.body().signer != self.fingerprint
                }
                Kind::Reset { keep, cutoffs, .. } => {
                    !keep.contains(&self.fingerprint)
                        && own_ids.iter().any(|id| cutoffs.contains_key(id))
                }
                _ => false,
            })
            .map(Entry::hash)
            // A void removal never counted (6.4 step 2): undoing it brings nothing back.
            .filter(|hash| state.superseded().contains(hash) && !state.void().contains(hash))
            .count()
    }

    /// Timers of the lifetime: a removed device's daily login.
    pub(crate) fn lifecycle_tick(&mut self, now: u64) {
        let removal = &self.lifecycle.removal;
        if self.session != Session::Stopped || !(removal.was_removed || removal.relay_says_removed)
        {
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

    /// The cut-off of `id` that a reset keeps (6.4 steps 8 and 9). A `[0, null]` named only by
    /// removals that are not trusted (void, superseded or untrusted) is no cut-off: those
    /// removals could not set the id's work aside, so a reset names what this device holds
    /// instead, as for a device no removal named. A `[0, null]` no removal names, or of a
    /// device in `by_cascade` (the cascade removes it when only trusted removal points count,
    /// [`DatabaseSync::removed_by_trusted_cascade`]), is kept, so a removal signed by a
    /// removed device cannot bring back what the cascade set aside.
    fn trusted_cutoff(&self, id: &DeviceId, by_cascade: &BTreeSet<Fingerprint>) -> Option<Cutoff> {
        let state = self.list.state();
        let cutoff = state.cutoffs().get(id)?;
        if cutoff.number > 0 {
            return Some(cutoff.clone());
        }
        let mut named_at_all = false;
        for entry in self.list.entries() {
            let names = match &entry.body().kind {
                Kind::RemoveDevice { cutoffs, .. } | Kind::Reset { cutoffs, .. } => {
                    cutoffs.contains_key(id)
                }
                _ => false,
            };
            if !names {
                continue;
            }
            let hash = entry.hash();
            named_at_all = true;
            if !state.void().contains(&hash)
                && !state.superseded().contains(&hash)
                && !state.untrusted().contains(&hash)
            {
                return Some(cutoff.clone());
            }
        }
        let device = state
            .known_device_ids()
            .iter()
            .find(|(_, ids)| ids.contains(id))
            .map(|(device, _)| *device);
        let by_cascade = device.is_some_and(|device| by_cascade.contains(&device));
        (!named_at_all || by_cascade).then(|| cutoff.clone())
    }

    /// The devices the cascade (6.4 step 4) removes when only trusted removal points count, as
    /// a fixed point computed once: a device with no trusted removal point of its own, whose
    /// every `create` or `addDevice` that counts is an add signed by a device with trusted
    /// removal points (its own or, by the cascade, its adders') none of which saw that add.
    /// A `create`, or an add by the identity or by a device not removed, stands.
    fn removed_by_trusted_cascade(&self) -> BTreeSet<Fingerprint> {
        let state = self.list.state();
        let mut points: BTreeMap<Fingerprint, BTreeSet<Hash>> = BTreeMap::new();
        for entry in self.list.entries() {
            let hash = entry.hash();
            if state.void().contains(&hash)
                || state.superseded().contains(&hash)
                || state.untrusted().contains(&hash)
            {
                continue;
            }
            match &entry.body().kind {
                Kind::RemoveDevice { device, .. } => {
                    points.entry(*device).or_default().insert(hash);
                }
                Kind::Reset { keep, .. } => {
                    // A point of every device known in what it saw and not kept (6.4 step 3).
                    let seen = self.ancestors(&[hash]);
                    let known: BTreeSet<Fingerprint> = seen
                        .iter()
                        .filter_map(|seen| self.list.entry(seen))
                        .filter_map(|entry| match &entry.body().kind {
                            Kind::Create { device_keys, .. } | Kind::AddDevice { device_keys } => {
                                Some(device_keys.fingerprint())
                            }
                            _ => None,
                        })
                        .collect();
                    for device in known.iter().filter(|d| !keep.contains(d)) {
                        points.entry(*device).or_default().insert(hash);
                    }
                }
                _ => {}
            }
        }
        // Each device's adds that count: (hash, signer), or none when a `create` adds it.
        let mut adds: BTreeMap<Fingerprint, Option<Vec<(Hash, Fingerprint)>>> = BTreeMap::new();
        for entry in self.list.entries() {
            let hash = entry.hash();
            let signer = entry.body().signer;
            // An add void by a reset (step 2) does not count; one void because its signer is
            // removed (step 6) still does, since step 4 reads the adds before that step.
            if state.void().contains(&hash) && !state.removed().contains(&signer) {
                continue;
            }
            match &entry.body().kind {
                Kind::Create { device_keys, .. } => {
                    adds.insert(device_keys.fingerprint(), None);
                }
                Kind::AddDevice { device_keys } => {
                    if let Some(list) = adds
                        .entry(device_keys.fingerprint())
                        .or_insert(Some(Vec::new()))
                    {
                        list.push((hash, signer));
                    }
                }
                _ => {}
            }
        }
        let mut saw = Saw::new(&self.list);
        let mut cascaded = BTreeSet::new();
        loop {
            let mut grew = false;
            for (device, device_adds) in &adds {
                let Some(device_adds) = device_adds else {
                    continue;
                };
                if device_adds.is_empty() || points.contains_key(device) {
                    continue;
                }
                let removes = device_adds.iter().all(|(add, signer)| {
                    points.get(signer).is_some_and(|signer_points| {
                        !signer_points.is_empty()
                            && !signer_points.iter().any(|point| saw.saw(point, add))
                    })
                });
                if removes {
                    let inherited: BTreeSet<Hash> = device_adds
                        .iter()
                        .flat_map(|(_, signer)| points[signer].iter().copied())
                        .collect();
                    points.insert(*device, inherited);
                    cascaded.insert(*device);
                    grew = true;
                }
            }
            if !grew {
                return cascaded;
            }
        }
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
            // A quarantined batch is not proven to be the id's (9.4 step 7: only the accepted
            // batch after it, naming it, proves it): only batches taken in are named.
            if let Some(link) = self.held.get(&(id, number))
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

/// What entries saw (6.4), worked out from the side of the earlier entry: once per entry
/// asked about (an add), its descendants as one bit per entry held. Adds asked about are few
/// next to removal points, so a list a thief made long with removals costs one walk per add.
struct Saw {
    index: BTreeMap<Hash, usize>,
    children: Vec<Vec<usize>>,
    descendants: BTreeMap<usize, Vec<u64>>,
}

impl Saw {
    fn new(list: &crate::device_list::DeviceList) -> Self {
        let index: BTreeMap<Hash, usize> = list
            .entries()
            .enumerate()
            .map(|(at, entry)| (entry.hash(), at))
            .collect();
        let mut children = vec![Vec::new(); index.len()];
        for (at, entry) in list.entries().enumerate() {
            for parent in &entry.body().parents {
                if let Some(&p) = index.get(parent) {
                    children[p].push(at);
                }
            }
        }
        Self {
            index,
            children,
            descendants: BTreeMap::new(),
        }
    }

    /// Whether `later` saw `earlier`: it is `earlier`, or has it as an ancestor.
    fn saw(&mut self, later: &Hash, earlier: &Hash) -> bool {
        let (Some(&from), Some(&to)) = (self.index.get(earlier), self.index.get(later)) else {
            return false;
        };
        let children = &self.children;
        let bits = self.descendants.entry(from).or_insert_with(|| {
            let mut bits = vec![0u64; children.len().div_ceil(64)];
            let mut stack = vec![from];
            while let Some(i) = stack.pop() {
                if bits[i / 64] & (1 << (i % 64)) != 0 {
                    continue;
                }
                bits[i / 64] |= 1 << (i % 64);
                stack.extend(children[i].iter().copied());
            }
            bits
        });
        bits[to / 64] & (1 << (to % 64)) != 0
    }
}
