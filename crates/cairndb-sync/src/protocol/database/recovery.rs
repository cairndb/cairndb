//! A device that recovers the database with the recovery words, once the relay said which it is
//! (`spec/sync.md` section 7.3, "Recovery"): logged in as the identity, it fetches the device
//! list, takes every epoch's key from the identity's grants, and signs the entry that adds
//! itself. Then it logs in as itself and joins as a paired device does, up to what the relay
//! holds.
//!
//! The identity's keys are in memory only. A restart before the relay has the entry asks for the
//! recovery words again ([`Action::IdentityNeeded`]).

use std::collections::BTreeMap;

use cairndb_crypto::{PrivateKeys, RandomSource};

use super::{DatabaseSync, Session};
use crate::SendError;
use crate::device_list::{DeviceId, Entry, Fingerprint, KeyBytes, Kind, SyncId};
use crate::error::Error;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::Action;
use crate::protocol::message::DatabaseHeads;
use crate::protocol::status::Notice;

/// The first wait after the relay refused the entry twice in a row, doubled each time.
const FIRST_PAUSE: u64 = 250;
/// The longest such wait, and the one after a refusal that only time can cure.
const LONG_PAUSE: u64 = 30_000;

/// How far a recovery is.
#[derive(Debug, Default)]
pub(super) struct Recovery {
    /// From the start until the relay's heads, given to this device as itself, set what it
    /// loads ([`Action::JoinTarget`]).
    active: bool,
    /// The recovery words are needed again, after a restart.
    words_needed: bool,
    /// Not before this time is the entry signed again, after a refusal; 0 when free.
    not_before: u64,
    /// The refusals in a row.
    refusals: u32,
    /// The highest batch of each id that a report says its device holds, above what the relay
    /// named: compared with the relay's next heads.
    held: BTreeMap<DeviceId, (u64, Fingerprint)>,
}

impl DatabaseSync {
    /// A database that this device, with an empty database, recovers with the identity's keys.
    pub(crate) fn recover(sync_id: SyncId, identity: PrivateKeys, device: PrivateKeys) -> Self {
        let mut sync = Self::join(super::Joining {
            sync_id,
            identity: identity.public_keys().fingerprint(),
            device,
            target: BTreeMap::new(),
            added_by: None,
            added_before: None,
        });
        sync.recovery.active = true;
        sync.start_identity_session(identity);
        sync
    }

    /// Whether this device recovers the database and does not know yet what it is to load.
    pub(super) fn is_recovering(&self) -> bool {
        self.recovery.active
    }

    /// Whether the recovery waits for the recovery words.
    pub(crate) fn is_recovery_without_words(&self) -> bool {
        self.recovery.words_needed
    }

    /// Whether the entry that adds this device is still to be signed.
    pub(super) fn is_own_add_due(&self) -> bool {
        self.recovery.active && !self.holds_own_add()
    }

    /// Whether the identity's session has its entry still to sign: the one that adds this device in
    /// a recovery, else the reset. A reset asked for during a recovery has a session of its own,
    /// once this device has loaded.
    pub(super) fn is_identity_entry_due(&self) -> bool {
        if self.recovery.active {
            !self.holds_own_add()
        } else {
            self.is_reset_pending()
        }
    }

    /// Goes on after a restart. With the entry signed, the relay may have it: this device logs
    /// in as itself to learn that.
    pub(super) fn resume_recovery(&mut self, recovering: bool) {
        self.recovery.active = recovering;
        if self.is_own_add_due() {
            self.need_words();
        }
    }

    fn need_words(&mut self) {
        self.recovery.words_needed = true;
        self.queued.push(Action::IdentityNeeded {
            sync_id: self.sync_id,
        });
    }

    /// The relay does not know this device, and the entry that adds it is still in the outbox:
    /// only the identity can send it. Whether that is so.
    pub(crate) fn needs_words_to_go_on(&mut self) -> bool {
        let needs = self.recovery.active
            && !self.lifecycle.is_identity_session()
            && !self.outbox_entries.is_empty();
        if needs {
            self.need_words();
        }
        needs
    }

