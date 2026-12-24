//! Starting over (`spec/sync.md` section 7.11): the database on this device becomes the first of
//! a new one that syncs, with a new identity, when the recovery words are lost or stolen, or the
//! relay is gone or cannot be trusted.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_core::{Database, Result, StartOverWork, SyncChange, SyncMeta};
use cairndb_crypto::{OsRandom, PrivateKeys};
use cairndb_sync::device_list::{DeviceId, Entry, Fingerprint, Kind, LastBatch, SyncId};
use cairndb_sync::protocol::{AttachmentStore, Connection, Event, State, SyncState};
use sha2::{Digest, Sha256};

use super::actions::Kept;
use super::host::{SyncHost, check_first_ids, first_steps, invalid};
use super::{keys, record};

/// How the person starts over.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StartOverOptions {
    /// The devices whose set-aside work stays out for good: what they wrote after they were
    /// removed, and what builds on it. `None`: those this device removed itself, its own earlier
    /// keys among them. An empty list: none, everything comes back.
    ///
    /// What these devices wrote before their removal is in the records already and stays. For
    /// one that this device removed itself, that removal says what came before it, whatever
    /// others say. A device that was not removed has nothing set aside for this to leave out, so
    /// naming one is an error.
    ///
    /// Naming this device's earlier keys leaves out what was written with them after the last batch
    /// this device knows it made: see [`SetAsideDevice::maybe_own`]. While there is such work,
    /// `None` does not do for [`SyncHost::start_over`]: the person must choose. Work that builds on
    /// something left out stays out too, this device's own as well.
    pub leave_out: Option<Vec<Fingerprint>>,
    /// Start over although this device still loads the database from another, or a recovery
    /// waits for the recovery words: it keeps only what it has loaded.
    pub anyway: bool,
}

impl StartOverOptions {
    /// Leaves out the set-aside work of `devices`.
    #[must_use]
    pub fn with_leave_out(mut self, devices: Vec<Fingerprint>) -> Self {
        self.leave_out = Some(devices);
        self
    }

    /// Starts over even while the database still loads.
    #[must_use]
    pub fn with_anyway(mut self, anyway: bool) -> Self {
        self.anyway = anyway;
        self
    }
}

/// The new database, for [`SyncHost::start_over`].
pub struct StartOver<'a> {
    /// The [`StartOverReport::token`] of the preview the person agreed to.
    pub token: [u8; 32],
    /// The options that preview had.
    pub options: &'a StartOverOptions,
    /// The relay's origin: the same relay or another one. The host's transport reaches this one
    /// from its next [`Transport::connect`](super::Transport::connect) on.
    pub origin: &'a str,
    /// The keys derived from the new recovery words.
    pub identity: &'a PrivateKeys,
    /// The app's admission value for the relay's policy.
    pub admission: Option<Vec<u8>>,
}

/// What starting over does with what this device holds.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StartOverReport {
    /// The devices with work that is set aside, and what happens to it.
    pub set_aside: Vec<SetAsideDevice>,
    /// How many files the records show whose content this device does not hold: no device of the
    /// new database can read them.
    pub missing_attachments: u64,
    /// How many batches the old relay has that this device has not taken in: their work is not in
    /// the new database. `None`: not known, as there is no connection to the old relay.
    pub unread_batches: Option<u64>,
    /// Names what the person was shown: [`SyncHost::start_over`] does nothing else.
    pub token: [u8; 32],
}

/// A device of the old database with work that is set aside.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SetAsideDevice {
    /// Its fingerprint, as [`StartOverOptions::leave_out`] takes it. `None`: the device list this
    /// device holds does not name the device.
    pub fingerprint: Option<Fingerprint>,
    /// Whether it is this device, with the keys it has now.
    pub this_device: bool,
    /// Whether it is this device's earlier keys. A copy of its files, which a thief may have,
    /// can write with them too.
    pub earlier_keys_of_this_device: bool,
    /// Who removed it: none when its work is set aside only because it builds on others'.
    pub removed_by: BTreeSet<RemovedBy>,
    /// Whether its work above the removal's cut-off is left out by choice.
    pub left_out: bool,
    /// How many of its transactions are set aside.
    pub transactions: u64,
    /// How many records they insert, change or delete.
    pub records: u64,
    /// How many of those they delete.
    pub deleted: u64,
    /// The time of the first and the last of its writes, in milliseconds since the Unix epoch,
    /// by the clock of the device that made them, which may be wrong or lie.
    pub first_write: i64,
    /// See `first_write`.
    pub last_write: i64,
    /// How many of the transactions stay out.
    pub stays_out: u64,
    /// How many of those stay out only because they build on others that stay out.
    pub dependent: u64,
    /// How many of those that stay out this device may have written itself, with its earlier keys.
    /// A copy of its files wrote them, or this device did before its file was put back from a
    /// backup: it cannot tell which.
    pub maybe_own: u64,
}

