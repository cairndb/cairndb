//! [`SyncHost`]: one database's sync, made, resumed and driven by the app.

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{Database, Durability, Error, ErrorKind, Result, SyncChange, SyncMeta};
use cairndb_crypto::{Key, OsRandom, PrivateKeys};
use cairndb_sync::SendError;
use cairndb_sync::batch::OwnChain;
use cairndb_sync::device_list::{DeviceId, Fingerprint, MAX_FIRST_DEVICE_IDS, SyncId, device_id};
use cairndb_sync::protocol::{
    Action, AttachmentStore, Connection, DatabaseSync, Event, Failed, NewDatabase, Notice,
    PairingError, PairingId, PairingUpdate, RecoveryUpdate, SessionToken, State, Status,
    StatusError, SyncOptions, SyncState,
};
use zeroize::Zeroizing;

use super::actions::{EntryRow, Kept, Pending};
use super::transport::Transport;
use super::{keys, record};
use crate::encryption::KeyStore;

/// What the app gives to start a host.
pub struct NewSync<'a> {
    /// The relay's origin, as RFC 6454 section 6.2 writes it, for example
    /// `https://relay.example.org`.
    pub origin: &'a str,
    /// The sync options (`spec/sync.md` section 16).
    pub options: SyncOptions,
    /// Where the device's keys for the database are kept.
    pub key_store: Arc<dyn KeyStore>,
    /// What moves the host's bytes.
    pub transport: Box<dyn Transport>,
    /// The app may keep the database file plain on disk, on purpose: the `off` of
    /// `encryptionAtRest`. Without it, a database file with no encryption at rest does not
    /// sync (`spec/encryption.md` section 11). It changes nothing for an encrypted file.
    pub allow_plain_on_disk: bool,
}

/// Something for the app to show or decide, from [`SyncHost::take_updates`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostUpdate {
    /// About a pairing (`spec/sync.md` section 9).
    Pairing {
        /// The pairing.
        pairing: PairingId,
        /// What happened.
        update: PairingUpdate,
    },
    /// The database is about to be created on the relay, and
    /// [`SyncOptions::ask_admission`](cairndb_sync::protocol::SyncOptions::ask_admission) is set:
    /// give the relay's admission value for it with [`SyncHost::give_admission`] within 30
    /// seconds.
    #[non_exhaustive]
    AdmissionNeeded {
        /// The database.
        sync_id: SyncId,
    },
    /// About a recovery with the recovery words ([`SyncHost::for_recovery`]). After any update
    /// but [`RecoveryUpdate::Joining`] nothing of it is left: the app drops the host, and may
    /// start again.
    Recovery(RecoveryUpdate),
    /// A reset or a recovery waits but the identity's keys are gone after a restart: give them
    /// with [`SyncHost::send_reset`], from the recovery words. For a recovery,
    /// [`Status::needs_words`] is set.
    IdentityNeeded,
    /// The database joined after a pairing but was not added in time: it no longer syncs.
    JoinFailed(PairingError),
    /// Content a read asked for is downloaded and checked: read these attachments again.
    /// Content refused by the relay, or downloaded wrong, is a notice of the status instead
    /// ([`Notice::AttachmentNotUploaded`](crate::sync::Notice::AttachmentNotUploaded),
    /// [`Notice::AttachmentNotDownloaded`](crate::sync::Notice::AttachmentNotDownloaded)).
    #[cfg(feature = "attachments")]
    #[non_exhaustive]
    AttachmentDownloaded {
        /// The attachments that show it.
        attachments: Vec<cairndb_sync::protocol::AttachmentRef>,
    },
}

