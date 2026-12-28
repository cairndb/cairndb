//! A change of the database's devices that the app asks for (`spec/sync.md` sections 7.7 and
//! 7.8): removing devices, leaving, and a reset with the recovery words.
//!
//! The change is kept with the caller first ([`Action::Change`]) and signed only while logged in,
//! after an answer of the relay that came after the request, on the relay's newest list, and
//! once this device holds the batches of the devices that go. The relay takes it only if that is
//! still so (6.7). Refused, the entry is forgotten and made anew from what the relay holds then,
//! without asking the person again. The change is over once the relay stored it.

use std::collections::BTreeMap;

use cairndb_crypto::{PrivateKeys, RandomSource};

use super::lifecycle::MAX_PARENTS;
use super::reset_cutoffs::Proven;
use super::{AddAnswer, DatabaseSync, Session};
use crate::SendError;
use crate::device_list::{DeviceId, Entry, Fingerprint, Hash, Kind};
use crate::error::Error;
use crate::protocol::change::{AskedChange, ChangeKind, ChangeWait, PendingChange, WAIT_STEP};
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::Action;
use crate::protocol::message::DatabaseHeads;
use crate::protocol::status::Notice;

/// How long a removal waits for the next batch of a device before it is signed without the rest:
/// a device may send batches that nobody can read. Only the time connected counts, in all
/// connections together.
const STALLED: u64 = 2 * 60 * 1000;
/// The first wait after a second refusal in a row, doubled each time up to [`LONGEST_PAUSE`].
/// Shorter than the time the relay lets nobody else's entries in (6.7), so that some attempt
/// falls within it.
const FIRST_PAUSE: u64 = 250;
const LONGEST_PAUSE: u64 = 8_000;
/// How long the change waits after a refusal that only new batches, or time, can cure.
const LONG_PAUSE: u64 = 30_000;
/// How long a reset that cannot prove everything waits before it asks the relay again, doubled each
/// time up to [`LONGEST_ASK`].
const FIRST_ASK: u64 = 60_000;
const LONGEST_ASK: u64 = 60 * 60 * 1000;
/// An entry the relay takes within this time is waited for.
const SHORT_WAIT: u64 = 60_000;

/// The change asked for, and how far it is.
#[derive(Debug, Default)]
pub(super) struct Change {
    asked: Option<AskedChange>,
    /// What the relay held after the request; none until it answered.
    goal: Option<Goal>,
    /// How long the ids whose batches of the goal are not here were waited for, in milliseconds.
    waited: BTreeMap<DeviceId, u64>,
    /// The same when this connection opened.
    waited_before: BTreeMap<DeviceId, u64>,
    /// Not signed before this time, after a refusal; 0 when free.
    not_before: u64,
    /// The refusals in a row.
    refusals: u32,
    /// The relay refused the last try for a cut-off that was too low.
    too_low: bool,
    /// The identity's keys for a reset, until the database logs in with them.
    identity: Option<PrivateKeys>,
    /// The identity's grants were not looked at since the relay's last heads.
    grants_due: bool,
    /// What a reset proved beyond what is set aside, of each device id. In memory only: after a
    /// restart it is fetched and proven again.
    pub(super) proven: BTreeMap<DeviceId, Proven>,
    /// The highest batch of each id with a cut-off that the relay was seen to hold, in this run.
    pub(super) seen: BTreeMap<DeviceId, u64>,
    /// When the relay is asked again for what is not proven, and the wait before that; 0 while
    /// nothing waits so.
    ask_at: u64,
    ask_wait: u64,
    /// Whether files of this device wait to be uploaded, as the caller last said.
    uploads_wait: bool,
}

/// One fixed target: a device that writes without pause does not move it.
#[derive(Debug)]
struct Goal {
    /// The relay's batch heads.
    batches: BTreeMap<DeviceId, u64>,
    /// What this device held then: what another device must hold before this one leaves.
    held: BTreeMap<DeviceId, u64>,
    /// How much came on this connection, and when that was last looked at.
    here: u64,
    measured: Option<u64>,
}

impl Change {
    /// Whether a change is asked for that the relay has not stored.
    pub(super) fn is_asked(&self) -> bool {
        self.asked.is_some()
    }

    /// The change asked for, and the relay's batch heads when it was, if they came.
    pub(super) fn asked_and_goal(&self) -> Option<(&AskedChange, &BTreeMap<DeviceId, u64>)> {
        self.asked
            .as_ref()
            .zip(self.goal.as_ref().map(|g| &g.batches))
    }

    /// The connection closed: the time until the next one does not count as waiting, and what is
    /// fetched again on that one ends only its own waiting.
    pub(super) fn connection_closed(&mut self) {
        if let Some(goal) = &mut self.goal {
            goal.measured = None;
            goal.here = 0;
        }
        self.waited_before.clone_from(&self.waited);
    }
}

impl DatabaseSync {
    /// Asks to remove the current devices `devices` (7.7). With `anyway`, without waiting for
    /// their last batches. Asked again, the devices are added to those asked for before, which
    /// go on waiting unless `anyway` was given for them too.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`] when
    /// `devices` is empty, names this device (it leaves with [`DatabaseSync::leave`]), a device
    /// twice or one that is not current, or when a leave or a reset is pending.
    pub(crate) fn remove_devices(
        &mut self,
        devices: &[Fingerprint],
        anyway: bool,
        out: &mut Vec<Action>,
    ) -> Result<(), Error> {
        if self.is_out() {
            return Err(Error::DeviceRemoved);
        }
        let mut removes = match &self.change.asked {
            None => BTreeMap::new(),
            Some(before) if before.kind == ChangeKind::Remove => before.removes.clone(),
            Some(_) => return Err(Error::InvalidValue),
        };
        let mut asked = devices.to_vec();
        asked.sort_unstable();
        asked.dedup();
        let state = self.list.state();
        let may_go = |device: &Fingerprint| {
            *device != self.fingerprint
                && (state.is_current(device) || removes.contains_key(device))
        };
        if asked.is_empty() || asked.len() != devices.len() || !asked.iter().all(may_go) {
            return Err(Error::InvalidValue);
        }
        for device in asked {
            *removes.entry(device).or_default() |= anyway;
        }
        let change = AskedChange {
            removes,
            ..AskedChange::new(ChangeKind::Remove, false)
        };
        self.ask(change, out);
        Ok(())
    }