/// Who removed a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum RemovedBy {
    /// This device itself, with the keys it has now or earlier ones.
    ThisDevice,
    /// Someone with this device's keys, now or earlier ones, but not this device as far as it
    /// knows: a copy of its files did it, or it did so itself before its file was put back from a
    /// backup.
    KeysOfThisDevice,
    /// The device with this fingerprint; the removed device itself, when it left.
    Device(Fingerprint),
    /// Someone with the recovery words: a reset, or a removal signed with them.
    RecoveryWords,
}

const NOT_SYNCING: &str = "the database does not sync: there is nothing to replace";

/// How many bytes of a token name the old database, the choice and the outcome.
const NAMED: usize = 28;

/// What the old device list says of the devices.
struct OldDevices {
    sync_id: SyncId,
    /// This device's keys now.
    this: Fingerprint,
    /// Its earlier keys.
    earlier: BTreeSet<Fingerprint>,
    /// The ids it wrote under.
    own: BTreeSet<DeviceId>,
    /// The devices that are not removed.
    current: BTreeSet<Fingerprint>,
    /// The device of each device id.
    of_id: BTreeMap<DeviceId, Fingerprint>,
    ids: BTreeMap<Fingerprint, BTreeSet<DeviceId>>,
    removed_by: BTreeMap<Fingerprint, BTreeSet<RemovedBy>>,
    /// The lowest batch that this device's own removals name of each device id.
    own_cutoffs: BTreeMap<DeviceId, LastBatch>,
}

impl OldDevices {
    fn read(db: &Database) -> Result<Self> {
        let record = db.read_sync()?;
        let Some((sync_id, list)) = record::device_list(&record)? else {
            return Err(invalid(NOT_SYNCING));
        };
        let this = record::own_keys(&record)?;
        let identity = record.meta(SyncMeta::Identity);
        let own: BTreeSet<DeviceId> = db.own_device_ids()?.into_iter().collect();
        let ids = list.state().known_device_ids().clone();
        let mut earlier: BTreeSet<Fingerprint> = keys::replaced(&record)?.into_iter().collect();
        // A file put back from a backup does not name the keys it had since.
        earlier.extend(
            ids.iter()
                .filter(|(_, ids)| !ids.is_disjoint(&own))
                .map(|(device, _)| *device),
        );
        earlier.remove(&this);
        let own_removals = record::state(&record)?.own_removals;
        let by = |entry: &Entry| {
            let signer = entry.body().signer;
            if Some(signer.as_slice()) == identity {
                RemovedBy::RecoveryWords
            } else if own_removals.contains(&entry.hash()) {
                RemovedBy::ThisDevice
            } else if signer == this || earlier.contains(&signer) {
                RemovedBy::KeysOfThisDevice
            } else {
                RemovedBy::Device(signer)
            }
        };
        let mut removed_by: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        let mut own_cutoffs: BTreeMap<DeviceId, LastBatch> = BTreeMap::new();
        for entry in list.entries() {
            let by = by(entry);
            let mut removed = |device| {
                removed_by.entry(device).or_default().insert(by);
            };
            match &entry.body().kind {
                Kind::RemoveDevice {
                    device, cutoffs, ..
                } => {
                    removed(*device);
                    if by == RemovedBy::ThisDevice {
                        for (id, last) in cutoffs {
                            let lowest = own_cutoffs.entry(*id).or_insert(*last);
                            if last.number < lowest.number {
                                *lowest = *last;
                            }
                        }
                    }
                }
                Kind::Reset { cutoffs, .. } => ids
                    .iter()
                    .filter(|(_, ids)| ids.iter().any(|id| cutoffs.contains_key(id)))
                    .for_each(|(device, _)| removed(*device)),
                _ => {}
            }
        }
        let of_id = ids
            .iter()
            .flat_map(|(device, ids)| ids.iter().map(|id| (*id, *device)))
            .collect();
        Ok(Self {
            sync_id,
            this,
            earlier,
            own,
            current: list.state().current().clone(),
            of_id,
            ids,
            removed_by,
            own_cutoffs,
        })
    }