/// One database's sync on one device (`spec/sync.md` section 12.1), run against the core.
///
/// Every call takes the database it syncs and the time in milliseconds since the Unix epoch;
/// the app gives the same database to every call. After the app writes to the database, it
/// calls [`SyncHost::local_writes`] so its transactions are sent.
///
/// When carrying out a step fails part way (the database or the key store fails), the file
/// may be behind the state in memory: that call's error is the failure, and every later call
/// fails with `storage` until the app drops the host and makes it again with
/// [`SyncHost::resume`] (or, before the database syncs, [`SyncHost::for_pairing`]). A random
/// source that gives no bytes fails only the call.
#[allow(clippy::struct_excessive_bools)] // each flag is one independent step of the exchange
pub struct SyncHost {
    pub(super) machine: Connection,
    /// The host's time at the last call, and how far it is ahead of the app's clock, which was
    /// set back since: the host's time never goes back, or its waits would last that much
    /// longer.
    last_call: u64,
    ahead: u64,
    /// The database's sync id; `None` for a device that waits to join by pairing.
    pub(super) sync_id: Option<SyncId>,
    pub(super) origin: String,
    pub(super) store: Arc<dyn KeyStore>,
    pub(super) transport: Box<dyn Transport>,
    /// The small parts of the state, as kept in the file.
    pub(super) state: SyncState,
    /// The fingerprint of the device's keys, and of its old keys while new ones wait.
    pub(super) keys: Option<Fingerprint>,
    pub(super) previous: Option<Fingerprint>,
    /// The last own batch of each own device id.
    pub(super) chains: BTreeMap<DeviceId, OwnChain>,
    /// The last own write number handed to the machine, per own device id.
    pub(super) handed: BTreeMap<DeviceId, u64>,
    /// Blob requests waiting for their answers.
    pub(super) blobs: BTreeMap<u64, Pending>,
    pub(super) next_blob: u64,
    /// The keys made for each pairing of this device as the new one.
    pub(super) pairing_keys: BTreeMap<PairingId, Fingerprint>,
    /// The keys made for a recovery that has not found its database.
    pub(super) recovery_keys: Option<Fingerprint>,
    pub(super) updates: Vec<HostUpdate>,
    /// The smallest padded length of a snapshot's content (`paddingMinimum`).
    pub(super) padding_minimum: u64,
    /// The options, to make the machine again ([`SyncHost::reload`]).
    pub(super) options: SyncOptions,
    /// Whether sync is on: [`SyncHost::start`] was called and [`SyncHost::stop`] was not.
    pub(super) started: bool,
    /// The record outside the file refused an own batch's number: the machine is made again.
    pub(super) claim_refused: bool,
    /// How many times the machine was made again, so that no action of an old one is carried.
    pub(super) generation: u64,
    /// New keys are needed while other ids of the `create` still hold unsent writes, which would
    /// be lost to the others: nothing more is sent (`spec/sync.md` section 7.9).
    pub(super) first_upload_stopped: bool,
    /// Earlier keys whose seeds were forgotten, in this process.
    pub(super) forgotten: std::collections::BTreeSet<Fingerprint>,
    /// The earlier keys whose changes only this file holds, which the log named already.
    only_here: std::collections::BTreeSet<Fingerprint>,
    /// A step failed part way: the file may be behind the machine, so the host takes no more
    /// calls; the app resumes it from the database ([`SyncHost::resume`]).
    pub(super) broken: bool,
    /// Attachment content on its way to or from the relay.
    #[cfg(feature = "attachments")]
    pub(super) transfers: super::attachments::Transfers,
}

impl SyncHost {
    /// Starts syncing a database that has never synced (`spec/sync.md` section 7.2): makes
    /// the device's keys, a sync id and epoch 1's key, all from the operating system's random
    /// source, and signs the `create` with `identity`, the keys derived from the recovery root.
    /// The database keeps its log: its device ids are named in the `create`. Nothing is sent
    /// before [`SyncHost::start`].
    ///
    /// # Errors
    ///
    /// `invalidValue` when the database was opened with [`Durability::Normal`], is a file with
    /// no encryption at rest and `new` does not say it is plain on purpose, already syncs,
    /// `new` holds an origin or options that are not valid, or `admission` is given with
    /// [`SyncOptions::ask_admission`](cairndb_sync::protocol::SyncOptions::ask_admission); `storage`
    /// or the key store's error when keeping what sync needs fails.
    pub fn create(
        db: &mut Database,
        new: NewSync<'_>,
        identity: &PrivateKeys,
        admission: Option<Vec<u8>>,
    ) -> Result<Self> {
        check_can_sync(db)?;
        check_encrypted(db, new.allow_plain_on_disk)?;
        if db.read_sync()?.meta(SyncMeta::SyncId).is_some() {
            return Err(invalid("the database already syncs"));
        }
        let mut host = Self::new(new)?;
        host.check_admission(admission.as_deref())?;
        keys::forget_pending(db, host.store.as_ref())?;
        let device = keys::make_pending(db, host.store.as_ref())?;
        let fingerprint = device.public_keys().fingerprint();
        let device_ids = db.own_device_ids()?;
        let origin = host.origin.clone();
        let write = || {
            let machine = Connection::new(&origin, host.options)
                .map_err(|_| invalid("the relay's origin or the sync options are not valid"))?;
            let made = NewDatabaseRows::make(machine, identity, device, device_ids, admission)?;
            // In one SQLite transaction: a database that ends in between syncs as made, or not.
            let entries = made.kept.entries()?;
            let mut changes = made.changes(&origin, &entries);
            changes.push(SyncChange::Meta(SyncMeta::PendingKeys, None));
            let padding = host.padding_minimum.to_be_bytes();
            changes.extend(host.core_rows(&padding));
            db.write_sync(&changes)?;
            Ok(made)
        };
        let made = match write() {
            Ok(made) => made,
            Err(error) => {
                // Still named as pending: one that is not forgotten now is when sync next starts.
                let _ = keys::forget_pending(db, host.store.as_ref());
                return Err(error);
            }
        };
        #[cfg(feature = "attachments")]
        cairndb_core::attachments::forget_asked(db);
        host.machine = made.machine;
        host.state = made.state;
        host.sync_id = Some(made.sync_id);
        host.keys = Some(fingerprint);
        Ok(host)
    }