    /// Asks to leave the database (7.7): once every own transaction and every file this device put
    /// ([`DatabaseSync::uploads_wait`]) is stored by the relay and
    /// another current device reported that it holds everything this one holds. With `anyway`,
    /// without that report and those files, and without its unsent writes once their number has not gone
    /// down for [`STALLED`]. Another device
    /// rotates (6.5). This device's earlier keys are the
    /// app's to remove (7.9): another copy may still use them.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device is not current; [`Error::InvalidValue`] while a
    /// removal or a reset is pending.
    pub(crate) fn leave(&mut self, anyway: bool, out: &mut Vec<Action>) -> Result<(), Error> {
        if self.is_out() && !self.is_leaving() {
            return Err(Error::DeviceRemoved);
        }
        if self.change.asked.is_some() && !self.is_leaving() {
            return Err(Error::InvalidValue);
        }
        self.ask(AskedChange::new(ChangeKind::Leave, anyway), out);
        Ok(())
    }

    /// Asks for a reset with the recovery words (7.8), keeping this device and `keep`; `anyway`
    /// as for a removal. It takes the place of a removal that is not signed yet, which is asked
    /// for again if the reset is not made. The identity's keys stay in memory only.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceRemoved`] when this device or one of `keep` is removed: it is paired again
    /// as a new device; [`Error::InvalidValue`] when `identity` is not the list's identity,
    /// `keep` names a device no entry adds, or a leave or a signed change is pending.
    pub(crate) fn reset(
        &mut self,
        identity: PrivateKeys,
        keep: &[Fingerprint],
        anyway: bool,
        out: &mut Vec<Action>,
    ) -> Result<(), Error> {
        let state = self.list.state();
        let known = state.known_device_ids();
        if identity.public_keys().fingerprint() != self.list.identity()
            || keep.iter().any(|device| !known.contains_key(device))
        {
            return Err(Error::InvalidValue);
        }
        if self.is_out() || keep.iter().any(|device| !state.is_current(device)) {
            return Err(Error::DeviceRemoved);
        }
        if self.is_leaving() || self.is_change_signed() || self.lifecycle.is_identity_session() {
            return Err(Error::InvalidValue);
        }
        let mut keep = keep.to_vec();
        keep.sort_unstable();
        keep.dedup();
        keep.retain(|device| *device != self.fingerprint);
        let known = known.keys().copied().collect();
        let mut removes = match &self.change.asked {
            Some(before) => before.removes.clone(),
            None => BTreeMap::new(),
        };
        removes.retain(|device, _| keep.binary_search(device).is_err());
        let change = AskedChange {
            removes,
            keep,
            known,
            ..AskedChange::new(ChangeKind::Reset, anyway)
        };
        self.ask(change, out);
        self.change.identity = Some(identity);
        Ok(())
    }

    /// Whether this device can change nothing: the list shows it removed, or the relay said so.
    fn is_out(&self) -> bool {
        let removed = ErrorCode::DeviceRemoved.name();
        let told = self
            .error
            .as_ref()
            .is_some_and(|error| error.name == removed);
        !self.is_current_device() || self.session == Session::Stopped && told
    }

    /// Gives up the change asked for, if it is not signed yet. A removal that a reset took the
    /// place of is asked for again: it can be given up in turn.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when none is pending, or the relay may have it already.
    pub(crate) fn cancel_change(&mut self, out: &mut Vec<Action>) -> Result<(), Error> {
        if self.change.asked.is_none() || self.is_change_signed() {
            return Err(Error::InvalidValue);
        }
        if self.lifecycle.end_identity_session() {
            self.relogin();
        }
        self.end_reset(out);
        Ok(())
    }

    fn ask(&mut self, mut change: AskedChange, out: &mut Vec<Action>) {
        // One signed before may reach the relay yet: the app still learns what it left out.
        if self.is_change_signed()
            && let Some(before) = &mut self.change.asked
            && before.kind == change.kind
        {
            change.leaves_out = std::mem::take(&mut before.leaves_out);
        }
        let before = self.change.asked.take().filter(|before| {
            before.kind == change.kind
                && before.keep == change.keep
                && before.known == change.known
                && before.removes.keys().eq(change.removes.keys())
        });
        // Asked again, the target stays: it came after the first request.
        let mut goal = None;
        let mut proven = BTreeMap::new();
        let mut waited = BTreeMap::new();
        if let Some(before) = before {
            change.anyway |= before.anyway;
            change.waited = before.waited;
            change.target = before.target;
            change.arrived = before.arrived;
            goal = self.change.goal.take();
            proven = std::mem::take(&mut self.change.proven);
            waited = std::mem::take(&mut self.change.waited);
        }
        self.change = Change {
            asked: Some(change),
            goal,
            waited_before: waited.clone(),
            waited,
            proven,
            seen: std::mem::take(&mut self.change.seen),
            uploads_wait: self.change.uploads_wait,
            ..Change::default()
        };
        self.keep_change(out);
        if self.session == Session::Stopped {
            self.session = Session::Closed;
        }
        self.hold = 0;
        self.ask_for_heads();
    }

    fn keep_change(&self, out: &mut Vec<Action>) {
        out.push(Action::Change {
            sync_id: self.sync_id,
            change: self.change.asked.clone(),
        });
    }

    fn end_change(&mut self, out: &mut Vec<Action>) {
        self.change = Change {
            seen: std::mem::take(&mut self.change.seen),
            ..Change::default()
        };
        self.keep_change(out);
    }

    /// The change ends without being made; the removal a reset took the place of goes on, so that
    /// nothing is sealed under a key that a device to remove holds.
    fn end_reset(&mut self, out: &mut Vec<Action>) {
        let mut removes = match self.change.asked.take() {
            Some(asked) if asked.kind == ChangeKind::Reset => asked.removes,
            _ => BTreeMap::new(),
        };
        let state = self.list.state();
        removes.retain(|device, _| state.is_current(device));
        if removes.is_empty() || !self.is_current_device() {
            self.end_change(out);
            return;
        }
        let removal = AskedChange {
            removes,
            ..AskedChange::new(ChangeKind::Remove, false)
        };
        self.ask(removal, out);
    }

    /// Whether the app asked this device to leave and the relay has not stored it.
    #[must_use]
    pub fn is_leaving(&self) -> bool {
        let asked = self.change.asked.as_ref();
        asked.is_some_and(|asked| asked.kind == ChangeKind::Leave)
    }

    /// Whether files of this device `wait` to be uploaded: a leave waits for them (7.7).
    pub(crate) fn uploads_wait(&mut self, wait: bool) {
        self.change.uploads_wait = wait;
    }

    /// Whether the caller last said, by [`Event::Uploads`](crate::protocol::Event::Uploads), that
    /// files of this device wait to be uploaded.
    #[must_use]
    pub fn waits_for_uploads(&self) -> bool {
        self.change.uploads_wait
    }