    /// The device ids whose set-aside work stays out by choice. For each, the last write that is
    /// not left out: `last_write` gives that of the batch that this device's own removal names. So
    /// a thief who then signs a lower one leaves nothing more out. 0 where it removed none: the
    /// cut-off the core has counts then, as it does wherever it is higher.
    fn leave_out(
        &self,
        chosen: Option<&[Fingerprint]>,
        last_write: impl Fn(DeviceId, &LastBatch) -> u64,
    ) -> Result<Vec<(DeviceId, u64)>> {
        let devices: BTreeSet<Fingerprint> = match chosen {
            Some(devices) => devices.iter().copied().collect(),
            None => self
                .removed_by
                .iter()
                .filter(|(_, by)| by.contains(&RemovedBy::ThisDevice))
                .map(|(device, _)| *device)
                .filter(|device| *device != self.this && !self.current.contains(device))
                .collect(),
        };
        let mut left_out = Vec::new();
        for device in &devices {
            if *device == self.this {
                return Err(invalid(
                    "what this device writes with its keys now is never left out",
                ));
            }
            let Some(ids) = self.ids.get(device) else {
                return Err(invalid(
                    "no device of the database has a fingerprint to leave out",
                ));
            };
            if self.current.contains(device) {
                return Err(invalid(
                    "a device to leave out is not a removed one: what it wrote is in the records \
                     and stays there, so nothing would be left out",
                ));
            }
            left_out.extend(ids.iter().map(|id| {
                let own = self.own_cutoffs.get(id);
                (*id, own.map_or(0, |named| last_write(*id, named)))
            }));
        }
        left_out.sort_unstable();
        Ok(left_out)
    }

    /// The report of `work`, with `leave_out` left out.
    fn report(
        &self,
        work: &StartOverWork,
        leave_out: &[(DeviceId, u64)],
        unread_batches: Option<u64>,
    ) -> StartOverReport {
        let mut devices: BTreeMap<(bool, Option<Fingerprint>), SetAsideDevice> = BTreeMap::new();
        for (id, of_id) in &work.set_aside {
            let fingerprint = self.of_id.get(id).copied();
            let earlier = fingerprint.is_some_and(|device| self.earlier.contains(&device));
            // An id of its own that no keys own holds what it has not sent.
            let this_device =
                fingerprint == Some(self.this) || fingerprint.is_none() && self.own.contains(id);
            let removed_by = fingerprint.and_then(|device| self.removed_by.get(&device));
            let device = devices
                .entry((this_device, fingerprint))
                .or_insert_with(|| SetAsideDevice {
                    fingerprint,
                    this_device,
                    earlier_keys_of_this_device: earlier,
                    removed_by: removed_by.cloned().unwrap_or_default(),
                    left_out: false,
                    transactions: 0,
                    records: 0,
                    deleted: 0,
                    first_write: i64::MAX,
                    last_write: i64::MIN,
                    stays_out: 0,
                    dependent: 0,
                    maybe_own: 0,
                });
            device.left_out |= leave_out.iter().any(|(left, _)| left == id);
            device.transactions += of_id.transactions;
            device.records += of_id.records;
            device.deleted += of_id.deleted;
            device.first_write = device.first_write.min(of_id.first);
            device.last_write = device.last_write.max(of_id.last);
            device.stays_out += of_id.stays_out;
            device.dependent += of_id.dependent;
            device.maybe_own += of_id.maybe_own;
        }
        StartOverReport {
            set_aside: devices.into_values().collect(),
            missing_attachments: work.missing_contents,
            unread_batches,
            token: self.token(work, leave_out),
        }
    }