    /// An app gives one fixed admission value, or is asked for each.
    pub(super) fn check_admission(&self, fixed: Option<&[u8]>) -> Result<()> {
        if fixed.is_some() && self.options.ask_admission {
            return Err(invalid(
                "give a fixed `admission` or the option `admissionToken`, not both",
            ));
        }
        Ok(())
    }

    /// A host for a device that will join a database by pairing ([`SyncHost::pair_with_code`]).
    /// The database must be empty (`spec/sync.md` section 7.3).
    ///
    /// # Errors
    ///
    /// `databaseNotEmpty` when the database holds data; `invalidValue` when it was opened with
    /// [`Durability::Normal`], is a file with no encryption at rest and `new` does not say it
    /// is plain on purpose, already syncs, or `new` is not valid.
    pub fn for_pairing(db: &mut Database, new: NewSync<'_>) -> Result<Self> {
        check_can_sync(db)?;
        check_encrypted(db, new.allow_plain_on_disk)?;
        if db.read_sync()?.meta(SyncMeta::SyncId).is_some() {
            return Err(invalid("the database already syncs"));
        }
        check_empty(db)?;
        let host = Self::new(new)?;
        keys::forget_pending(db, host.store.as_ref())?;
        Ok(host)
    }

    /// A host that recovers a database with the recovery words, when no device is at hand to pair
    /// with (`spec/sync.md` section 7.3): `identity` is the identity's keys, derived from the
    /// words. The database must be empty. Once started, the host asks the relay which databases
    /// the identity created; with one, or with `wanted` among them, this device adds itself and
    /// loads it, and then syncs as any other. [`HostUpdate::Recovery`] tells what happened.
    ///
    /// `identity` is kept in memory only, until the relay has the entry that adds this device.
    /// If the app ends before, [`HostUpdate::IdentityNeeded`] asks for the words again.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::for_pairing`]; the key store's error.
    pub fn for_recovery(
        db: &mut Database,
        new: NewSync<'_>,
        identity: PrivateKeys,
        wanted: Option<SyncId>,
    ) -> Result<Self> {
        let mut host = Self::for_pairing(db, new)?;
        let device = keys::make_pending(db, host.store.as_ref())?;
        host.recovery_keys = Some(device.public_keys().fingerprint());
        // The machine is off: it has nothing to do yet.
        host.machine
            .find_database(identity, device, wanted, 0, &OsRandom)
            .map_err(|e| invalid(e.name()))?;
        Ok(host)
    }

