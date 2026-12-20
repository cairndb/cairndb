//! [`SyncHost`]: one database's sync, made, resumed and driven by the app.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cairndb_core::{Database, Durability, Error, ErrorKind, Result, SyncChange, SyncMeta};
use cairndb_crypto::{Key, OsRandom, PrivateKeys};
use cairndb_sync::SendError;
use cairndb_sync::batch::OwnChain;
use cairndb_sync::device_list::{DeviceId, Fingerprint, SyncId, device_id};
use cairndb_sync::protocol::{
    Action, CodeInput, CodeKind, Connection, DatabaseSync, Event, Failed, NewDatabase, PairingCode,
    PairingError, PairingId, PairingUpdate, State, Status, SyncOptions, SyncState,
};
use zeroize::Zeroizing;

use super::actions::{Kept, Pending};
use super::transport::{BlobAnswer, Transport};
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
    /// A reset waits but the identity's keys are gone after a restart: give them with
    /// [`SyncHost::send_reset`], from the recovery words.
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
pub struct SyncHost {
    pub(super) machine: Connection,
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
    /// Earlier keys whose seeds were forgotten, in this process.
    pub(super) forgotten: std::collections::BTreeSet<Fingerprint>,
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
    /// or `new` holds an origin or options that are not valid; `storage` or the key store's
    /// error when keeping what sync needs fails.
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
        keys::forget_pending(db, host.store.as_ref())?;
        let mut sync_id = [0; 16];
        let mut epoch_key = Zeroizing::new([0; 32]);
        random(&mut sync_id)?;
        random(epoch_key.as_mut())?;
        let device = keys::make_pending(db, host.store.as_ref())?;
        let fingerprint = device.public_keys().fingerprint();
        let device_ids = db.own_device_ids()?;
        let made = DatabaseSync::create(
            NewDatabase {
                sync_id,
                identity,
                device,
                device_ids,
                epoch_key: Key::from_bytes(*epoch_key),
                admission: admission.clone(),
            },
            &OsRandom,
        );
        let sync = match made {
            Ok(sync) => sync,
            Err(e) => {
                keys::forget_pending(db, host.store.as_ref())?;
                return Err(send_error(&e));
            }
        };
        host.state = SyncState {
            admission,
            ..SyncState::default()
        };
        let identity = identity.public_keys().fingerprint();
        record::start(
            db,
            &record::Start {
                sync_id: &sync_id,
                identity: &identity,
                origin: &host.origin,
                keys: &fingerprint,
                state: &host.state,
                device_id: None,
            },
        )?;
        host.tell_core(db)?;
        host.machine.add(sync);
        host.sync_id = Some(sync_id);
        host.keys = Some(fingerprint);
        // The `create` entry and this device's grant go into the file now, as the machine
        // queued them: a database closed before `start` resumes from them. With the machine
        // off, `Stop` does nothing else.
        host.handle(db, Event::Stop, 0)?;
        Ok(host)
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
            return Err(invalid(
                "the relay is reached over TLS (https:); http: only for a relay on this machine",
            ));
        }
        let machine = Connection::new(new.origin, new.options)
            .map_err(|_| invalid("the relay's origin or the sync options are not valid"))?;
        Ok(Self {
            machine,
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
            updates: Vec::new(),
            padding_minimum: new.options.padding_minimum,
            options: new.options,
            started: false,
            claim_refused: false,
            generation: 0,
            forgotten: std::collections::BTreeSet::new(),
            broken: false,
            #[cfg(feature = "attachments")]
            transfers: super::attachments::Transfers::default(),
        })
    }

    /// Keeps in the database file what content prepared for it needs from now on, even
    /// before a host is made in a later opening: this host's `paddingMinimum`
    /// (`spec/encryption.md` section 11). Called once the database syncs: when it is created
    /// or joined, and at each resume.
    fn tell_core(&self, db: &mut Database) -> Result<()> {
        let value = self.padding_minimum.to_be_bytes();
        db.write_sync(&[SyncChange::Meta(SyncMeta::PaddingMinimum, Some(&value))])
    }

    /// The database's sync id, once it syncs.
    #[must_use]
    pub fn sync_id(&self) -> Option<SyncId> {
        self.sync_id
    }

    /// The sync status (`spec/sync.md` section 15), once the database syncs. With the
    /// `attachments` feature, the host adds what it knows of attachment content: the uploads
    /// left (`pendingAttachments`, as of its last call) and the notices of transfers.
    #[must_use]
    pub fn status(&self) -> Option<Status> {
        #[cfg_attr(not(feature = "attachments"), allow(unused_mut))]
        let mut status = self.machine.status(&self.sync_id?)?;
        #[cfg(feature = "attachments")]
        self.transfers.add_to(&mut status);
        Some(status)
    }

    /// When to call [`SyncHost::tick`] next, in milliseconds since the Unix epoch.
    #[must_use]
    pub fn wakes_at(&self) -> Option<u64> {
        let machine = self.machine.wakes_at();
        #[cfg(feature = "attachments")]
        if let Some(at) = self.transfers.wakes_at() {
            return Some(machine.map_or(at, |m| m.min(at)));
        }
        machine
    }

    /// The updates for the app since the last call.
    pub fn take_updates(&mut self) -> Vec<HostUpdate> {
        std::mem::take(&mut self.updates)
    }

    /// Starts sync: the host connects, and sends the transactions the database holds that it
    /// has not sent.
    ///
    /// # Errors
    ///
    /// `storage` when the database or the random source fails.
    pub fn start(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        self.started = true;
        #[cfg(feature = "attachments")]
        self.transfers.try_again();
        self.give_core_state(db, now)?;
        self.handle(db, Event::Start, now)?;
        self.after(db, now)
    }

    /// Stops sync: the host closes the connection and stays off until [`SyncHost::start`].
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn stop(&mut self, db: &mut Database, now: u64) -> Result<()> {
        // Even a broken host stops downloading: reads say `offline` from now on.
        #[cfg(feature = "attachments")]
        cairndb_core::attachments::set_reachable(db, None);
        self.usable()?;
        self.started = false;
        #[cfg(feature = "attachments")]
        self.transfers.forget_requests();
        self.handle(db, Event::Stop, now)
    }

    /// The connection the host asked for is open.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn connected(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        self.handle(db, Event::Connected, now)?;
        self.after(db, now)
    }

    /// The connection closed, failed, or could not be opened.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn closed(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        self.handle(db, Event::Closed, now)?;
        self.after(db, now)
    }

    /// A message came from the relay.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn received(&mut self, db: &mut Database, message: &[u8], now: u64) -> Result<()> {
        self.usable()?;
        self.handle(db, Event::Received(message), now)?;
        self.after(db, now)
    }

    /// The time [`SyncHost::wakes_at`] gave came.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn tick(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        self.handle(db, Event::Timer, now)?;
        self.after(db, now)
    }

    /// The app wrote to the database: the host hands its new transactions to sync.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn local_writes(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        self.check_owned(db, now)?;
        self.hand_own(db, now)
    }

    /// Ends the batching window at once (`flushSync`).
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn flush(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        self.handle(db, Event::Flush { sync_id }, now)
    }

    /// Asks for an exchange now (`syncNow`).
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn sync_now(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        #[cfg(feature = "attachments")]
        self.transfers.try_again();
        self.handle(db, Event::SyncNow, now)?;
        self.after(db, now)
    }

    /// Starts the transfers of attachment content that wait (`spec/sync.md` section 7.10):
    /// a download a read asked for, or the next upload. The host also starts them after each
    /// of its calls; the app calls this after a read failed with `attachmentUnavailable`
    /// (`downloading`), so the download starts without waiting for sync's next call, and reads
    /// again at [`HostUpdate::AttachmentDownloaded`]. A download that failed a moment ago is
    /// tried again at once only when a read asked since.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    #[cfg(feature = "attachments")]
    pub fn transfer(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        self.next_transfer(db, now)
    }

    /// A blob request's outcome, by the id the [`Transport`] was given.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn blob_answer(
        &mut self,
        db: &mut Database,
        id: u64,
        answer: BlobAnswer,
        now: u64,
    ) -> Result<()> {
        self.usable()?;
        let answered = self.answered(db, id, answer, now);
        if answered.is_err() && self.broken {
            return answered;
        }
        // Even when an answer's step failed without breaking the host (a transfer's core
        // step, a snapshot that did not load), what each host call does next still runs. The
        // app hears the first error; a second is logged.
        let after = self.after(db, now);
        match (answered, after) {
            (Err(first), Err(second)) => {
                db.log_sync_warning(
                    "afterAnswerFailed",
                    &format!("after a failed blob answer: {}", second.message()),
                );
                Err(first)
            }
            (Err(first), Ok(())) => Err(first),
            (Ok(()), after) => after,
        }
    }

    /// Makes a pairing code for a new device to read (`spec/sync.md` section 9).
    ///
    /// # Errors
    ///
    /// `invalidValue` when the database does not sync, or cannot add a device now.
    pub fn start_pairing(
        &mut self,
        db: &mut Database,
        kind: CodeKind,
        now: u64,
    ) -> Result<(PairingId, PairingCode)> {
        self.usable()?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let (pairing, code, actions) = self
            .machine
            .start_pairing(&sync_id, kind, now, &OsRandom)
            .map_err(|e| send_error(&e))?;
        self.carry(db, actions, now)?;
        Ok((pairing, code))
    }

    /// The new device reads a pairing code: it makes its keys for the database and asks to
    /// join. Returns the pairing and the keys' fingerprint, which both apps show.
    ///
    /// # Errors
    ///
    /// `invalidValue` when this host already syncs a database or the code does not read.
    pub fn pair_with_code(
        &mut self,
        db: &mut Database,
        code: CodeInput<'_>,
        now: u64,
    ) -> Result<(PairingId, Fingerprint)> {
        self.usable()?;
        if self.sync_id.is_some() {
            return Err(invalid("the database already syncs"));
        }
        check_empty(db)?;
        // Pending until the join keeps them: seeds left by a process that dies before are
        // found and forgotten.
        let device = keys::make_pending(db, self.store.as_ref())?;
        let fingerprint = device.public_keys().fingerprint();
        let (pairing, _, actions) = match self.machine.pair_with_code(code, device, now, &OsRandom)
        {
            Ok(started) => started,
            Err(e) => {
                keys::forget(self.store.as_ref(), &fingerprint)?;
                return Err(send_error(&e));
            }
        };
        self.pairing_keys.insert(pairing, fingerprint);
        self.carry(db, actions, now)?;
        Ok((pairing, fingerprint))
    }

    /// The person confirmed the pairing, as [`PairingUpdate`] asked.
    ///
    /// # Errors
    ///
    /// `invalidValue` when the pairing cannot be confirmed now.
    pub fn confirm_pairing(
        &mut self,
        db: &mut Database,
        pairing: PairingId,
        now: u64,
    ) -> Result<()> {
        self.usable()?;
        let result = self.machine.confirm_pairing(pairing, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// Ends a pairing that is still going, on either side (`spec/sync.md` section 9.3). Keys
    /// made for it on the new device are forgotten. Returns the device the current device
    /// already added, if it confirmed before: it stays added, so the app may offer to remove it.
    ///
    /// # Errors
    ///
    /// `invalidValue` for a pairing that is not going.
    pub fn cancel_pairing(&mut self, pairing: PairingId) -> Result<Option<Fingerprint>> {
        self.usable()?;
        let added = self
            .machine
            .cancel_pairing(pairing)
            .map_err(|e| Error::new(ErrorKind::InvalidValue, e.name()))?;
        if let Some(keys) = self.pairing_keys.remove(&pairing) {
            keys::forget(self.store.as_ref(), &keys)?;
        }
        Ok(added)
    }

    /// The app read the status's notices: they are cleared (`spec/sync.md` section 15).
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn clear_notices(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        #[cfg(feature = "attachments")]
        self.transfers.clear_notices();
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        self.handle(db, Event::ClearNotices { sync_id }, now)
    }

    /// Removes the current devices `devices` (`spec/sync.md` section 7.7).
    ///
    /// # Errors
    ///
    /// `invalidValue` when a device is not current, or a reset or change of keys is under way.
    pub fn remove_devices(
        &mut self,
        db: &mut Database,
        devices: &[Fingerprint],
        now: u64,
    ) -> Result<()> {
        self.usable()?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self
            .machine
            .remove_devices(&sync_id, devices, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// This device leaves the database (`spec/sync.md` section 7.7), once what it wrote is sent.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::remove_devices`].
    pub fn leave(&mut self, db: &mut Database, now: u64) -> Result<()> {
        self.usable()?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self.machine.leave(&sync_id, now, &OsRandom);
        // The machine keeps a leave that failed for want of random bytes, and tries it again.
        if matches!(
            result,
            Ok(_)
                | Err(Failed {
                    error: SendError::Random(_),
                    ..
                })
        ) {
            self.state.leaving = true;
            record::keep_state(db, &self.state)?;
        }
        self.finish_step(db, result, now)
    }

    /// A reset with the recovery words (`spec/sync.md` section 7.8), keeping `keep`.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::remove_devices`]; also when `identity` is not the database's.
    pub fn reset(
        &mut self,
        db: &mut Database,
        identity: PrivateKeys,
        keep: &[Fingerprint],
        now: u64,
    ) -> Result<()> {
        self.usable()?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self.machine.reset(&sync_id, identity, keep, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// The identity's keys again, after [`HostUpdate::IdentityNeeded`].
    ///
    /// # Errors
    ///
    /// As [`SyncHost::reset`].
    pub fn send_reset(&mut self, db: &mut Database, identity: PrivateKeys, now: u64) -> Result<()> {
        self.usable()?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self.machine.send_reset(&sync_id, identity, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// Whether a step failed part way, so that every later call fails until the host is made
    /// again with [`SyncHost::resume`] (see [`SyncHost`]).
    #[must_use]
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// `storage` once a step failed part way (see [`SyncHost`]).
    pub(super) fn usable(&self) -> Result<()> {
        if self.broken {
            Err(Error::new(
                ErrorKind::Storage,
                "sync stopped after an error part way through a step: make the host again with SyncHost::resume",
            ))
        } else {
            Ok(())
        }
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
    fn finish_step<E>(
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
        let event = self.core_state(db)?;
        self.handle(db, event, now)
    }

    /// After each call: new keys made when the core writes under an id the keys do not own,
    /// own transactions handed, and the join's state let go once joined.
    pub(super) fn after(&mut self, db: &mut Database, now: u64) -> Result<()> {
        if self.sync_id.is_none() {
            return Ok(());
        }
        let joining = self.joining();
        if !joining && self.state.target.is_some() {
            self.state.target = None;
            self.state.added_by = None;
            self.state.added_before = None;
            record::keep_state(db, &self.state)?;
        }
        if joining {
            return Ok(());
        }
        self.forget_removed_keys()?;
        self.check_owned(db, now)?;
        #[cfg(feature = "attachments")]
        self.next_transfer(db, now)?;
        // Only a current device adds new keys; a removed one waits for a reset to keep it.
        let current = self
            .status()
            .is_some_and(|s| s.devices.iter().any(|d| d.this_device && d.current));
        if self.state.new_keys_needed.is_some() && self.previous.is_none() && current {
            self.replace_keys(db, now)?;
        }
        self.hand_own(db, now)
    }

    /// Forgets the seeds of this device's earlier keys once this device has left the
    /// database: until then a reset may keep a removed fingerprint and bring it back, and a
    /// copy on this machine may still find its keys by it (`spec/storage.md` section 15.1).
    /// Earlier keys the device list still shows current stay even then: a copy on this
    /// machine uses them. The current keys stay, for [`SyncHost::resume`];
    /// [`forget_device_keys`](super::forget_device_keys) forgets them when the database is
    /// deleted.
    fn forget_removed_keys(&mut self) -> Result<()> {
        if !self.state.leaving {
            return Ok(());
        }
        let Some(status) = self.status() else {
            return Ok(());
        };
        if !status.devices.iter().any(|d| d.this_device && !d.current) {
            return Ok(());
        }
        // Earlier keys the list still shows current are another copy's on this machine, which
        // shares the key store: they stay for it.
        let current: BTreeSet<Fingerprint> = status
            .devices
            .iter()
            .filter(|d| d.current)
            .map(|d| d.fingerprint)
            .collect();
        for (fingerprint, _) in &self.state.earlier_keys {
            if !current.contains(fingerprint) && self.forgotten.insert(*fingerprint) {
                keys::forget(self.store.as_ref(), fingerprint)?;
            }
        }
        Ok(())
    }

    /// Whether the database waits to be added after a pairing (or does not sync yet).
    fn joining(&self) -> bool {
        self.status().is_none_or(|s| s.state == State::Joining)
    }

    /// Whether the core writes under an id the device's current keys own: one the machine
    /// seals under (`spec/sync.md` section 7.9).
    fn owns_core_id(&self, db: &Database) -> bool {
        self.sync_id
            .and_then(|sync_id| self.machine.database(&sync_id))
            .is_some_and(|sync| sync.device_ids().contains(&db.device_id()))
    }

    /// When the core writes under an id the keys do not own (a copy or a restore, or a cut-off
    /// or late rule that set this device's writes aside), tells the machine, before anything
    /// is handed: it asks for new keys, and seals and reports nothing until they come. While
    /// a change of keys is under way the machine seals nothing either, and is told once it
    /// ends.
    fn check_owned(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        if self.joining()
            || self.owns_core_id(db)
            || self.state.new_keys_needed.is_some()
            || self.previous.is_some()
        {
            return Ok(());
        }
        self.handle(db, Event::IdNotOwned { sync_id }, now)
    }

    /// New device keys (`spec/sync.md` section 7.9), after the machine asked for them. In one
    /// SQLite transaction the file takes the keys' fingerprints, the entry and grants that add
    /// them, the state, and the id they derive, with the transactions the device never sent
    /// moved under it (`spec/storage.md` section 15.1). When that fails, the new keys are
    /// forgotten and the host is broken: the machine already holds them. While the machine
    /// cannot take new keys yet, they are made again at a later call.
    fn replace_keys(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let (Some(sync_id), Some(old)) = (self.sync_id, self.keys) else {
            return Ok(());
        };
        let owned: Vec<DeviceId> = self
            .machine
            .database(&sync_id)
            .map(|sync| sync.device_ids().to_vec())
            .unwrap_or_default();
        // The take's own offset (`spec/storage.md` section 15.1), drawn before anything
        // changes: without random bytes no keys are made and nothing is taken.
        let offset = take_offset()?;
        let device = keys::make_pending(db, self.store.as_ref())?;
        let new = device.public_keys().fingerprint();
        let actions = match self.machine.replace_keys(&sync_id, device, now, &OsRandom) {
            Ok(actions) => actions,
            Err(Failed { actions, error }) => {
                keys::forget_pending(db, self.store.as_ref())?;
                self.carry(db, actions, now)?;
                return match error {
                    // Not now (a reset or a change under way, not current): a later call.
                    SendError::Refused(_) => Ok(()),
                    SendError::Random(_) => Err(no_random()),
                };
            }
        };
        let id = device_id(&sync_id, &new);
        let from = self.unsent(db, &owned)?;
        let mut kept = Kept::default();
        let rest: Vec<Action> = actions
            .into_iter()
            .filter_map(|action| kept.take(action))
            .collect();
        let mut state = self.state.clone();
        state.new_keys_needed = None;
        if let Some((entries, grants, paired_adds)) = kept.outbox.take() {
            state.outbox_entries = entries;
            state.outbox_grants = grants;
            state.paired_adds = paired_adds;
        }
        let encoded = state.encode();
        let mut changes = vec![
            SyncChange::Meta(SyncMeta::PreviousKeys, Some(&old)),
            SyncChange::Meta(SyncMeta::Keys, Some(&new)),
            SyncChange::Meta(SyncMeta::PendingKeys, None),
            SyncChange::Meta(SyncMeta::State, Some(&encoded)),
            SyncChange::TakeDeviceId {
                id,
                from: &from,
                offset,
            },
        ];
        let entries = kept.entries()?;
        changes.extend(entries.iter().map(|(hash, number, kind, signer, entry)| {
            SyncChange::Entry {
                hash: *hash,
                number: *number,
                kind: *kind,
                signer: *signer,
                entry,
            }
        }));
        changes.extend(kept.grants.iter().map(|grant| SyncChange::Grant(grant)));
        if let Err(error) = db.write_sync(&changes) {
            // The machine holds the new keys; the file does not: resume from the file.
            self.broken = true;
            #[cfg(feature = "attachments")]
            cairndb_core::attachments::set_reachable(db, None);
            // The write's error is the one the app hears; a failure to forget is logged, and the
            // keys stay pending in the file, to be forgotten at the next resume.
            if let Err(also) = keys::forget(self.store.as_ref(), &new) {
                db.log_sync_warning(
                    "keysNotForgotten",
                    &format!("new device keys were not forgotten: {}", also.message()),
                );
            }
            return Err(error);
        }
        self.state = state;
        self.previous = Some(old);
        self.keys = Some(new);
        for (moved, kept_last) in from {
            self.handed.insert(moved, kept_last);
        }
        self.handed.insert(id, 0);
        self.carry(db, rest, now)
    }

    /// The own ids whose transactions were never sent, each with the last write number that
    /// stays under it: every own id the keys do not own (`owned`, or an id under which the
    /// device sealed) entirely, and the current id above what it sealed. Writes the original
    /// made under its id before a copy stay: the original sends them. So do the transactions
    /// of every id the core left for another copy (`spec/storage.md` section 4.5).
    fn unsent(&self, db: &Database, owned: &[DeviceId]) -> Result<Vec<(DeviceId, u64)>> {
        let core = db.device_id();
        let left = db.left_device_ids()?;
        let mut from = Vec::new();
        for id in db.own_device_ids()? {
            if left.contains(&id) {
                continue;
            }
            let sealed = self.chains.get(&id).map(|chain| chain.last_write);
            if !owned.contains(&id) && sealed.is_none() {
                from.push((id, 0));
            } else if id == core {
                from.push((id, sealed.unwrap_or(0)));
            }
        }
        Ok(from)
    }

    /// Hands the machine the transactions of the core's current id it has not handed yet, a
    /// part at a time: only while the current keys own that id and no new keys are awaited,
    /// so that nothing is sealed under an id another copy also uses (`spec/sync.md` section
    /// 7.9).
    pub(super) fn hand_own(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        if self.joining() || !self.owns_core_id(db) || self.state.new_keys_needed.is_some() {
            return Ok(());
        }
        let core = db.device_id();
        let generation = self.generation;
        let held = db.version_vector()?;
        let mut vector: BTreeMap<DeviceId, u64> = held.keys().map(|id| (*id, u64::MAX)).collect();
        vector.insert(core, self.handed.get(&core).copied().unwrap_or(0));
        let mut after = None;
        loop {
            let page = db.entries_page(&vector, after, 1 << 20)?;
            if !page.entries.is_empty() {
                let transactions = page
                    .entries
                    .into_iter()
                    .map(crate::Entry::into_bytes)
                    .collect();
                self.handle(
                    db,
                    Event::Transactions {
                        sync_id,
                        transactions,
                    },
                    now,
                )?;
                // A refused claim made the machine again: it is handed from the file anew.
                if self.generation != generation {
                    return Ok(());
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        if let Some(&last) = held.get(&core) {
            self.handed.insert(core, last);
        }
        Ok(())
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
        check_empty(db)?;
        // Keys made for other pairings of this device are not needed: forgotten while the file
        // still names them as pending, so that none is left if the process dies.
        for (_, other) in std::mem::take(&mut self.pairing_keys) {
            keys::forget(self.store.as_ref(), &other)?;
        }
        self.state = SyncState {
            created: true,
            target: Some(target.clone()),
            added_by: *added_by,
            added_before: *added_before,
            ..SyncState::default()
        };
        record::start(
            db,
            &record::Start {
                sync_id,
                identity,
                origin: &self.origin,
                keys: &fingerprint,
                state: &self.state,
                device_id: Some(device_id(sync_id, &fingerprint)),
            },
        )?;
        self.tell_core(db)?;
        self.sync_id = Some(*sync_id);
        self.keys = Some(fingerprint);
        self.give_core_state(db, now)
    }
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
fn check_empty(db: &Database) -> Result<()> {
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

pub(super) fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}

fn send_error<E>(error: &SendError<E>) -> Error {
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
fn over_tls(origin: &str) -> bool {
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