    /// Names the old database, the choice, and which transactions come back and stay out: the
    /// token of another database, choice or outcome differs in its first 28 bytes. The last 4 are
    /// the number of missing files (big-endian). What this device writes meanwhile, and what the
    /// relay still has, do not change the first part.
    fn token(&self, work: &StartOverWork, leave_out: &[(DeviceId, u64)]) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"cairndb/start-over");
        hash.update(self.sync_id);
        hash.update((leave_out.len() as u64).to_be_bytes());
        for (id, _) in leave_out {
            hash.update(id);
        }
        for (id, work) in &work.set_aside {
            hash.update(id);
            hash.update(work.digest);
        }
        let mut token: [u8; 32] = hash.finalize().into();
        let missing = u32::try_from(work.missing_contents).unwrap_or(u32::MAX);
        token[NAMED..].copy_from_slice(&missing.to_be_bytes());
        token
    }

    /// Fails unless `token` is of a preview of just this, or of one that lacked more files: some
    /// may have been downloaded since.
    fn check_token(
        &self,
        token: &[u8; 32],
        work: &StartOverWork,
        leave_out: &[(DeviceId, u64)],
    ) -> Result<()> {
        let now = self.token(work, leave_out);
        if now[..NAMED] == token[..NAMED] && now[NAMED..] <= token[NAMED..] {
            return Ok(());
        }
        Err(invalid(
            "what the person agreed to is no longer what happens: show the preview again",
        ))
    }
}

impl SyncHost {
    /// What [`SyncHost::start_over`] would do now, for the person to agree to. Changes nothing.
    ///
    /// # Errors
    ///
    /// `invalidValue` when the database does not sync, still loads without
    /// [`StartOverOptions::anyway`], or a fingerprint to leave out is this device's, or of a
    /// device that was not removed, or none of the database; and when more device ids wrote what
    /// the new database would hold than a first device may have (export the records, and import
    /// them into a new database). `storage` when the database fails.
    pub fn start_over_preview(
        &mut self,
        db: &mut Database,
        options: &StartOverOptions,
    ) -> Result<StartOverReport> {
        self.can_start_over(options)?;
        let old = OldDevices::read(db)?;
        let (leave_out, work) = self.outcome(db, &old, options)?;
        Ok(old.report(&work, &leave_out, self.unread_batches()))
    }

    /// The device ids to leave out as `options` say, and what starting over does then.
    fn outcome(
        &self,
        db: &mut Database,
        old: &OldDevices,
        options: &StartOverOptions,
    ) -> Result<(Vec<(DeviceId, u64)>, StartOverWork)> {
        let sync = self
            .machine
            .database(&old.sync_id)
            .ok_or_else(|| invalid(NOT_SYNCING))?;
        let last_write = |id, named: &LastBatch| sync.last_write_named(id, named);
        let leave_out = old.leave_out(options.leave_out.as_deref(), last_write)?;
        let work = db.start_over_preview(&leave_out)?;
        check_first_ids(&work.writers)?;
        Ok((leave_out, work))
    }