    /// The host of a database that synced before, from what it kept in the file and the
    /// device's keys in `key_store`; `None` when the database has never synced. The relay's
    /// origin is the one kept.
    ///
    /// # Errors
    ///
    /// `invalidValue` when the database was opened with [`Durability::Normal`], syncs and is a
    /// file with no encryption at rest while `allow_plain_on_disk` is false, or `options`
    /// are not valid; `keyUnavailable` when the key store lacks the device's keys; `storage`
    /// when what was kept does not read.
    pub fn resume(
        db: &mut Database,
        options: SyncOptions,
        key_store: Arc<dyn KeyStore>,
        transport: Box<dyn Transport>,
        allow_plain_on_disk: bool,
    ) -> Result<Option<Self>> {
        // Until this host has a session, a read of content not held says `offline`.
        #[cfg(feature = "attachments")]
        cairndb_core::attachments::set_reachable(db, None);
        check_can_sync(db)?;
        // A database that synced encrypted and was decrypted since syncs only if the app says,
        // checked before anything is changed or a key read.
        if db.read_sync()?.meta(SyncMeta::SyncId).is_some() {
            check_encrypted(db, allow_plain_on_disk)?;
        }
        // Keys a step made and did not take before it failed or the process died.
        keys::forget_pending(db, key_store.as_ref())?;
        let Some(resumed) = record::resume(db, key_store.as_ref())? else {
            return Ok(None);
        };
        let new = NewSync {
            origin: &resumed.origin,
            options,
            key_store,
            transport,
            allow_plain_on_disk,
        };
        let mut host = Self::new(new)?;
        host.tell_core(db)?;
        host.take_resumed(resumed)?;
        Ok(Some(host))
    }

    /// Takes what the file holds of the database's sync into the host and its machine.
    fn take_resumed(&mut self, resumed: record::Resumed) -> Result<()> {
        let stored = resumed.stored;
        self.sync_id = Some(stored.sync_id);
        self.keys = Some(stored.device.public_keys().fingerprint());
        self.previous = stored
            .previous_device
            .as_ref()
            .map(|keys| keys.public_keys().fingerprint());
        self.state = stored.state.clone();
        self.handed = resumed
            .chains
            .values()
            .map(|chain| (chain.device_id, chain.last_write))
            .collect();
        self.chains = resumed.chains;
        let sync = DatabaseSync::resume(stored).map_err(|e| {
            Error::new(
                ErrorKind::Storage,
                format!("sync's kept state: {}", e.name()),
            )
        })?;
        self.machine.add(sync);
        Ok(())
    }

    /// Makes the machine again from the file, after the record outside the file refused an
    /// own batch's number (`spec/storage.md` section 15.1): the file is a copy, or a restore,
    /// and the core already writes under a new id. The connection closes, nothing the old
    /// machine sealed is kept or sent, and the new machine, started again if sync was on,
    /// asks for new keys at the end of the call (`spec/sync.md` section 7.9).
    pub(super) fn reload(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.claim_refused = false;
        self.generation += 1;
        self.transport.close();
        self.blobs.clear();
        #[cfg(feature = "attachments")]
        {
            self.transfers.forget_requests();
            cairndb_core::attachments::set_reachable(db, None);
        }
        let Some(resumed) = record::resume(db, self.store.as_ref())? else {
            self.broken = true;
            return Err(Error::new(ErrorKind::Storage, "the sync record is gone"));
        };
        self.machine = Connection::new(&self.origin, self.options)
            .map_err(|_| invalid("the relay's origin or the sync options are not valid"))?;
        self.take_resumed(resumed)
            .inspect_err(|_| self.broken = true)?;
        // The machine hears that the id is not owned before it starts: it logs in and reports
        // nothing under the old keys while new ones are needed.
        self.check_owned(db, now)?;
        if self.started {
            self.give_core_state(db, now)?;
            self.handle(db, Event::Start, now)?;
        }
        Ok(())
    }

    fn new(new: NewSync<'_>) -> Result<Self> {
        if !over_tls(new.origin) {
            return Err(no_tls());
        }
        let machine = Connection::new(new.origin, new.options)
            .map_err(|_| invalid("the relay's origin or the sync options are not valid"))?;
        Ok(Self {
            machine,
            last_call: 0,
            ahead: 0,
            sync_id: None,
            origin: new.origin.to_owned(),
            store: new.key_store,
            transport: new.transport,
            state: SyncState::default(),
            keys: None,
            previous: None,
            chains: BTreeMap::new(),
            handed: BTreeMap::new(),
            blobs: BTreeMap::new(),
            next_blob: 1,
            pairing_keys: BTreeMap::new(),
            recovery_keys: None,
            updates: Vec::new(),
            padding_minimum: new.options.padding_minimum,
            options: new.options,
            started: false,
            claim_refused: false,
            generation: 0,
            first_upload_stopped: false,
            forgotten: std::collections::BTreeSet::new(),
            only_here: std::collections::BTreeSet::new(),
            broken: false,
            #[cfg(feature = "attachments")]
            transfers: super::attachments::Transfers::default(),
        })
    }