    /// Whether devices are about to go by an entry of this device that starts an epoch: until
    /// the relay has it, nothing is sealed under the key they hold, and no rotation is made.
    pub(super) fn is_new_epoch_pending(&self) -> bool {
        self.change
            .asked
            .as_ref()
            .is_some_and(|asked| asked.kind != ChangeKind::Leave)
            || !self.given_up_keys().is_empty()
    }

    /// Whether a reset is asked for and not signed.
    pub(super) fn is_reset_pending(&self) -> bool {
        self.asks_reset() && !self.is_change_signed()
    }

    fn asks_reset(&self) -> bool {
        let asked = self.change.asked.as_ref();
        asked.is_some_and(|asked| asked.kind == ChangeKind::Reset)
    }

    /// Whether a reset waits for the recovery words before it can be signed (a restart).
    pub(super) fn is_words_needed(&self) -> bool {
        self.change.identity.is_none()
            && !self.lifecycle.is_identity_session()
            && self.is_reset_pending()
    }

    /// Whether the outbox holds the entry of the change: the relay may have it.
    pub(super) fn is_change_signed(&self) -> bool {
        self.change.asked.is_some()
            && self.outbox_entries.iter().any(|bytes| {
                Entry::decode(bytes).is_ok_and(|entry| {
                    !self.passed_on.contains(&entry.hash()) && self.carries_out(&entry)
                })
            })
    }

    /// Whether `entry` carries out the change asked for, and not one CairnDB made on its own.
    fn carries_out(&self, entry: &Entry) -> bool {
        let Some(asked) = &self.change.asked else {
            return false;
        };
        self.makes_change(entry)
            && match (&entry.body().kind, asked.kind) {
                (Kind::RemoveDevice { device, .. }, ChangeKind::Remove) => {
                    asked.removes.contains_key(device)
                }
                (Kind::RemoveDevice { device, .. }, ChangeKind::Leave) => {
                    *device == self.fingerprint
                }
                (Kind::Reset { .. }, ChangeKind::Reset) => true,
                _ => false,
            }
    }

    /// Whether `entry` is one that carries out a change made here: one the app asked for, or the
    /// removal of keys given up.
    pub(super) fn makes_change(&self, entry: &Entry) -> bool {
        let signer = entry.body().signer;
        match entry.body().kind {
            // One the replaced keys signed may still be on its way (7.9).
            Kind::RemoveDevice { .. } => self.is_own_key(&signer),
            Kind::Reset { .. } => signer == self.list.identity(),
            _ => false,
        }
    }

    /// Goes on with a change after a restart. One whose entry is in the outbox waits for the
    /// relay's answer; a reset that is not signed needs the recovery words again.
    pub(super) fn resume_change(&mut self, asked: Option<AskedChange>) {
        self.change.waited = asked.as_ref().map(|a| a.waited.clone()).unwrap_or_default();
        self.change.waited_before.clone_from(&self.change.waited);
        self.change.asked = asked;
        self.change_after_list_change();
        self.ask_for_words();
    }

    /// Tells the app if the reset waits for the recovery words.
    fn ask_for_words(&mut self) {
        if self.is_words_needed() {
            self.queued.push(Action::IdentityNeeded {
                sync_id: self.sync_id,
            });
        }
    }

    /// The identity's keys again, for the reset that waits for them.
    pub(super) fn take_words(&mut self, identity: PrivateKeys) {
        self.change.identity = Some(identity);
        self.ask_for_heads();
    }

    /// The relay's heads, the first since the request or a restart: the target. Only what came of
    /// the first one after the request ends the waiting before it.
    pub(super) fn change_heads(&mut self, heads: &DatabaseHeads) {
        self.change.grants_due = true;
        for id in self.list.state().cutoffs().keys() {
            let there = heads.batch_heads.get(id).copied().unwrap_or(0);
            let seen = self.change.seen.entry(*id).or_default();
            *seen = (*seen).max(there);
        }
        if self.change.asked.is_some() && self.change.goal.is_none() {
            let ids = self.ids_that_go();
            let lacking = heads.batch_heads.iter();
            let lacking = lacking.filter(|(id, there)| self.taken_in(id, &ids) < **there);
            let target: BTreeMap<DeviceId, u64> = lacking.map(|(id, n)| (*id, *n)).collect();
            if let Some(asked) = &mut self.change.asked
                && asked.kind != ChangeKind::Leave
                && asked.target.is_empty()
                && !target.is_empty()
            {
                asked.target = target;
                asked.arrived = 0;
                let mut out = Vec::new();
                self.keep_change(&mut out);
                self.queued.extend(out);
            }
            self.change.goal = Some(Goal {
                batches: heads.batch_heads.clone(),
                held: self.processed.clone(),
                here: 0,
                measured: None,
            });
        }
    }