    /// Makes this device the first of a new database (`spec/sync.md` section 7.11), with every
    /// record it shows, and the set-aside work the preview said comes back: a new sync id, epoch
    /// key and device keys, a new identity, and new device ids for all that is in the log. The
    /// old database's sync state goes, with this device's keys for it, in one SQLite transaction.
    /// Sync goes on with the new database, if it was started.
    ///
    /// The relay hears of the new database only after that: when it refuses to store it, nothing
    /// of the old sync is left, and the app starts over again, with another relay or another
    /// admission value.
    ///
    /// `progress` hears, now and then, how many of how many transactions have their new ids.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start_over_preview`], and `invalidValue` when `new.token` is not of a
    /// preview that still holds (show it again), when [`StartOverOptions::leave_out`] is `None` and
    /// the preview has work this device may have written itself ([`SetAsideDevice::maybe_own`]), or
    /// when the relay's origin is not valid;
    /// `storage` or the key store's error when keeping what the new database needs fails. The old database goes on then.
    pub fn start_over(
        &mut self,
        db: &mut Database,
        new: &StartOver<'_>,
        progress: &mut dyn FnMut(u64, u64),
        now: u64,
    ) -> Result<StartOverReport> {
        let now = self.begin(now)?;
        self.can_start_over(new.options)?;
        let old = OldDevices::read(db)?;
        let unread_batches = self.unread_batches();
        // All that can be refused is, before any key is made.
        self.connection_to(new.origin)?;
        let (leave_out, work) = self.outcome(db, &old, new.options)?;
        old.check_token(&new.token, &work, &leave_out)?;
        let unsure = work.set_aside.values().any(|work| work.maybe_own > 0);
        if new.options.leave_out.is_none() && unsure {
            return Err(invalid(
                "this device or a copy of it wrote work with this device's earlier keys: ask the \
                 person, and give the devices to leave out, or an empty list for none",
            ));
        }
        // Another copy's on this machine too: nothing names them any more after this.
        let old_keys = keys::all_named(&db.read_sync()?)?;
        let ids = db.ids_to_start_over(&work)?;
        let mut new_ids: Vec<DeviceId> = ids.iter().map(|(_, id)| *id).collect();
        new_ids.sort_unstable();
        let device = keys::make_pending(db, self.store.as_ref())?;
        let keys = device.public_keys().fingerprint();
        let started = self.write_new_database(
            db,
            new,
            device,
            (&ids, new_ids),
            &leave_out,
            &old_keys,
            |work| old.check_token(&new.token, work, &leave_out),
            progress,
        );
        let work = match started {
            Ok(work) => work,
            Err(error) => {
                // It is still named as pending, so a failure to forget it is made good later.
                let _ = keys::forget(self.store.as_ref(), &keys);
                return Err(error);
            }
        };
        let report = old.report(&work, &leave_out, unread_batches);
        new.origin.clone_into(&mut self.origin);
        // The new database is in the file, and its words must reach the person: a failure from here
        // on is the next call's.
        if let Err(error) = self.go_on_as_new(db, now) {
            self.broken = true;
            db.log_sync_warning(
                "syncNotResumed",
                &format!(
                    "the new database is made; sync did not go on: {}",
                    error.message()
                ),
            );
        }
        Ok(report)
    }

    /// Fails unless this host's database syncs and is whole, or the app says `anyway`.
    fn can_start_over(&self, options: &StartOverOptions) -> Result<()> {
        self.usable()?;
        let Some(status) = self.status() else {
            return Err(invalid(NOT_SYNCING));
        };
        if !options.anyway && (status.state == State::Joining || status.needs_words) {
            return Err(invalid(
                "the database still loads: wait for it, or say `anyway` to keep only what is here",
            ));
        }
        Ok(())
    }

    /// How many batches the relay has that this device has not taken in, while it is connected.
    fn unread_batches(&self) -> Option<u64> {
        self.machine.database(&self.sync_id?)?.unread_batches()
    }