    /// Keeps in the database file what its attachments need from now on, even before a host is
    /// made in a later opening: this host's `paddingMinimum` (`spec/encryption.md` section 11),
    /// and whether `attachmentStore` is `none` (`spec/sync.md` section 7.10). Called
    /// once the database syncs: when it is created or joined, and at each resume.
    fn tell_core(&self, db: &mut Database) -> Result<()> {
        #[cfg(feature = "attachments")]
        cairndb_core::attachments::forget_asked(db);
        db.write_sync(&self.core_rows(&self.padding_minimum.to_be_bytes()))
    }

    /// The rows of [`SyncHost::tell_core`]; `padding` is the `paddingMinimum`, big-endian.
    pub(super) fn core_rows<'a>(&self, padding: &'a [u8; 8]) -> [SyncChange<'a>; 2] {
        let store = match self.options.attachment_store {
            AttachmentStore::None => Some(&b"none"[..]),
            _ => None,
        };
        [
            SyncChange::Meta(SyncMeta::PaddingMinimum, Some(padding)),
            SyncChange::Meta(SyncMeta::AttachmentStore, store),
        ]
    }

    /// The database's sync id, once it syncs.
    #[must_use]
    pub fn sync_id(&self) -> Option<SyncId> {
        self.sync_id
    }

    /// The session token of the login now, which blob requests carry; none while there is no
    /// connection. A request that is long under way takes it again from here: a token ends 10
    /// minutes after its connection closed (`spec/sync.md` section 7.1).
    #[must_use]
    pub fn session_token(&self) -> Option<SessionToken> {
        self.machine.session_token(&self.sync_id?)
    }

    /// The sync status (`spec/sync.md` section 15), once the database syncs. With the
    /// `attachments` feature, the host adds what it knows of attachment content: the uploads
    /// left (`pendingAttachments`, as of its last call) and the notices of transfers.
    #[must_use]
    pub fn status(&self) -> Option<Status> {
        let mut status = self.machine.status(&self.sync_id?)?;
        if self.first_upload_stopped {
            status.state = State::Stopped;
            status.error = Some(StatusError {
                name: "firstUploadStopped",
                code: None,
                retry_at: None,
            });
        }
        #[cfg(feature = "attachments")]
        self.transfers.add_to(&mut status);
        if self.ahead > 0 {
            // As the app's clock reads.
            let back = |at: &mut Option<u64>| *at = at.map(|at| at.saturating_sub(self.ahead));
            back(&mut status.last_exchange);
            if let Some(error) = &mut status.error {
                back(&mut error.retry_at);
            }
        }
        Some(status)
    }

    /// When to call [`SyncHost::tick`] next, in milliseconds since the Unix epoch.
    #[must_use]
    pub fn wakes_at(&self) -> Option<u64> {
        let wakes = self.machine.wakes_at();
        #[cfg(feature = "attachments")]
        let wakes = [wakes, self.transfers.wakes_at()]
            .into_iter()
            .flatten()
            .min();
        wakes.map(|at| at.saturating_sub(self.ahead))
    }

    /// A call of the app starts, at `now` on its clock: the host's time, unless the host is
    /// broken.
    pub(super) fn begin(&mut self, now: u64) -> Result<u64> {
        self.usable()?;
        self.ahead = match self.last_call.checked_sub(now) {
            // The clock is right again, or was never set back.
            None | Some(0) => 0,
            Some(back) => self.ahead.max(back),
        };
        self.last_call = now.saturating_add(self.ahead);
        Ok(self.last_call)
    }

    /// The updates for the app since the last call.
    pub fn take_updates(&mut self) -> Vec<HostUpdate> {
        std::mem::take(&mut self.updates)
    }

    /// Gives `event` to the machine and carries out what it returns.
    pub(super) fn handle(&mut self, db: &mut Database, event: Event<'_>, now: u64) -> Result<()> {
        match self.machine.handle(event, now, &OsRandom) {
            Ok(actions) => self.carry(db, actions, now),
            Err(Failed { actions, .. }) => {
                self.carry(db, actions, now)?;
                Err(no_random())
            }
        }
    }

    /// Carries out the actions of a step the app asked for, even when it failed part way.
    pub(super) fn finish_step<E>(
        &mut self,
        db: &mut Database,
        result: std::result::Result<Vec<Action>, Failed<SendError<E>>>,
        now: u64,
    ) -> Result<()> {
        match result {
            Ok(actions) => {
                self.carry(db, actions, now)?;
                self.after(db, now)
            }
            Err(Failed { actions, error }) => {
                self.carry(db, actions, now)?;
                Err(send_error(&error))
            }
        }
    }

    /// What the core holds that reports tell the others (`spec/sync.md` section 8.1).
    pub(super) fn give_core_state(&mut self, db: &mut Database, now: u64) -> Result<()> {
        if self.sync_id.is_none() {
            return Ok(());
        }
        self.note_left_ids(db)?;
        let event = self.core_state(db)?;
        self.handle(db, event, now)?;
        // A leave kept over a restart waits for the files as before.
        #[cfg(feature = "attachments")]
        self.tell_uploads(db, now)?;
        Ok(())
    }

    /// After each call: new keys made when the core writes under an id the keys do not own,
    /// own transactions handed, and the join's state let go once joined.
    pub(super) fn after(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let done = self.after_steps(db, now);
        // A step that failed may come before the transfers': they are tried again later.
        #[cfg(feature = "attachments")]
        if done.is_err() {
            self.transfer_again(now);
        }
        done
    }

    fn after_steps(&mut self, db: &mut Database, now: u64) -> Result<()> {
        // The wait after a failure is over even if there is no transfer to start yet.
        #[cfg(feature = "attachments")]
        self.transfers.no_failure();
        if self.sync_id.is_none() {
            return Ok(());
        }
        let joining = self.joining();
        if !joining && self.state.target.is_some() {
            self.state.target = None;
            self.state.added_by = None;
            self.state.added_before = None;
            self.state.recovering = false;
            self.state.snapshot_tried = false;
            record::keep_state(db, &self.state)?;
        }
        if joining {
            // The records it has taken in show their attachments, which the app may read.
            #[cfg(feature = "attachments")]
            self.next_transfer(db, now)?;
            return Ok(());
        }
        self.forget_removed_keys()?;
        self.note_left_ids(db)?;
        self.check_owned(db, now)?;
        self.decide_left_ids(db, now)?;
        #[cfg(feature = "attachments")]
        self.next_transfer(db, now)?;
        self.log_only_here(db);
        // Only a current device adds new keys; a removed one waits for a reset to keep it.
        let current = self
            .status()
            .is_some_and(|s| s.devices.iter().any(|d| d.this_device && d.current));
        let sync = self.sync_id.and_then(|id| self.machine.database(&id));
        let new_keys = self.state.new_keys_needed.is_some()
            && self.previous.is_none()
            && current
            && !sync.is_some_and(DatabaseSync::is_comparing);
        // The relay holds other batches under this device's ids, or nothing it can use there, and
        // no later keys could send the rest as it is: the person starts over again.
        self.first_upload_stopped = new_keys && !self.unsent_first_ids(db)?.is_empty();
        if new_keys && !self.first_upload_stopped {
            self.replace_keys(db, now)?;
        }
        self.hand_own(db, now)?;
        #[cfg(feature = "attachments")]
        self.tell_uploads(db, now)?;
        Ok(())
    }

    /// Warns, once for each of this device's earlier keys, of changes that only this file holds
    /// ([`Notice::OnlyInThisCopy`]).
    fn log_only_here(&mut self, db: &Database) {
        for notice in self.status().map(|s| s.notices).unwrap_or_default() {
            if let Notice::OnlyInThisCopy { device, changes } = notice
                && self.only_here.insert(device)
            {
                db.log_sync_warning(
                    "onlyInThisCopy",
                    &format!(
                        "only this copy of the database holds {changes} changes made before its \
                         files were copied or put back"
                    ),
                );
            }
        }
    }

    /// Whether the database waits to be added after a pairing (or does not sync yet).
    pub(super) fn joining(&self) -> bool {
        self.status().is_none_or(|s| s.state == State::Joining)
    }

    /// The pairing of this device as the new one ended with a join: the database takes the id
    /// its keys derive, and starts keeping its sync state.
    pub(super) fn joined(
        &mut self,
        db: &mut Database,
        pairing: PairingId,
        update: &PairingUpdate,
        now: u64,
    ) -> Result<()> {
        let PairingUpdate::Joining {
            sync_id,
            identity,
            target,
            added_by,
            added_before,
        } = update
        else {
            return Ok(());
        };
        let Some(fingerprint) = self.pairing_keys.remove(&pairing) else {
            return Ok(());
        };
        // Keys made for other pairings of this device are not needed: forgotten while the file
        // still names them as pending, so that none is left if the process dies.
        for (_, other) in std::mem::take(&mut self.pairing_keys) {
            keys::forget(self.store.as_ref(), &other)?;
        }
        let state = SyncState {
            created: true,
            target: Some(target.clone()),
            added_by: *added_by,
            added_before: *added_before,
            ..SyncState::default()
        };
        self.start_joining(db, sync_id, identity, fingerprint, state, now)
    }

    /// A recovery found its database, which starts keeping its sync state; or it is over, and the
    /// keys made for it are forgotten.
    pub(super) fn recovered(
        &mut self,
        db: &mut Database,
        update: &RecoveryUpdate,
        now: u64,
    ) -> Result<()> {
        let Some(fingerprint) = self.recovery_keys.take() else {
            return Ok(());
        };
        let RecoveryUpdate::Joining { sync_id, identity } = update else {
            return keys::forget_pending(db, self.store.as_ref());
        };
        let state = SyncState {
            created: true,
            target: Some(BTreeMap::new()),
            recovering: true,
            ..SyncState::default()
        };
        self.start_joining(db, sync_id, identity, fingerprint, state, now)
    }

    /// The database, still empty, takes the id its keys derive, and starts keeping its sync
    /// state.
    fn start_joining(
        &mut self,
        db: &mut Database,
        sync_id: &SyncId,
        identity: &Fingerprint,
        fingerprint: Fingerprint,
        state: SyncState,
        now: u64,
    ) -> Result<()> {
        check_empty(db)?;
        self.state = state;
        record::start(
            db,
            &record::Start {
                sync_id,
                identity,
                origin: &self.origin,
                keys: &fingerprint,
                state: &self.state,
                device_id: device_id(sync_id, &fingerprint),
            },
        )?;
        self.tell_core(db)?;
        self.sync_id = Some(*sync_id);
        self.keys = Some(fingerprint);
        self.give_core_state(db, now)
    }
}