    /// The identity's keys again, for a recovery that waits for them.
    pub(super) fn go_on_recovering(&mut self, identity: PrivateKeys) {
        self.recovery.words_needed = false;
        self.start_identity_session(identity);
    }

    /// Logged in as the identity, once the relay served every entry it holds: takes the keys of
    /// every epoch from the identity's grants and signs the `addDevice` of this device.
    ///
    /// # Errors
    ///
    /// The random source's error; it is tried again at the next event.
    pub(super) fn add_itself<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if now >= self.recovery.not_before {
            self.recovery.not_before = 0;
        }
        if !self.is_own_add_due()
            || self.session != Session::Open
            || self.entries_due
            || self.in_flight
            || self.recovery.not_before > 0
        {
            return Ok(());
        }
        let Some(identity) = self.lifecycle.take_identity() else {
            return Ok(());
        };
        let made = self.sign_own_add(&identity, random, out);
        self.lifecycle.put_identity(identity);
        match made {
            Ok(()) => Ok(()),
            Err(SendError::Random(error)) => Err(error),
            Err(SendError::Refused(error)) => {
                self.set_error(error.name(), None, Some(now.saturating_add(LONG_PAUSE)));
                self.recovery.not_before = now.saturating_add(LONG_PAUSE);
                self.entries_due = true;
                Ok(())
            }
        }
    }

    fn sign_own_add<R: RandomSource + ?Sized>(
        &mut self,
        identity: &PrivateKeys,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), SendError<R::Error>> {
        // The keys first: once the entry is in the list, nothing would open them again.
        self.open_identity_grants(identity, random, out)
            .map_err(SendError::Random)?;
        let kind = Kind::AddDevice {
            device_keys: KeyBytes::of(self.device.public_keys()),
        };
        let entry = self.sign_entry(kind, identity, random)?;
        self.append(vec![entry], Vec::new(), out)
            .map_err(SendError::Refused)
    }

    /// Whether `entry` is one with which the identity adds this device.
    pub(super) fn recovers_this_device(&self, entry: &Entry) -> bool {
        entry.body().signer == self.list.identity()
            && matches!(&entry.body().kind, Kind::AddDevice { device_keys }
                if device_keys.fingerprint() == self.fingerprint)
    }

    /// The relay refused `entry`, which adds this device, with `code`: it is forgotten, and signed
    /// again on the list the relay holds then, soon if only the list moved on.
    pub(super) fn own_add_refused(
        &mut self,
        entry: &Entry,
        code: ErrorCode,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        self.forget_own_entry(&entry.hash(), out);
        let refusals = self.recovery.refusals;
        self.recovery.refusals = refusals.saturating_add(1);
        self.entries_due = true;
        let list_moved = matches!(code, ErrorCode::ListChanged | ErrorCode::UnknownParent);
        let pause = match refusals {
            0 if list_moved => 0,
            _ if list_moved => FIRST_PAUSE
                .saturating_mul(1 << (refusals - 1).min(16))
                .min(LONG_PAUSE),
            _ => LONG_PAUSE,
        };
        if pause > 0 {
            self.recovery.not_before = now.saturating_add(pause);
            self.set_error(code.name(), Some(code), Some(self.recovery.not_before));
        }
    }

    /// When the entry is signed again.
    pub(super) fn recovery_wakes_at(&self) -> Option<u64> {
        (self.recovery.not_before > 0).then_some(self.recovery.not_before)
    }

    /// The relay's first heads for this device as itself: it loads every batch they name.
    pub(super) fn recovery_heads(&mut self, heads: &DatabaseHeads) {
        if self.recovery.active && !self.lifecycle.is_identity_session() {
            self.recovery.active = false;
            self.target = Some(heads.batch_heads.clone());
            self.queued.push(Action::JoinTarget {
                sync_id: self.sync_id,
                target: heads.batch_heads.clone(),
            });
        }
        let cutoffs = self.list.state().cutoffs();
        let held = std::mem::take(&mut self.recovery.held);
        let missing: Vec<Fingerprint> = held
            .into_iter()
            .filter(|(id, (number, _))| {
                let counts = cutoffs.get(id).map_or(*number, |c| c.number.min(*number));
                heads.batch_heads.get(id).copied().unwrap_or(0) < counts
            })
            .map(|(_, (_, device))| device)
            .collect();
        for device in missing {
            self.notice(Notice::ForkSuspected { device });
        }
    }

    /// On a recovered device, which knows of the past only what the relay tells: a report says its
    /// device holds `held`. If the relay named less, it is asked again, since the device may have
    /// sent it meanwhile. A relay that still names less serves an old state, or lost batches (8.1).
    pub(super) fn compare_with_relay(
        &mut self,
        device: Fingerprint,
        held: impl Iterator<Item = (DeviceId, u64)>,
    ) {
        if !self.is_recovered() {
            return;
        }
        let named = self.relay.as_ref().map(|relay| &relay.batch_heads);
        for (id, number) in held {
            let there = named.and_then(|named| named.get(&id)).copied().unwrap_or(0);
            if number > there {
                let highest = self.recovery.held.entry(id).or_insert((number, device));
                if number > highest.0 {
                    *highest = (number, device);
                }
                self.heads_due = true;
            }
        }
    }

    /// Whether the identity added this device: no other device granted it the epochs' keys, and
    /// none may be left that could.
    pub(super) fn is_recovered(&self) -> bool {
        self.list
            .entries()
            .any(|entry| self.recovers_this_device(entry))
    }

    /// At the end of an exchange: a recovered device that holds all it was to load but for what
    /// waits for a key the identity's grants did not hold goes on without it, and says so
    /// ([`Notice::KeyNotRecovered`]). Joining, it could not remove the device that made the
    /// wrong grant, whose cut-off then settles what waits.
    pub(super) fn end_recovery_without_keys(&mut self) {
        let waits = self.epochs_not_opened();
        if waits.is_empty() || self.recovery.active || self.applying || !self.is_recovered() {
            return;
        }
        let cutoffs = self.list.state().cutoffs();
        let is_here = |(id, &n): (&DeviceId, &u64)| {
            let counts = cutoffs.get(id).map_or(n, |c| n.min(c.number));
            // Nothing after a batch that waits can be taken in before it.
            self.fetched.get(id).copied().unwrap_or(0) >= counts
                || waits.iter().any(|(waiting, _)| waiting == id)
                || self.no_room.contains_key(id)
        };
        if !self
            .target
            .as_ref()
            .is_some_and(|target| target.iter().all(is_here))
        {
            return;
        }
        self.go_on_without_what_waits();
    }

    /// The device ids with a batch that waits for a key, with its epoch.
    fn epochs_not_opened(&self) -> Vec<(DeviceId, u32)> {
        let waits = self.waiting.iter();
        let waits = waits.filter_map(|batch| Some((batch.device_id, batch.key_of?)));
        waits.collect()
    }

    /// Ends the join though batches are missing, and tells the app of the keys that a recovery
    /// did not find.
    pub(super) fn go_on_without_what_waits(&mut self) {
        self.end_joining();
        if self.is_recovered() {
            for (_, epoch) in self.epochs_not_opened() {
                self.notice(Notice::KeyNotRecovered { epoch });
            }
        }
    }

    /// The identity's keys are the list's.
    pub(super) fn check_identity(&self, identity: &PrivateKeys) -> Result<(), Error> {
        if identity.public_keys().fingerprint() == self.list.identity() {
            Ok(())
        } else {
            Err(Error::InvalidValue)
        }
    }
}