    /// Signs the change once it is time, or logs in as the identity to sign a reset.
    ///
    /// # Errors
    ///
    /// The random source's error; it is tried again at the next event.
    pub(super) fn make_change<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if self.session != Session::Open {
            return Ok(());
        }
        if now >= self.change.not_before {
            self.change.not_before = 0;
        }
        self.remove_given_up_keys(now, random, out)?;
        if self.change.asked.is_none() {
            return Ok(());
        }
        self.measure_wait(now, out);
        self.ask_again(now);
        if self.change.not_before > 0 || self.is_change_signed() {
            return Ok(());
        }
        // The identity's session of a recovery only adds this device: a reset waits until it has
        // loaded, or it would cut off all that the others wrote.
        if self.is_recovering() {
            return Ok(());
        }
        if self.lifecycle.is_identity_session() {
            return self.make_pending_reset(random, out);
        }
        self.take_keys_to_prove(random, out)?;
        if !self.is_time_to_sign() || !self.let_go_of_held_entries(now, out) {
            return Ok(());
        }
        let Some(kind) = self.change.asked.as_ref().map(|asked| asked.kind) else {
            return Ok(());
        };
        let made = match kind {
            ChangeKind::Remove => {
                let devices = self.devices_ready_to_go();
                self.sign_removals(&devices, random, out)
            }
            ChangeKind::Leave => self.sign_leave(random, out),
            ChangeKind::Reset => {
                if let Some(identity) = self.change.identity.take() {
                    self.start_identity_session(identity);
                }
                Ok(())
            }
        };
        self.unless_refused(made, now)
    }

    /// Only the random source's error of `made` ends the step; what the list refuses is tried
    /// again after a pause.
    fn unless_refused<E>(&mut self, made: Result<(), SendError<E>>, now: u64) -> Result<(), E> {
        match made {
            Ok(()) => Ok(()),
            Err(SendError::Random(error)) => Err(error),
            Err(SendError::Refused(error)) => {
                self.set_error(error.name(), None, None);
                self.change.not_before = now.saturating_add(LONG_PAUSE);
                Ok(())
            }
        }
    }

    /// The keys that this device replaced, are still current, and gave a batch number up under
    /// (7.5 step 1).
    pub(super) fn given_up_keys(&self) -> Vec<Fingerprint> {
        if self.relay_faults.is_empty() || !self.is_current_device() {
            return Vec::new();
        }
        let current = self.list.state().current_device_ids().iter();
        let given_up = current.filter(|(device, ids)| {
            **device != self.fingerprint && ids.iter().any(|id| self.given_up(id).is_some())
        });
        given_up.map(|(device, _)| *device).collect()
    }

    /// Earlier keys of this device under which it gave a batch number up are removed, with a
    /// cut-off below it, as soon as new keys took their place: the batch it sealed there then
    /// never counts, and nothing is sealed under the new id before the relay has the removal. A
    /// removal or a reset the app asked for goes first, so that a refusal of this one, which a
    /// thief's device can bring about for ten minutes (6.7), does not hold that up; a leave
    /// comes after.
    fn remove_given_up_keys<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        let devices = self.given_up_keys();
        let app_first = self.change.asked.is_some() && !self.is_leaving();
        let is_signed = self.outbox_entries.iter().any(|bytes| {
            Entry::decode(bytes).is_ok_and(|entry| {
                !self.passed_on.contains(&entry.hash()) && self.makes_change(&entry)
            })
        });
        if devices.is_empty()
            || app_first
            || is_signed
            || self.change.not_before > 0
            || !self.reports.core_known
            || !self.lifecycle.is_settled()
            || self.is_recovering()
            || !self.list_fetched
            || self.entries_due
            || self.heads_due
            || self.in_flight
            || self.list.state().heads().len() > MAX_PARENTS
            || !self.let_go_of_held_entries(now, out)
        {
            return Ok(());
        }
        let made = self.sign_removals(&devices, random, out);
        self.unless_refused(made, now)
    }

    /// What a reset has to prove can be sealed under a key that only devices gone since held. The
    /// identity's grants have it: they are looked at once after each of the relay's heads.
    fn take_keys_to_prove<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if !std::mem::take(&mut self.change.grants_due) || self.unproven().is_empty() {
            return Ok(());
        }
        let Some(identity) = self.change.identity.take() else {
            return Ok(());
        };
        let opened = self.open_identity_grants(&identity, random, out);
        self.change.identity = Some(identity);
        opened
    }

    /// Asks to remove `devices` and signs at once (a test's shortcut).
    #[cfg(test)]
    pub(super) fn remove_now<R: RandomSource + ?Sized>(
        &mut self,
        devices: &[Fingerprint],
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        self.remove_devices(devices, false, out)
            .map_err(SendError::Refused)?;
        self.sign_removals(devices, random, out)
    }

    /// Asks for a reset and logs in as the identity at once (a test's shortcut).
    #[cfg(test)]
    pub(super) fn log_in_to_reset(&mut self, identity: PrivateKeys, keep: &[Fingerprint]) {
        self.reset(identity, keep, false, &mut Vec::new()).unwrap();
        let identity = self.change.identity.take().unwrap();
        self.start_identity_session(identity);
        self.session = Session::Open;
        self.list_fetched = true;
    }

    /// Whether the change may be signed now, on what this device holds.
    fn is_time_to_sign(&self) -> bool {
        let Some(asked) = &self.change.asked else {
            return false;
        };
        self.change.goal.is_some()
            && self.list_fetched
            && !self.entries_due
            && !self.heads_due
            && !self.in_flight
            && self.lifecycle.is_settled()
            && self.is_current_device()
            && self.list.state().heads().len() <= MAX_PARENTS
            && match asked.kind {
                ChangeKind::Remove => !self.devices_ready_to_go().is_empty(),
                // The keys it gave up go first: no device would remove them later.
                ChangeKind::Leave if !self.given_up_keys().is_empty() => false,
                ChangeKind::Leave if self.own_ids.iter().any(|id| self.is_looked_for(id)) => false,
                ChangeKind::Leave if asked.anyway => self.is_goal_reached(),
                // Until new keys come, the writes that move under them are not counted as pending.
                ChangeKind::Leave => {
                    !self.lifecycle.is_new_keys_needed()
                        && self.pending_up() == 0
                        && !self.waits_for_lost()
                        && !self.change.uploads_wait
                        && self.is_held_elsewhere()
                }
                ChangeKind::Reset => {
                    let ids = self.ids_that_go();
                    ids.iter().all(|id| !self.waits_for_own_batches(id))
                        && !self.waits_to_lower()
                        && (asked.anyway || self.holds_enough() && self.unproven().is_empty())
                }
            }
    }

    /// Whether a removal of the device of `id`, one of this device's earlier ids, still waits for
    /// the relay to take the batches sealed there: the cut-off would else exclude them. Also with
    /// `anyway`, for [`STALLED`] at most since the last one the relay took, and while one that the
    /// relay shows is fetched.
    fn waits_for_own_batches(&self, id: &DeviceId) -> bool {
        self.has_batches_to_send(id) && !self.is_waited_for(id) || self.is_looked_for(id)
    }

    /// The devices whose removal may be signed now: those the person chose not to wait for, and
    /// the others once this device has loaded and holds their last batches.
    fn devices_ready_to_go(&self) -> Vec<Fingerprint> {
        let Some(asked) = &self.change.asked else {
            return Vec::new();
        };
        let enough = self.holds_enough();
        // Keys that this device gave up go last, alone: the relay can refuse the cut-off they
        // need for ten minutes (6.7), and would refuse what is built on that removal as well.
        let given_up = self.given_up_keys();
        let only_those = asked.removes.keys().all(|device| given_up.contains(device));
        let ready = asked
            .removes
            .iter()
            .filter(|(device, _)| only_those || !given_up.contains(device))
            .filter(|(_, anyway)| **anyway || enough)
            .filter(|(device, _)| {
                let ids = self.known_ids(device);
                ids.iter().all(|id| !self.waits_for_own_batches(id))
            });
        ready.map(|(device, _)| *device).collect()
    }

    /// Whether nothing is lost that this device can still get.
    fn holds_enough(&self) -> bool {
        self.is_loaded() && self.is_goal_reached()
    }

    /// Whether this device holds what the relay deleted. One that does not needs a snapshot of a
    /// device that does, which may be one that goes: with the last of them, the records are gone
    /// for good. What only the devices that go wrote holds nothing up, since a thief's device
    /// can write batches that nobody can read.
    pub(super) fn is_loaded(&self) -> bool {
        self.target.is_none() && !self.lacks_deleted_batches_but(&self.ids_that_go())
    }

    /// Whether the change waited for `id` as long as it does.
    pub(super) fn is_waited_for(&self, id: &DeviceId) -> bool {
        let waited = self.change.waited.get(id);
        waited.is_some_and(|waited| *waited >= STALLED)
    }

    /// Whether the relay answered after the request, and what the change waits for of each id is
    /// here, or did not come for [`STALLED`].
    fn is_goal_reached(&self) -> bool {
        self.change.goal.is_some() && self.waits_for_ids().iter().all(|id| self.is_waited_for(id))
    }

    /// The ids the change still waits for. For a leave, this device's
    /// own while its writes are not all sent, or the relay lost some. Else those of the devices that go whose last
    /// batches are not here, or which this device sealed and the relay has not taken, those whose
    /// cut-off a reset raises until all is proven, and the others whose batches were not asked
    /// for yet, which tells whether the relay deleted any.
    fn waits_for_ids(&self) -> Vec<DeviceId> {
        let Some(goal) = &self.change.goal else {
            return Vec::new();
        };
        if self.is_leaving() {
            let waits = self.pending_up() > 0 || self.waits_for_lost();
            let own = self.own_ids.first().filter(|_| waits);
            return own.copied().into_iter().collect();
        }
        let ids = self.ids_that_go();
        let cutoffs = self.list.state().cutoffs();
        let unproven = self.unproven();
        let waits = goal.batches.iter().filter(|&(id, &there)| {
            if unproven.contains_key(id) {
                return true;
            }
            let taken_in = self.taken_in(id, &ids);
            if ids.contains(id) {
                return taken_in < there;
            }
            let counts = cutoffs.get(id).map_or(there, |c| there.min(c.number));
            taken_in < counts && self.fetched.get(id).is_none_or(|&n| n < counts)
        });
        let mut waits: Vec<DeviceId> = waits.map(|(id, _)| *id).collect();
        for id in ids {
            if self.has_batches_to_send(&id) && !waits.contains(&id) {
                waits.push(id);
            }
        }
        waits
    }

    /// The last batch of `id` this device took in: for one of `going`, the devices that go, the
    /// one a removal would name; for one with a cut-off that a reset can raise, the last proven.
    fn taken_in(&self, id: &DeviceId, going: &[DeviceId]) -> u64 {
        if going.contains(id) {
            self.last_held(*id, u64::MAX).number
        } else if self.asks_reset() && self.list.state().cutoffs().contains_key(id) {
            self.last_proven(*id).number
        } else {
            self.processed.get(id).copied().unwrap_or(0)
        }
    }

    /// How much of the first target this device took in ([`AskedChange::arrived`]).
    fn arrived(&self, asked: &AskedChange) -> u64 {
        if asked.kind == ChangeKind::Leave {
            // The fewest that wait, not the most sent: an app that goes on writing would else
            // hold up its own leave for good.
            let waiting = u64::try_from(self.pending_up()).unwrap_or(u64::MAX);
            return u64::MAX - waiting.saturating_add(self.own_batches_lost());
        }
        let ids = self.ids_that_go();
        let arrived = asked.target.iter();
        let arrived = arrived.map(|(id, &there)| self.taken_in(id, &ids).min(there));
        arrived.fold(0, u64::saturating_add)
    }

    /// What the removal or the reset leaves out if it is signed now: how many of the batches the
    /// relay held when it was asked for, and still holds, this device does not hold or cannot
    /// prove, of each device that goes. What only another copy of this device's files can send
    /// ([`DatabaseSync::has_unsealed_of_a_copy`]) counts as one more for a reset; after a removal
    /// it is decided apart ([`DatabaseSync::left_to_decide`]). Nothing brings them back afterwards
    /// but a later reset, where the device that signed this one is not kept.
    fn left_out(&self) -> BTreeMap<Fingerprint, u64> {
        let mut left_out = BTreeMap::new();
        let Some((asked, goal)) = self.change.asked_and_goal() else {
            return left_out;
        };
        if asked.kind == ChangeKind::Leave {
            return left_out;
        }
        let going = self.ids_that_go();
        let unproven = self.not_proven_of_all_seen();
        for (device, ids) in self.list.state().known_device_ids() {
            let lacks = ids.iter().map(|id| {
                let there = if going.contains(id) {
                    let now = self.relay.as_ref().map(|relay| &relay.batch_heads);
                    let now = now.map_or(u64::MAX, |now| now.get(id).copied().unwrap_or(0));
                    goal.get(id).copied().unwrap_or(0).min(now)
                } else {
                    unproven.get(id).copied().unwrap_or(0)
                };
                // Of a number given up, and those after it, the app was told then.
                let there = self
                    .stopped_at(id)
                    .map_or(there, |from| there.min(from.saturating_sub(1)));
                let unsealed = asked.kind == ChangeKind::Reset
                    && going.contains(id)
                    && self.has_unsealed_of_a_copy(id);
                let taken_in = self.taken_in(id, &going);
                // This device's own that wait for the relay are decided about apart (7.5).
                let own = self.own_from(*id, taken_in.saturating_add(1));
                let own = own.iter().filter(|number| **number <= there).count();
                let batches = there.saturating_sub(taken_in);
                let batches = batches.saturating_sub(u64::try_from(own).unwrap_or(u64::MAX));
                batches.saturating_add(u64::from(unsealed))
            });
            let batches = lacks.fold(0, u64::saturating_add);
            if batches > 0 {
                left_out.insert(*device, batches);
            }
        }
        left_out
    }

    /// The ids of the devices the change takes out of the list, but for this one.
    pub(super) fn ids_that_go(&self) -> Vec<DeviceId> {
        let current = self.list.state().current_device_ids();
        let Some(asked) = &self.change.asked else {
            return Vec::new();
        };
        let goes = |device: &Fingerprint| match asked.kind {
            ChangeKind::Remove => asked.removes.contains_key(device),
            ChangeKind::Leave => false,
            ChangeKind::Reset => *device != self.fingerprint && !asked.keep.contains(device),
        };
        let gone = current.iter().filter(|(device, _)| goes(device));
        gone.flat_map(|(_, ids)| ids).copied().collect()
    }

    /// Counts the time in which nothing the change waits for came, for each id apart. A batch of
    /// the first target that is taken in starts every count again, across connections and
    /// restarts: that target is fixed, so it cannot go on for ever. Any other batch of this
    /// run's target ends only what was counted on this connection: a device that writes without
    /// pause has new ones for each run of the app.
    fn measure_wait(&mut self, now: u64, out: &mut Vec<Action>) {
        let waits = self.waits_for_ids();
        let here = self.goal_here();
        let arrived = self.change.asked.as_ref().map_or(0, |a| self.arrived(a));
        let (Some(goal), Some(asked)) = (&mut self.change.goal, &mut self.change.asked) else {
            return;
        };
        let before = goal.measured.replace(now).unwrap_or(now);
        // A longer time without a look is one the device slept.
        let mut idle = now.saturating_sub(before).min(WAIT_STEP);
        let comes = here > goal.here;
        goal.here = goal.here.max(here);
        let is_nearer = arrived > asked.arrived;
        if is_nearer {
            asked.arrived = arrived;
            self.change.waited_before.clear();
        }
        let mut waited = std::mem::take(&mut self.change.waited);
        if comes || is_nearer {
            idle = 0;
            waited.clone_from(&self.change.waited_before);
        }
        for id in waits {
            let time = waited.get(&id).copied().unwrap_or(0);
            self.change
                .waited
                .insert(id, time.saturating_add(idle).min(STALLED));
        }
        // Kept in steps, so that waiting costs few writes.
        let steps = self.change.waited.iter();
        let steps = steps.map(|(id, time)| (*id, time / WAIT_STEP * WAIT_STEP));
        let steps: BTreeMap<DeviceId, u64> = steps.filter(|(_, time)| *time > 0).collect();
        if asked.waited != steps {
            asked.waited = steps;
            self.keep_change(out);
        }
    }

    /// While a reset waits for what it cannot prove, the relay is asked again from time to time: it
    /// may have it after all, and tells nothing by itself.
    fn ask_again(&mut self, now: u64) {
        let anyway = self.change.asked.as_ref().is_none_or(|asked| asked.anyway);
        if anyway || !self.asks_reset() || !self.is_goal_reached() || self.unproven().is_empty() {
            self.change.ask_at = 0;
            self.change.ask_wait = 0;
            return;
        }
        if self.change.ask_at == 0 {
            self.change.ask_wait = FIRST_ASK;
        } else if now >= self.change.ask_at {
            self.change.ask_wait = self.change.ask_wait.saturating_mul(2).min(LONGEST_ASK);
            self.ask_for_heads();
        } else {
            return;
        }
        self.change.ask_at = now.saturating_add(self.change.ask_wait);
    }

    /// How much of the target is here.
    fn goal_here(&self) -> u64 {
        let Some(goal) = &self.change.goal else {
            return 0;
        };
        let ids = self.ids_that_go();
        let here = goal.batches.iter().map(|(id, &there)| {
            let fetched = self.fetched.get(id).copied().unwrap_or(0);
            let is_cut_off = || self.list.state().cutoffs().contains_key(id);
            let held = if ids.contains(id) || self.asks_reset() && is_cut_off() {
                self.taken_in(id, &ids).min(there)
            } else {
                0
            };
            held + fetched.min(there)
        });
        // Every batch of its own that the relay takes: there are only so many (7.7).
        let own = ids.iter().filter(|id| self.has_batches_to_send(id));
        let own = own.map(|id| {
            let there = goal.batches.get(id).copied().unwrap_or(0);
            self.taken_in(id, &ids).saturating_sub(there)
        });
        // Every one that it lost and takes again.
        let lost = self.own_ids.iter().filter(|id| self.is_lost_own_id(id));
        let lost = lost.filter(|_| self.is_leaving());
        let lost = lost.map(|id| self.relay_head(id).unwrap_or(0));
        here.chain(own).chain(lost).fold(0, u64::saturating_add)
    }

    /// Whether another current device reported that it holds all this one held when the relay
    /// answered, and all it wrote since. What that device wrote itself it has.
    fn is_held_elsewhere(&self) -> bool {
        let Some(goal) = &self.change.goal else {
            return false;
        };
        let state = self.list.state();
        let earlier = self.own_earlier_keys();
        let own = self
            .chains
            .values()
            .map(|chain| (chain.device_id, chain.number));
        let mut needed: BTreeMap<DeviceId, u64> = goal.held.clone();
        for (id, number) in own {
            let at = needed.entry(id).or_insert(0);
            *at = (*at).max(number);
        }
        for (id, cutoff) in state.cutoffs() {
            if let Some(at) = needed.get_mut(id) {
                *at = (*at).min(cutoff.number);
            }
        }
        let others = state
            .current_device_ids()
            .iter()
            .filter(|(device, _)| **device != self.fingerprint && !earlier.contains(device));
        others.into_iter().any(|(device, ids)| {
            self.reports.latest(device).is_some_and(|report| {
                needed.iter().all(|(id, &number)| {
                    number == 0
                        || ids.contains(id)
                        || report.held.get(id).is_some_and(|(held, _)| *held >= number)
                })
            })
        })
    }

    /// The change names the relay's heads as its parents, so entries of this device that the
    /// relay does not take for now must not be among them: they are given up. A rotation comes
    /// with the change, and a pairing says it failed. Whether nothing is in the way.
    fn let_go_of_held_entries(&mut self, now: u64, out: &mut Vec<Action>) -> bool {
        if self.outbox_entries.is_empty() {
            return true;
        }
        if self.append_after <= now.saturating_add(SHORT_WAIT) {
            // They go first.
            return false;
        }
        let made_here = |entry: &Entry| {
            entry.body().signer == self.fingerprint && !self.passed_on.contains(&entry.hash())
        };
        let entries = self.outbox_entries.iter();
        let held: Vec<Hash> = entries
            .filter_map(|bytes| Entry::decode(bytes).ok())
            .filter(made_here)
            .map(|entry| entry.hash())
            .collect();
        for hash in held {
            if let Some(add) = self.paired_adds.get_mut(&hash) {
                add.answer = Some(AddAnswer::Refused);
            }
            self.forget_own_entry(&hash, out);
        }
        self.drop_grants_without_entry();
        self.keep_outbox(out);
        self.outbox_entries.is_empty()
    }

    /// One `removeDevice` for each of `devices`, in one request, each naming as cut-offs the
    /// last batch this device holds of each of the device's ids, and starting a new epoch
    /// granted to the identity (inside the entry) and to every device current before it that is
    /// not to be removed, in this request or a later one. The last one's epoch is the one sealed under.
    /// The signer of the current snapshot goes first.
    pub(super) fn sign_removals<R: RandomSource + ?Sized>(
        &mut self,
        devices: &[Fingerprint],
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        // The relay takes no cut-off below the frontier of a snapshot whose signer stays (6.7).
        let signer = self.current_header().map(|header| header.body().signer);
        let mut devices = devices.to_vec();
        devices.sort_by_key(|device| Some(*device) != signer);
        let mut left_out = self.left_out();
        left_out.retain(|device, _| devices.contains(device));
        self.keep_what_it_does(left_out, Vec::new(), out);
        for device in &devices {
            let state = self.list.state();
            if !state.is_current(device) {
                continue;
            }
            let cutoffs = self.cutoffs_of(device);
            let recipients: Vec<Fingerprint> = state
                .current()
                .iter()
                .filter(|d| !devices.contains(d) && !self.is_going(d))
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

    /// A `removeDevice` naming this device, with no epoch, and as cut-offs the last batch the
    /// relay holds under each of its ids: the last it sealed, unless it gave up sending. The database stops once the relay stored it.
    fn sign_leave<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        let kind = Kind::RemoveDevice {
            device: self.fingerprint,
            cutoffs: self.cutoffs_of(&self.fingerprint),
            epoch: None,
        };
        let entry = self.sign_entry(kind, &self.device, random)?;
        self.lifecycle.leaves(true);
        self.append(vec![entry], Vec::new(), out).map_err(|error| {
            self.lifecycle.leaves(false);
            SendError::Refused(error)
        })
    }

    /// While logged in as the identity, once the relay served every entry it holds: makes the
    /// reset asked for from that list (7.8). A device removed since the app was shown the list
    /// is not kept, as the relay would refuse that. If a device the person was not shown was
    /// added by one that stays, the reset would cut it off unseen: nothing is signed, and
    /// [`Notice::ResetNotMade`] says why.
    fn make_pending_reset<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if self.entries_due || self.in_flight {
            return Ok(());
        }
        let reset = |asked: &&AskedChange| asked.kind == ChangeKind::Reset;
        let Some(asked) = self.change.asked.as_ref().filter(reset) else {
            return Ok(());
        };
        let AskedChange { keep, known, .. } = asked;
        if !asked.anyway && self.is_current_device() && !self.unproven().is_empty() {
            // A removal that came since cut more off. Only as itself can this device fetch it.
            self.change.identity = self.lifecycle.take_identity();
            self.relogin();
            return Ok(());
        }
        let state = self.list.state();
        if !self.is_current_device() {
            self.reset_not_made(ErrorCode::DeviceRemoved.name(), out);
            return Ok(());
        }
        let stays = |device: &Fingerprint| {
            state.is_current(device) && (*device == self.fingerprint || keep.contains(device))
        };
        let unseen = self.list.entries().any(|entry| match &entry.body().kind {
            Kind::AddDevice { device_keys } => {
                let device = device_keys.fingerprint();
                state.is_current(&device)
                    && known.binary_search(&device).is_err()
                    && stays(&entry.body().signer)
            }
            _ => false,
        });
        if unseen {
            self.reset_not_made(ErrorCode::ListChanged.name(), out);
            return Ok(());
        }
        let keep: Vec<Fingerprint> = keep.iter().copied().filter(|d| stays(d)).collect();
        let Some(identity) = self.lifecycle.take_identity() else {
            return Ok(());
        };
        let left_out = self.left_out();
        let mut kept = keep.clone();
        kept.push(self.fingerprint);
        let undoes = self.undone_by_reset(&kept);
        let made = self.make_reset(&identity, &keep, random, out);
        self.lifecycle.put_identity(identity);
        match made {
            Ok(()) => {
                self.keep_what_it_does(left_out, undoes, out);
                Ok(())
            }
            Err(SendError::Random(error)) => Err(error),
            Err(SendError::Refused(error)) => {
                // More than 256 heads.
                self.reset_not_made(error.name(), out);
                Ok(())
            }
        }
    }

    /// Keeps, with the entries signed in this step, what the app is told once the relay stored
    /// them.
    fn keep_what_it_does(
        &mut self,
        leaves_out: BTreeMap<Fingerprint, u64>,
        undoes: Vec<(Fingerprint, Fingerprint)>,
        out: &mut Vec<Action>,
    ) {
        if let Some(asked) = &mut self.change.asked
            && (asked.leaves_out != leaves_out || asked.undoes != undoes)
        {
            asked.leaves_out = leaves_out;
            asked.undoes = undoes;
            self.keep_change(out);
        }
    }

    /// The reset is not made: the identity's keys go, the database logs in as itself again, and
    /// the app learns why, with the list as it is now in the status. The removal it took the
    /// place of goes on.
    fn reset_not_made(&mut self, reason: &'static str, out: &mut Vec<Action>) {
        self.lifecycle.end_identity_session();
        self.notice(Notice::ResetNotMade { reason });
        self.end_reset(out);
        self.stop_or_relogin();
    }

    /// The relay stored `entry` of this device: what it carries out is done.
    pub(super) fn change_stored(&mut self, entry: &Entry, out: &mut Vec<Action>) {
        if self.makes_change(entry) {
            self.own_removal_stored(entry, out);
        }
        if !self.carries_out(entry) {
            return;
        }
        let Some(asked) = &mut self.change.asked else {
            return;
        };
        let mut left_out = std::mem::take(&mut asked.leaves_out);
        let undoes = std::mem::take(&mut asked.undoes);
        if let Kind::RemoveDevice { device, .. } = &entry.body().kind {
            asked.removes.remove(device);
            let of_this = left_out.remove_entry(device);
            asked.leaves_out = std::mem::replace(&mut left_out, of_this.into_iter().collect());
        }
        if asked.kind == ChangeKind::Remove && !asked.removes.is_empty() {
            self.keep_change(out);
        } else {
            self.end_change(out);
        }
        let tells = !undoes.is_empty() || !left_out.is_empty();
        for (device, by) in undoes {
            self.notice(Notice::RemovalUndone { device, by });
        }
        for (device, batches) in left_out {
            self.notice(Notice::BatchesLeftOut { device, batches });
        }
        if tells {
            self.keep_notices(out);
        }
    }

    /// The relay refused `entry`, which carries out the change, with `code`: it is forgotten,
    /// with those built on it, and made again from what the relay holds next. Soon if the list
    /// moved on, later each time; after a longer wait for any other error.
    pub(super) fn change_refused(
        &mut self,
        entry: &Entry,
        code: ErrorCode,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let is_asked = self.carries_out(entry);
        self.lifecycle.leaves(false);
        self.forget_own_entry(&entry.hash(), out);
        self.check_new_keys_left_out(code);
        if !is_asked && self.change.asked.is_some() && !self.is_leaving() {
            // Of keys given up: what the app asked for goes first now, and does not wait.
            self.heads_due = true;
            self.entries_due = true;
            return;
        }
        let refusals = self.change.refusals;
        self.change.refusals = refusals.saturating_add(1);
        self.change.too_low = code == ErrorCode::CutoffTooLow;
        if let Some(asked) = &mut self.change.asked {
            // Counted again when it is signed again.
            asked.leaves_out.clear();
            asked.undoes.clear();
        }
        let list_moved = matches!(code, ErrorCode::ListChanged | ErrorCode::UnknownParent);
        if !list_moved {
            self.change.goal = None;
            self.change.waited.clear();
            self.change.waited_before.clear();
            if let Some(asked) = &mut self.change.asked {
                asked.target.clear();
                asked.arrived = 0;
                asked.waited.clear();
            }
        }
        self.keep_change(out);
        self.heads_due = true;
        self.entries_due = true;
        let pause = if list_moved {
            let doubled = FIRST_PAUSE.saturating_mul(1 << refusals.saturating_sub(1).min(16));
            if refusals == 0 {
                0
            } else {
                doubled.min(LONGEST_PAUSE)
            }
        } else {
            self.set_error(
                code.name(),
                Some(code),
                Some(now.saturating_add(LONG_PAUSE)),
            );
            LONG_PAUSE
        };
        self.change.not_before = now.saturating_add(pause);
        if code == ErrorCode::CutoffTooLow
            && let Some(identity) = self.lifecycle.take_identity()
        {
            // Only as itself can it fetch the batches it lacks.
            self.change.identity = Some(identity);
            self.relogin();
        }
        // Signed before a restart and sent as this device: another needs the identity's keys.
        self.ask_for_words();
    }

    /// The list changed: devices that another device removed need no removal, and a device that
    /// was itself removed changes nothing any more. Also during a recovery, which is a session of
    /// the identity too: the app may ask for a removal before it is done.
    pub(super) fn change_after_list_change(&mut self) {
        if self.change.asked.is_none()
            || self.is_change_signed()
            || self.lifecycle.is_identity_session() && self.asks_reset()
        {
            return;
        }
        let mut out = Vec::new();
        let state = self.list.state();
        if state.removed().contains(&self.fingerprint) {
            self.change_over_as_removed();
        } else if let Some(asked) = &mut self.change.asked
            && asked.kind == ChangeKind::Remove
        {
            let before = asked.removes.len();
            asked.removes.retain(|device, _| state.is_current(device));
            let left = asked.removes.len();
            if left == 0 {
                self.end_change(&mut out);
            } else if left < before {
                self.keep_change(&mut out);
            }
        }
        self.queued.extend(out);
    }

    /// This device is removed, in its list or on the relay's word: it changes nothing any more.
    /// If it asked to leave, that is done.
    pub(super) fn change_over_as_removed(&mut self) {
        if self.change.asked.is_none() {
            return;
        }
        if self.asks_reset() {
            let reason = ErrorCode::DeviceRemoved.name();
            self.notice(Notice::ResetNotMade { reason });
        }
        let mut out = Vec::new();
        self.end_change(&mut out);
        self.queued.extend(out);
    }

    /// When the change is tried again after a refusal, or signed without the batches that do
    /// not come.
    pub(super) fn change_wakes_at(&self) -> Option<u64> {
        let again = (self.change.not_before > 0).then_some(self.change.not_before);
        if self.change.asked.is_none() {
            return again.filter(|_| !self.given_up_keys().is_empty());
        }
        let measured = self.change.goal.as_ref().and_then(|goal| goal.measured);
        let left = self.change.waited.values().map(|waited| STALLED - waited);
        let step = left.filter(|left| *left > 0).min();
        let stalls = measured
            .zip(step)
            .map(|(at, left)| at.saturating_add(left.min(WAIT_STEP)));
        let asks = (self.change.ask_at > 0).then_some(self.change.ask_at);
        again.into_iter().chain(stalls).chain(asks).min()
    }

    /// The change for the status.
    pub(super) fn pending_change(&self) -> Option<PendingChange> {
        let asked = self.change.asked.as_ref()?;
        let waits_for = if self.is_words_needed() {
            ChangeWait::Words
        } else if self.session != Session::Open && !self.lifecycle.is_identity_session() {
            ChangeWait::Connection
        } else if self.is_change_signed() || self.change.goal.is_none() && !self.change.too_low {
            ChangeWait::Relay
        } else if self
            .ids_that_go()
            .iter()
            .any(|id| self.waits_for_own_batches(id))
        {
            ChangeWait::OwnWrites
        } else if asked.kind != ChangeKind::Leave {
            let anyway = asked.anyway
                || asked.kind == ChangeKind::Remove && asked.removes.values().all(|anyway| *anyway);
            if !anyway && !self.is_loaded() {
                ChangeWait::Loading
            } else if self.change.too_low || !anyway && !self.is_goal_reached() {
                ChangeWait::Batches
            } else if !anyway && !self.unproven().is_empty() {
                ChangeWait::Unproven
            } else {
                ChangeWait::Relay
            }
        } else if (self.pending_up() > 0 || self.waits_for_lost())
            && !(asked.anyway && self.is_goal_reached())
        {
            ChangeWait::OwnWrites
        } else if !asked.anyway && self.change.uploads_wait {
            ChangeWait::Attachments
        } else if asked.anyway || self.is_held_elsewhere() {
            ChangeWait::Relay
        } else {
            ChangeWait::OtherDevice
        };
        let removes = asked.kind == ChangeKind::Remove;
        let devices = asked.removes.keys().filter(|_| removes);
        Some(PendingChange {
            kind: asked.kind,
            devices: devices.copied().collect(),
            keep: asked.keep.clone(),
            waits_for,
            missing: self.left_out().into_iter().collect(),
            not_uploaded: Vec::new(),
        })
    }

    /// Whether `device` goes by a change the relay has not stored: it is shown as current until
    /// then.
    pub(super) fn is_going(&self, device: &Fingerprint) -> bool {
        let asked = self.change.asked.as_ref();
        asked.is_some_and(|asked| match asked.kind {
            ChangeKind::Remove => asked.removes.contains_key(device),
            ChangeKind::Leave => *device == self.fingerprint,
            ChangeKind::Reset => false,
        })
    }
}

#[cfg(test)]
mod tests;