/// A new database (`spec/sync.md` section 7.2): its machine, still off, and the first rows of its
/// sync state, for the caller to write in one SQLite transaction.
pub(super) struct NewDatabaseRows {
    pub(super) machine: Connection,
    pub(super) sync_id: SyncId,
    pub(super) state: SyncState,
    /// The `create` and the first device's grant.
    pub(super) kept: Kept,
    identity: Fingerprint,
    keys: Fingerprint,
    encoded: Vec<u8>,
}

impl NewDatabaseRows {
    /// As [`first_steps`], with the database added to `machine`.
    pub(super) fn make(
        mut machine: Connection,
        identity: &PrivateKeys,
        device: PrivateKeys,
        device_ids: Vec<DeviceId>,
        admission: Option<Vec<u8>>,
    ) -> Result<Self> {
        let keys = device.public_keys().fingerprint();
        let (sync_id, sync) = first_steps(identity, device, device_ids, admission.clone())?;
        machine.add(sync);
        // With the machine off, `Stop` only gives the rows to keep.
        let actions = machine
            .handle(Event::Stop, 0, &OsRandom)
            .map_err(|_| no_random())?;
        let mut kept = Kept::default();
        for action in actions {
            let _ = kept.take(action);
        }
        let mut state = SyncState {
            admission,
            ..SyncState::default()
        };
        kept.put_in(&mut state);
        Ok(Self {
            machine,
            sync_id,
            kept,
            identity: identity.public_keys().fingerprint(),
            keys,
            encoded: state.encode(),
            state,
        })
    }