    /// The one SQLite transaction that replaces the old database by the new one.
    #[allow(
        clippy::too_many_arguments,
        reason = "all of it goes into one transaction"
    )]
    fn write_new_database(
        &self,
        db: &mut Database,
        new: &StartOver<'_>,
        device: PrivateKeys,
        (ids, new_ids): (&[(DeviceId, DeviceId)], Vec<DeviceId>),
        leave_out: &[(DeviceId, u64)],
        old_keys: &[Fingerprint],
        agree: impl FnOnce(&StartOverWork) -> Result<()>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<StartOverWork> {
        let keys = device.public_keys().fingerprint();
        let (sync_id, sync) = first_steps(new.identity, device, new_ids, new.admission.clone())?;
        let mut machine = self.connection_to(new.origin)?;
        machine.add(sync);
        // With the machine off, `Stop` only gives the rows to keep.
        let actions = machine
            .handle(Event::Stop, 0, &OsRandom)
            .map_err(|_| super::host::no_random())?;
        let mut kept = Kept::default();
        for action in actions {
            let _ = kept.take(action);
        }
        let entries = kept.entries()?;
        let identity = new.identity.public_keys().fingerprint();
        let state = SyncState {
            admission: new.admission.clone(),
            ..SyncState::default()
        }
        .encode();
        // Named as pending, so that they are forgotten now or when the database next opens.
        let old_keys = old_keys.concat();
        let padding = self.padding_minimum.to_be_bytes();
        let store = match self.options.attachment_store {
            AttachmentStore::None => Some(&b"none"[..]),
            _ => None,
        };
        let mut changes = vec![
            SyncChange::Meta(SyncMeta::SyncId, Some(&sync_id)),
            SyncChange::Meta(SyncMeta::Identity, Some(&identity)),
            SyncChange::Meta(SyncMeta::Target, Some(new.origin.as_bytes())),
            SyncChange::Meta(SyncMeta::Keys, Some(&keys)),
            SyncChange::Meta(SyncMeta::State, Some(&state)),
            SyncChange::Meta(SyncMeta::PendingKeys, Some(&old_keys)),
            SyncChange::Meta(SyncMeta::PaddingMinimum, Some(&padding)),
            SyncChange::Meta(SyncMeta::AttachmentStore, store),
        ];
        changes.extend(kept.changes(&entries));
        db.start_over(leave_out, ids, &changes, agree, progress)
    }

    fn connection_to(&self, origin: &str) -> Result<Connection> {
        if !super::host::over_tls(origin) {
            return Err(super::host::no_tls());
        }
        Connection::new(origin, self.options)
            .map_err(|_| invalid("the relay's origin or the sync options are not valid"))
    }

    /// Forgets the old database's keys and all this host knew of it, and goes on from the file.
    fn go_on_as_new(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.pairing_keys.clear();
        self.forgotten.clear();
        self.recovery_keys = None;
        self.previous = None;
        self.first_upload_stopped = false;
        #[cfg(feature = "attachments")]
        {
            self.transfers = super::attachments::Transfers::default();
            cairndb_core::attachments::forget_asked(db);
        }
        // The new database is in the file, whatever the key store does: the old keys stay named
        // as pending there until they are forgotten.
        if let Err(error) = keys::forget_pending(db, self.store.as_ref()) {
            db.log_sync_warning(
                "keysNotForgotten",
                &format!("old device keys were not forgotten: {}", error.message()),
            );
        }
        self.reload(db, now)?;
        self.after(db, now)
    }
}

impl std::fmt::Debug for StartOver<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartOver")
            .field("options", &self.options)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old(sync_id: SyncId) -> OldDevices {
        OldDevices {
            sync_id,
            this: [0; 32],
            earlier: BTreeSet::new(),
            own: BTreeSet::new(),
            current: BTreeSet::new(),
            of_id: BTreeMap::new(),
            ids: BTreeMap::new(),
            removed_by: BTreeMap::new(),
            own_cutoffs: BTreeMap::new(),
        }
    }

    #[test]
    fn a_token_names_the_database_the_choice_and_the_outcome() {
        let work = StartOverWork::default();
        let mut other = StartOverWork::default();
        let mut set_aside = cairndb_core::SetAsideWork::default();
        other.set_aside.insert([5; 16], set_aside.clone());
        let mut same_counts = other.clone();
        set_aside.digest = [1; 32];
        same_counts.set_aside.insert([5; 16], set_aside);
        let choice = [([3; 16], 0)];
        let tokens = [
            old([1; 16]).token(&work, &[]),
            old([2; 16]).token(&work, &[]),
            old([1; 16]).token(&work, &choice),
            old([1; 16]).token(&work, &[([4; 16], 0)]),
            old([1; 16]).token(&other, &[]),
            old([1; 16]).token(&same_counts, &[]),
        ];
        assert_eq!(BTreeSet::from(tokens).len(), 6);
        assert_eq!(tokens[0], old([1; 16]).token(&work, &[]));
        for (n, token) in tokens.iter().enumerate() {
            let fits = old([1; 16]).check_token(token, &work, &[]).is_ok();
            assert_eq!(fits, n == 0);
        }
    }

    #[test]
    fn a_token_does_for_no_more_missing_files_than_it_was_given_for() {
        let missing = |missing_contents| {
            let mut work = StartOverWork::default();
            work.missing_contents = missing_contents;
            work
        };
        let old = old([1; 16]);
        let token = old.token(&missing(300), &[]);
        for (now, fits) in [(300, true), (2, true), (301, false), (u64::MAX, false)] {
            assert_eq!(old.check_token(&token, &missing(now), &[]).is_ok(), fits);
        }
    }
}
