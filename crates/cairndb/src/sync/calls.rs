//! The app's calls on a [`SyncHost`]: sync started and stopped, what the connection and the
//! relay bring, the app's writes, pairing, removals and resets (`spec/sync.md` sections 7 and 9).

use cairndb_core::{Database, Error, ErrorKind, Result};
use cairndb_crypto::{OsRandom, PrivateKeys};
use cairndb_sync::device_list::{Fingerprint, SyncId};
use cairndb_sync::protocol::{AdmissionValue, CodeInput, CodeKind, Event, PairingCode, PairingId};

use super::host::{SyncHost, check_empty, invalid, send_error};
use super::keys;
use super::transport::BlobAnswer;

impl SyncHost {
    /// Starts sync: the host connects, and sends the transactions the database holds that it
    /// has not sent.
    ///
    /// # Errors
    ///
    /// `storage` when the database or the random source fails.
    pub fn start(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
        self.handle(db, Event::Connected, now)?;
        self.after(db, now)
    }

    /// The connection closed, failed, or could not be opened.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn closed(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
        self.handle(db, Event::Closed, now)?;
        self.after(db, now)
    }

    /// A message came from the relay.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn received(&mut self, db: &mut Database, message: &[u8], now: u64) -> Result<()> {
        let now = self.begin(now)?;
        self.handle(db, Event::Received(message), now)?;
        self.after(db, now)
    }

    /// The time [`SyncHost::wakes_at`] gave came.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn tick(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
        let handled = self.handle(db, Event::Timer, now);
        #[cfg(feature = "attachments")]
        if handled.is_err() {
            self.transfer_again(now);
        }
        handled?;
        self.after(db, now)
    }

    /// The app wrote to the database: the host hands its new transactions to sync.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn local_writes(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
        self.check_owned(db, now)?;
        self.hand_own(db, now)?;
        // The status counts an attachment just put, and its upload starts, at once.
        #[cfg(feature = "attachments")]
        {
            self.tell_uploads(db, now)?;
            self.next_transfer(db, now)?;
        }
        Ok(())
    }

    /// Ends the batching window at once (`flushSync`).
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn flush(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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
        let now = self.begin(now)?;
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

    /// The app's answer to [`HostUpdate::AdmissionNeeded`](super::HostUpdate::AdmissionNeeded)
    /// for the database `sync_id`: the relay's admission value, or `None` when it has none to give
    /// now. The host then asks again after `retryLater`. An answer that no longer fits, or for
    /// another database, changes nothing (`spec/sync.md` section 7.2).
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn give_admission(
        &mut self,
        db: &mut Database,
        sync_id: SyncId,
        admission: Option<Vec<u8>>,
        now: u64,
    ) -> Result<()> {
        let now = self.begin(now)?;
        let admission = admission.map(AdmissionValue::new);
        self.handle(db, Event::Admission { sync_id, admission }, now)?;
        self.after(db, now)
    }

    /// The app read the status's notices: they are cleared (`spec/sync.md` section 15).
    ///
    /// # Errors
    ///
    /// As [`SyncHost::start`].
    pub fn clear_notices(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
        #[cfg(feature = "attachments")]
        self.transfers.clear_notices();
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        self.handle(db, Event::ClearNotices { sync_id }, now)
    }

    /// Removes the current devices `devices` (`spec/sync.md` section 7.7). The removal is kept at
    /// once and made once this device is connected and holds what the relay has of them; until
    /// then [`Status::change`](cairndb_sync::protocol::Status::change) shows it and what it waits
    /// for. With `anyway` it does not wait for the last batches of `devices`, nor until this
    /// device has loaded the database: if no other device has the records, they are lost.
    ///
    /// # Errors
    ///
    /// `invalidValue` when a device is not current, or while a leave or a reset is pending;
    /// `deviceRemoved` when this device is removed.
    pub fn remove_devices(
        &mut self,
        db: &mut Database,
        devices: &[Fingerprint],
        anyway: bool,
        now: u64,
    ) -> Result<()> {
        let now = self.begin(now)?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self
            .machine
            .remove_devices(&sync_id, devices, anyway, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// This device leaves the database (`spec/sync.md` section 7.7), once what it wrote is sent,
    /// the files it put too, and another device has reported that it holds everything this one
    /// holds; with `anyway`, without that report and those files, and without its unsent writes once their number has not gone
    /// down for 2 minutes connected.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::remove_devices`].
    pub fn leave(&mut self, db: &mut Database, anyway: bool, now: u64) -> Result<()> {
        let now = self.begin(now)?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        #[cfg(feature = "attachments")]
        self.tell_uploads_now(db, now)?;
        let result = self.machine.leave(&sync_id, anyway, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// Gives up the removal, leave or reset that is pending, if it is not signed yet. Giving up a
    /// reset leaves a removal it took the place of pending: give that up in turn.
    ///
    /// # Errors
    ///
    /// `invalidValue` when none is pending or it is on its way to the relay.
    pub fn cancel_change(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let now = self.begin(now)?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self.machine.cancel_change(&sync_id, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// A reset with the recovery words (`spec/sync.md` section 7.8), keeping `keep`, all of them
    /// current devices, and this one; `anyway` as for a removal.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::remove_devices`]; `deviceRemoved` also when `keep` names a removed device,
    /// which has to be paired again; also when `identity` is not the database's.
    pub fn reset(
        &mut self,
        db: &mut Database,
        identity: PrivateKeys,
        keep: &[Fingerprint],
        anyway: bool,
        now: u64,
    ) -> Result<()> {
        let now = self.begin(now)?;
        let sync_id = self
            .sync_id
            .ok_or_else(|| invalid("the database does not sync"))?;
        let result = self
            .machine
            .reset(&sync_id, identity, keep, anyway, now, &OsRandom);
        self.finish_step(db, result, now)
    }

    /// The identity's keys again, after [`HostUpdate::IdentityNeeded`], for the reset or the
    /// recovery that waits for them.
    ///
    /// # Errors
    ///
    /// As [`SyncHost::reset`]; `invalidValue` also when nothing waits for them.
    pub fn send_reset(&mut self, db: &mut Database, identity: PrivateKeys, now: u64) -> Result<()> {
        let now = self.begin(now)?;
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
}