    /// The rows; `entries` are those of `kept`.
    pub(super) fn changes<'a>(
        &'a self,
        origin: &'a str,
        entries: &'a [EntryRow<'a>],
    ) -> Vec<SyncChange<'a>> {
        let mut changes = vec![
            SyncChange::Meta(SyncMeta::SyncId, Some(&self.sync_id)),
            SyncChange::Meta(SyncMeta::Identity, Some(&self.identity)),
            SyncChange::Meta(SyncMeta::Target, Some(origin.as_bytes())),
            SyncChange::Meta(SyncMeta::Keys, Some(&self.keys)),
            SyncChange::Meta(SyncMeta::State, Some(&self.encoded)),
        ];
        changes.extend(self.kept.changes(entries));
        changes
    }
}

/// A new database's machine (`spec/sync.md` section 7.2), with a new sync id and epoch 1's key
/// from the operating system's random source: `identity` signs the `create`, which names the
/// first `device` and the `device_ids` its log uses.
fn first_steps(
    identity: &PrivateKeys,
    device: PrivateKeys,
    device_ids: Vec<DeviceId>,
    admission: Option<Vec<u8>>,
) -> Result<(SyncId, DatabaseSync)> {
    check_first_ids(&device_ids)?;
    let mut sync_id = [0; 16];
    let mut epoch_key = Zeroizing::new([0; 32]);
    random(&mut sync_id)?;
    random(epoch_key.as_mut())?;
    let new = NewDatabase {
        sync_id,
        identity,
        device,
        device_ids,
        epoch_key: Key::copy_from(&epoch_key),
        admission,
    };
    let sync = DatabaseSync::create(new, &OsRandom).map_err(|e| send_error(&e))?;
    Ok((sync_id, sync))
}

/// Fails when a `create` cannot name all of `device_ids`.
pub(super) fn check_first_ids(device_ids: &[DeviceId]) -> Result<()> {
    if device_ids.len() > MAX_FIRST_DEVICE_IDS {
        return Err(invalid(
            "too many device ids wrote what the database holds: export it, and import that into a \
             new database",
        ));
    }
    Ok(())
}

/// A synced database must be durable at every commit (`spec/storage.md` section 4.5).
fn check_can_sync(db: &Database) -> Result<()> {
    if db.durability() != Durability::Full {
        return Err(invalid(
            "a database that syncs must be opened with durability full",
        ));
    }
    Ok(())
}

/// A database file syncs only with encryption at rest, or when the app keeps it plain
/// on purpose (`spec/encryption.md` section 11): its copies and backups would otherwise hold
/// the synced data in the clear. A database in memory is never on disk.
fn check_encrypted(db: &Database, allow_plain_on_disk: bool) -> Result<()> {
    if db.plain_on_disk() && !allow_plain_on_disk {
        return Err(invalid(
            "a database that syncs is encrypted on disk: open it with encryption at rest, or say \
             that it is plain on purpose",
        ));
    }
    Ok(())
}

/// A database joins only while it holds no transaction (`spec/sync.md` section 7.3).
pub(super) fn check_empty(db: &Database) -> Result<()> {
    if db.version_vector()?.is_empty() {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::DatabaseNotEmpty,
            "a database joins one that syncs only while it holds no data",
        ))
    }
}

fn random(bytes: &mut [u8]) -> Result<()> {
    use cairndb_crypto::RandomSource as _;
    OsRandom.fill_random(bytes).map_err(|_| no_random())
}

/// A take's random offset, in `1..2^39`, from the operating system's generator.
pub(super) fn take_offset() -> Result<u64> {
    let mut bytes = [0; 8];
    random(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes) % ((1 << 39) - 1) + 1)
}

pub(super) fn no_random() -> Error {
    Error::new(
        ErrorKind::Storage,
        "the operating system gave no random bytes",
    )
}

pub(super) fn no_tls() -> Error {
    invalid("the relay is reached over TLS (https:); http: only for a relay on this machine")
}

pub(super) fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}

pub(super) fn send_error<E>(error: &SendError<E>) -> Error {
    match error {
        SendError::Refused(e) => {
            let kind = match e {
                cairndb_sync::Error::DeviceRemoved => ErrorKind::DeviceRemoved,
                cairndb_sync::Error::UnsupportedSuite => ErrorKind::UnsupportedSuite,
                _ => ErrorKind::InvalidValue,
            };
            Error::new(kind, e.name())
        }
        SendError::Random(_) => no_random(),
    }
}

/// Whether `origin` is reached over TLS (`spec/sync.md` section 4.1), or is plain `http:` on
/// this machine (a loopback host), for a relay run while developing or testing.
pub(super) fn over_tls(origin: &str) -> bool {
    if origin.starts_with("https://") {
        return true;
    }
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let host = match rest.rfind(':') {
        Some(at) if !rest[at..].contains(']') => &rest[..at],
        _ => rest,
    };
    host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
}
