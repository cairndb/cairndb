//! What sync keeps in the database file across a restart (`spec/storage.md` section 15.1):
//! its tables and its rows of `cairn_meta`, written as sync asks and read back whole when it
//! resumes, and this device's own device ids.
//!
//! The core does not read what sync keeps: it stores the bytes and the columns sync gives, so
//! that they live and are backed up with the log they describe.
//!
//! **Unstable**, as the other calls for sync are.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use super::meta::{meta, set_meta, to_u64, write_number_to_i64};
use super::{Database, SqlTransaction};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::exchange::Partly;
use crate::platform::DeviceId;

/// `cairn_sent.stored` of a batch that was never sent, or that the relay said it did not take. A
/// file made before this was kept has 0: the relay may have it.
const NOT_STORED: i64 = 2;

/// Refuses `changes` with more than one take.
fn check_one_take(changes: &[SyncChange<'_>]) -> Result<()> {
    let is_take = |change: &&SyncChange<'_>| matches!(change, SyncChange::TakeDeviceId { .. });
    if changes.iter().filter(is_take).count() > 1 {
        return err(ErrorKind::InvalidValue, "one id taken in one call");
    }
    Ok(())
}

/// A row of `cairn_meta` that sync keeps (`spec/storage.md` section 15.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncMeta {
    /// `syncId`: the database's sync id.
    SyncId,
    /// `identity`: the identity's fingerprint.
    Identity,
    /// `syncTarget`: the relay's origin, or the store, the app gave.
    Target,
    /// `syncState`: the small parts of sync's state, in their encoding.
    State,
    /// `reportSequence`: this device's last report sequence, as 8 big-endian bytes.
    ReportSequence,
    /// `syncKeys`: the fingerprint of this device's keys for the database, by which the
    /// platform's key store finds them.
    Keys,
    /// `syncPreviousKeys`: the fingerprint of this device's old keys while a change of keys
    /// waits (`spec/sync.md` section 7.9).
    PreviousKeys,
    /// `syncPendingKeys`: the fingerprint of keys the host is making, kept before their seeds
    /// go in the key store, so that seeds a failed or interrupted step leaves there are found
    /// and forgotten.
    PendingKeys,
    /// `syncPaddingMinimum`: the `paddingMinimum` the sync host was last made with, as 8
    /// big-endian bytes: content prepared later is padded at least that much.
    PaddingMinimum,
    /// `syncAttachmentStore`: `none` when attachment content stays on the device that put it
    /// (the sync option `attachmentStore`); no row when it goes where the database syncs.
    AttachmentStore,
}

impl SyncMeta {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::SyncId => "syncId",
            Self::Identity => "identity",
            Self::Target => "syncTarget",
            Self::State => "syncState",
            Self::ReportSequence => "reportSequence",
            Self::Keys => "syncKeys",
            Self::PreviousKeys => "syncPreviousKeys",
            Self::PendingKeys => "syncPendingKeys",
            Self::PaddingMinimum => "syncPaddingMinimum",
            Self::AttachmentStore => "syncAttachmentStore",
        }
    }
}

/// A batch held, as `cairn_batches` keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncBatch {
    /// The device id that made it.
    pub device: DeviceId,
    /// Its number.
    pub number: u64,
    /// The write number of its first write.
    pub first: u64,
    /// The write number of its last write.
    pub last: u64,
    /// The hash of the batch before it.
    pub previous: [u8; 32],
    /// Its hash.
    pub hash: [u8; 32],
    /// Whether its transactions were quarantined for a cut-off.
    pub quarantined: bool,
}

/// One of this device's own sealed batches the relay has not stored yet, as `cairn_sent`
/// keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncSent {
    /// The device id it is under.
    pub device: DeviceId,
    /// Its number.
    pub number: u64,
    /// The sealed bytes, sent the same every time.
    pub sealed: Vec<u8>,
    /// How many transactions it holds.
    pub transactions: u64,
    /// Whether the relay may have stored it ([`SyncChange::MayBeStored`]).
    pub may_be_stored: bool,
}

/// A change to what sync keeps. Each [`Database::write_sync`] call makes its changes in one
/// SQLite transaction.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum SyncChange<'a> {
    /// Sets a row of `cairn_meta`, or removes it with `None`.
    Meta(SyncMeta, Option<&'a [u8]>),
    /// Keeps a device list entry, by its hash, with its number, kind and signer.
    Entry {
        /// The entry's hash.
        hash: [u8; 32],
        /// Its number.
        number: u64,
        /// Its kind.
        kind: u64,
        /// The signer's fingerprint.
        signer: [u8; 32],
        /// The signed entry.
        entry: &'a [u8],
    },
    /// Forgets device list entries, by hash.
    ForgetEntries(&'a [[u8; 32]]),
    /// Keeps a grant, by the SHA-256 of its bytes.
    Grant(&'a [u8]),
    /// Keeps a batch, replacing the row of the same device id and number.
    Batch(&'a SyncBatch),
    /// Forgets the batches of a device id from a number on, which the relay will never take. Of an
    /// own id, what they held is unsent again, so the next take moves it.
    ForgetBatches {
        /// The device id.
        device: DeviceId,
        /// The first number forgotten.
        from: u64,
    },
    /// Keeps a batch as possible proof, replacing the one kept under the same id and number.
    Proof {
        /// The device id.
        device: DeviceId,
        /// The batch number.
        number: u64,
        /// The batch, as received.
        batch: &'a [u8],
    },
    /// Keeps an own sealed batch until the relay stores it.
    Sent(&'a SyncSent),
    /// Whether the relay may have stored this own batch: it does once it was sent, until the
    /// relay says that it did not take it.
    MayBeStored {
        /// The device id.
        device: DeviceId,
        /// The batch number.
        number: u64,
        /// Whether it may.
        may_be_stored: bool,
    },
    /// The relay stored this own batch: its row goes.
    Stored {
        /// The device id.
        device: DeviceId,
        /// The batch number.
        number: u64,
    },
    /// Forgets the own sealed batches of a device id from a number on.
    ForgetSent {
        /// The device id.
        device: DeviceId,
        /// The first number forgotten.
        from: u64,
    },
    /// Keeps a device's latest report, replacing the one kept before.
    Report {
        /// The device's fingerprint.
        fingerprint: [u8; 32],
        /// The report.
        report: &'a [u8],
    },
    /// Keeps these snapshot headers, by id, in place of all those kept before.
    Snapshots(&'a [([u8; 16], Vec<u8>)]),
    /// This device writes under `id` from now on (`spec/storage.md` section 15.1, "Taking a
    /// device id"), and the transactions it never sent move under it: for each own id of
    /// `from`, those above the write number given, in the log's order, numbered from 1. The
    /// old ids' writes up to those numbers stay in the log, and nothing is written under them
    /// again. The moved writes' write ids change: a write id kept from one of them names it no
    /// more. Refused (`invalidValue`) when a number given is below the last write of a batch
    /// kept for that id: what was sealed stays. Nothing changes when `id` is already the
    /// device's and `from` is empty.
    TakeDeviceId {
        /// The new id.
        id: DeviceId,
        /// The own ids whose unsent transactions move, each with the last write number that
        /// stays under it. Those that sync's rules set aside move too, unless they depend on
        /// a transaction that stays set aside; those go to ids of their own.
        from: &'a [(DeviceId, u64)],
        /// This take's own random offset, in `1..2^39`, which the caller MUST draw from a
        /// secure random source for each take and never reuse (`spec/storage.md` section 15.1):
        /// the record of each id that moves goes to its value plus 2^40 plus this, a target
        /// another take shares only by a 1 in 2^39 chance. Refused (`invalidValue`) out of that
        /// range when anything moves; unused when nothing does.
        offset: u64,
    },
}

/// Everything sync kept, read back to resume.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyncRecord {
    /// The rows of `cairn_meta` sync keeps, those present.
    pub meta: Vec<(SyncMeta, Vec<u8>)>,
    /// The device list entries, parents first (in order of their numbers).
    pub entries: Vec<Vec<u8>>,
    /// The grants.
    pub grants: Vec<Vec<u8>>,
    /// The batches held, own ones included.
    pub batches: Vec<SyncBatch>,
    /// The own sealed batches the relay has not stored.
    pub sent: Vec<SyncSent>,
    /// The latest report of each device.
    pub reports: Vec<Vec<u8>>,
    /// The snapshot headers.
    pub snapshots: Vec<Vec<u8>>,
}

impl SyncRecord {
    /// The row `name` of `cairn_meta`, if kept.
    #[must_use]
    pub fn meta(&self, name: SyncMeta) -> Option<&[u8]> {
        self.meta
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_slice())
    }
}

pub(super) const ALL_META: [SyncMeta; 10] = [
    SyncMeta::SyncId,
    SyncMeta::Identity,
    SyncMeta::Target,
    SyncMeta::State,
    SyncMeta::ReportSequence,
    SyncMeta::Keys,
    SyncMeta::PreviousKeys,
    SyncMeta::PendingKeys,
    SyncMeta::PaddingMinimum,
    SyncMeta::AttachmentStore,
];

impl Database {
    /// Makes `changes` to what sync keeps, in one SQLite transaction: all or none.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails, or a change names a number beyond 63 bits;
    /// `invalidValue` when [`SyncChange::TakeDeviceId`] names an id the log already knows, or
    /// moves from an id that is not this device's own.
    pub fn write_sync(&mut self, changes: &[SyncChange<'_>]) -> Result<()> {
        // A take that could not put records back finishes that first.
        self.settle_take()?;
        // A take checks and moves the records of the ids it moves from first; when the rest
        // does not reach the file, they go back (`spec/storage.md` section 15.1).
        let plan = match changes.iter().find_map(|change| match change {
            SyncChange::TakeDeviceId { id, from, offset } => Some((*id, *from, *offset)),
            _ => None,
        }) {
            Some((id, from, offset)) => self.prepare_take(id, from, offset)?,
            None => None,
        };
        let written = match &plan {
            Some(plan) => self.write_sync_with_take(changes, plan).map(Some),
            None => self.write_sync_in(changes).map(|()| None),
        };
        let taken = match written {
            Ok(taken) => taken,
            Err(error) => {
                if let Some(plan) = &plan
                    && !matches!(self.back_out_take(&plan.moved), Ok(true))
                {
                    // The mark stays, and the next opening puts them back. Until then this
                    // instance writes and claims nothing, rather than leave an id whose record
                    // only stands ahead because of the take.
                    self.take_unsettled = true;
                }
                return Err(error);
            }
        };
        if let Some(taken) = taken {
            self.device = taken.device;
            self.device_row = taken.dev;
            self.held = taken.held;
            // What came back from the quarantine shows again.
            let touched = std::mem::take(&mut self.live.pending);
            self.notify_live(&touched);
        }
        Ok(())
    }

    /// Reads back everything sync kept.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails or a row is not in its form.
    pub fn read_sync(&self) -> Result<SyncRecord> {
        // A batch whose claim did not settle must not be sent: the record outside the file
        // may not have moved for it.
        self.refuse_pending_claims()?;
        let mut record = SyncRecord::default();
        for name in ALL_META {
            match meta(&self.conn, name.name())? {
                None => {}
                Some(rusqlite::types::Value::Blob(bytes)) => record.meta.push((name, bytes)),
                Some(_) => {
                    return err(
                        ErrorKind::Storage,
                        format!("`{}` is not bytes", name.name()),
                    );
                }
            }
        }
        record.entries =
            self.column_list("SELECT entry FROM cairn_device_list ORDER BY number, hash")?;
        record.grants = self.column_list("SELECT grant FROM cairn_grants ORDER BY hash")?;
        record.reports =
            self.column_list("SELECT latest FROM cairn_reports ORDER BY fingerprint")?;
        let mut statement = self.conn.prepare(
            "SELECT d.id, b.number, b.first, b.last, b.previous, b.hash, b.quarantined
             FROM cairn_batches b JOIN cairn_devices d ON d.dev = b.dev ORDER BY d.id, b.number",
        )?;
        let rows = statement.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Vec<u8>>(4)?,
                r.get::<_, Vec<u8>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            let (device, number, first, last, previous, hash, quarantined) = row?;
            record.batches.push(SyncBatch {
                device: fixed(device)?,
                number: to_u64(number)?,
                first: to_u64(first)?,
                last: to_u64(last)?,
                previous: fixed(previous)?,
                hash: fixed(hash)?,
                quarantined: quarantined != 0,
            });
        }
        let mut statement = self.conn.prepare(
            "SELECT d.id, s.number, s.sealed, s.transactions, s.stored FROM cairn_sent s
             JOIN cairn_devices d ON d.dev = s.dev WHERE s.stored <> 1 ORDER BY d.id, s.number",
        )?;
        let rows = statement.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (device, number, sealed, transactions, stored) = row?;
            record.sent.push(SyncSent {
                device: fixed(device)?,
                number: to_u64(number)?,
                sealed,
                transactions: to_u64(transactions)?,
                may_be_stored: stored != NOT_STORED,
            });
        }
        let mut statement = self
            .conn
            .prepare("SELECT header FROM cairn_snapshots ORDER BY id")?;
        record.snapshots = statement
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(record)
    }

    /// This device's own device ids: every id it writes or wrote under (`cairn_devices.own`),
    /// in increasing order of their bytes.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn own_device_ids(&self) -> Result<Vec<DeviceId>> {
        let mut ids = self
            .column_list("SELECT id FROM cairn_devices WHERE own = 1 AND local = 0")?
            .into_iter()
            .map(fixed)
            .collect::<Result<Vec<DeviceId>>>()?;
        ids.sort_unstable();
        Ok(ids)
    }

    /// The own ids this device left because another copy of the database may also use them
    /// (`spec/storage.md` section 4.5): their transactions are that copy's to send or move.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn left_device_ids(&self) -> Result<Vec<DeviceId>> {
        self.column_list("SELECT id FROM cairn_devices WHERE own = 1 AND capped = 1 ORDER BY id")?
            .into_iter()
            .map(fixed)
            .collect()
    }

    /// The ids of [`Database::left_device_ids`], each with how many of its transactions are in no
    /// batch this file knows: as far as it knows, no other device has them.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn left_unsent(&self) -> Result<Vec<(DeviceId, u64)>> {
        let known: BTreeMap<DeviceId, u64> = self.saw_caps()?.into_iter().collect();
        let mut left = Vec::new();
        for id in self.left_device_ids()? {
            let unsent = match known.get(&id) {
                Some(known) => self.transactions_above(&id, *known)?,
                None => 0,
            };
            left.push((id, unsent));
        }
        Ok(left)
    }

    /// How many transactions of `id` the log holds with writes above `number`.
    fn transactions_above(&self, id: &DeviceId, number: u64) -> Result<u64> {
        let count = self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM cairn_transactions
                 WHERE dev = (SELECT dev FROM cairn_devices WHERE id = ?1) AND first > ?2",
            )?
            .query_row(params![id, write_number_to_i64(number)?], |r| r.get(0))?;
        to_u64(count)
    }

    /// The own ids no other copy uses, each with the last write of a batch this device sealed
    /// under it, or that others are known to hold ([`Database::brought_writes`]), 0 without one:
    /// the writes above it are in no batch, so no other device has them. An id is left out while the file does not hold the last batch claimed under it, as
    /// when the relay's are fetched again (`spec/sync.md` section 8.4): what was sealed is not
    /// known then. Batches dropped ([`SyncChange::ForgetBatches`]) do not count as claimed.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn sealed_own_ids(&self) -> Result<Vec<(DeviceId, u64)>> {
        let rows = self
            .conn
            .prepare_cached(
                "SELECT d.id, max(d.brought,
                                  coalesce((SELECT b.last FROM cairn_batches b WHERE b.dev = d.dev
                                            ORDER BY b.number DESC LIMIT 1), 0))
                 FROM cairn_devices d
                 WHERE d.own = 1 AND d.local = 0 AND d.capped = 0 AND d.pending = 0
                   AND CASE d.dropped WHEN 0 THEN d.claimed ELSE d.dropped - 1 END
                       <= coalesce((SELECT max(b.number) FROM cairn_batches b
                                    WHERE b.dev = d.dev), 0)",
            )?
            .query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, last)| Ok((fixed(id)?, super::meta::to_u64(last)?)))
            .collect()
    }

    /// Whether this device made batch `number` of its own id `id`: it claimed that number, and did
    /// not drop the batch. The file need not hold it any more ([`Database::sealed_own_ids`]).
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn made_batch(&self, id: &DeviceId, number: u64) -> Result<bool> {
        let made: Option<i64> = self
            .conn
            .prepare_cached(
                "SELECT CASE dropped WHEN 0 THEN claimed ELSE min(claimed, dropped - 1) END
                 FROM cairn_devices WHERE id = ?1 AND own = 1",
            )?
            .query_row([id.as_slice()], |r| r.get(0))
            .optional()?;
        Ok(number <= to_u64(made.unwrap_or(0))?)
    }

    /// Whether an earlier own id, whose batches this device sealed, holds transactions that are
    /// in none: in the log, or set aside. No key seals under that id any more, so they need new
    /// keys, which move them ([`SyncChange::TakeDeviceId`]). Not those of an id left for another
    /// copy.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn has_unsent_under_earlier_id(&self) -> Result<bool> {
        for (id, sealed) in self.sealed_own_ids()? {
            if id == self.device {
                continue;
            }
            let (dev, held, claimed): (i64, i64, i64) = self
                .conn
                .prepare_cached("SELECT dev, held, claimed FROM cairn_devices WHERE id = ?1")?
                .query_row([id.to_vec()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            let sealed = write_number_to_i64(sealed)?;
            // Those that stay set aside with what they depend on have an id under which nothing
            // was sealed: new keys would not free them.
            if held > sealed || claimed > 0 && self.has_unsent_set_aside(dev, sealed)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What this device's reports tell the others of what the core holds (`spec/sync.md`
    /// section 8.1): how many transactions it has quarantined that may come back, and the device ids whose transactions it refuses with `writeIdReused`.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn quarantine_counts(&self) -> Result<(u64, Vec<DeviceId>)> {
        let all: i64 = self.conn.query_row(
            "SELECT count(*) FROM cairn_quarantine WHERE reason != 'startedOver'",
            [],
            |r| r.get(0),
        )?;
        let refused = self
            .column_list("SELECT id FROM cairn_devices WHERE refused = 1 ORDER BY id")?
            .into_iter()
            .map(fixed)
            .collect::<Result<Vec<DeviceId>>>()?;
        Ok((to_u64(all)?, refused))
    }

    /// For each device id with transactions quarantined for a cut-off or as
    /// dependent (`spec/storage.md` section 5.7), the lowest write number among them: a
    /// transaction that saw it depends on one set aside. One that only waits for another is
    /// left out, as it goes in once that one comes.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn set_aside_from(&self) -> Result<BTreeMap<DeviceId, u64>> {
        let mut read = self.conn.prepare_cached(
            "SELECT d.id, min(q.first) FROM cairn_quarantine q JOIN cairn_devices d ON d.dev = q.dev
             WHERE q.reason IN ('removed', 'dependent') GROUP BY q.dev",
        )?;
        let mut rows = read.query([])?;
        let mut from = BTreeMap::new();
        while let Some(row) = rows.next()? {
            from.insert(fixed(row.get(0)?)?, to_u64(row.get(1)?)?);
        }
        Ok(from)
    }

    /// Writes this device's next transactions under `id` from now on: as
    /// [`SyncChange::TakeDeviceId`] with nothing moved, alone.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// As [`Database::write_sync`].
    pub fn take_device_id(&mut self, id: DeviceId) -> Result<()> {
        self.write_sync(&[SyncChange::TakeDeviceId {
            id,
            from: &[],
            offset: 0,
        }])
    }

    /// The SQLite transaction of [`Database::write_sync`] without a take.
    fn write_sync_in(&self, changes: &[SyncChange<'_>]) -> Result<()> {
        check_one_take(changes)?;
        let tx = SqlTransaction::begin(&self.conn)?;
        for change in changes {
            self.write_sync_change(change)?;
        }
        tx.commit()
    }

    /// The SQLite transaction of [`Database::write_sync`] with the take `plan` prepared: all of
    /// the take is in it, what it takes back from the quarantine too.
    fn write_sync_with_take(
        &mut self,
        changes: &[SyncChange<'_>],
        plan: &super::take_id::TakePlan,
    ) -> Result<super::take_id::Taken> {
        check_one_take(changes)?;
        self.in_received_transaction(Partly::Undone, |db, touched| {
            let taken = db.take_id_in(plan, touched)?;
            for change in changes {
                db.write_sync_change(change)?;
            }
            Ok(taken)
        })
    }

    pub(super) fn write_sync_change(&self, change: &SyncChange<'_>) -> Result<()> {
        let conn = &self.conn;
        match change {
            SyncChange::Meta(name, Some(value)) => set_meta(conn, name.name(), value)?,
            SyncChange::Meta(name, None) => {
                conn.execute("DELETE FROM cairn_meta WHERE name = ?1", [name.name()])?;
            }
            SyncChange::Entry {
                hash,
                number,
                kind,
                signer,
                entry,
            } => {
                conn.execute(
                    "INSERT OR REPLACE INTO cairn_device_list (hash, number, kind, signer, entry)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        hash.as_slice(),
                        write_number_to_i64(*number)?,
                        write_number_to_i64(*kind)?,
                        signer.as_slice(),
                        entry
                    ],
                )?;
            }
            SyncChange::ForgetEntries(hashes) => {
                for hash in *hashes {
                    conn.execute(
                        "DELETE FROM cairn_device_list WHERE hash = ?1",
                        [hash.as_slice()],
                    )?;
                }
            }
            SyncChange::Grant(grant) => {
                use sha2::Digest;
                let hash = sha2::Sha256::digest(grant);
                conn.execute(
                    "INSERT OR IGNORE INTO cairn_grants (hash, grant) VALUES (?1, ?2)",
                    params![hash.as_slice(), grant],
                )?;
            }
            SyncChange::Batch(_)
            | SyncChange::ForgetBatches { .. }
            | SyncChange::Proof { .. }
            | SyncChange::Sent(_)
            | SyncChange::Stored { .. }
            | SyncChange::MayBeStored { .. }
            | SyncChange::ForgetSent { .. } => self.write_batch_change(change)?,
            SyncChange::Report {
                fingerprint,
                report,
            } => {
                conn.execute(
                    "INSERT INTO cairn_reports (fingerprint, latest) VALUES (?1, ?2)
                     ON CONFLICT (fingerprint) DO UPDATE SET latest = excluded.latest",
                    params![fingerprint.as_slice(), report],
                )?;
            }
            SyncChange::TakeDeviceId { .. } => {}
            SyncChange::Snapshots(headers) => {
                conn.execute("DELETE FROM cairn_snapshots", [])?;
                for (id, header) in *headers {
                    conn.execute(
                        "INSERT OR REPLACE INTO cairn_snapshots (id, header) VALUES (?1, ?2)",
                        params![id.as_slice(), header],
                    )?;
                }
            }
        }
        Ok(())
    }

    /// The changes to the batch tables: `cairn_batches`, `cairn_batch_proofs`, `cairn_sent`.
    fn write_batch_change(&self, change: &SyncChange<'_>) -> Result<()> {
        let conn = &self.conn;
        match change {
            SyncChange::Batch(batch) => {
                let dev = self.dev_of(&batch.device)?;
                conn.execute(
                    "INSERT OR REPLACE INTO cairn_batches
                       (dev, number, first, last, previous, hash, quarantined)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        dev,
                        write_number_to_i64(batch.number)?,
                        write_number_to_i64(batch.first)?,
                        write_number_to_i64(batch.last)?,
                        batch.previous.as_slice(),
                        batch.hash.as_slice(),
                        i64::from(batch.quarantined)
                    ],
                )?;
            }
            SyncChange::ForgetBatches { device, from } => {
                let dev = self.dev_of(device)?;
                conn.execute(
                    "DELETE FROM cairn_batches WHERE dev = ?1 AND number >= ?2",
                    params![dev, write_number_to_i64(*from)?],
                )?;
                // The claims stand in the record outside the file, so they stay counted.
                conn.execute(
                    "UPDATE cairn_devices SET dropped =
                       CASE dropped WHEN 0 THEN ?2 ELSE min(dropped, ?2) END
                     WHERE dev = ?1 AND own = 1",
                    params![dev, write_number_to_i64(*from)?],
                )?;
            }
            SyncChange::Proof {
                device,
                number,
                batch,
            } => {
                let dev = self.dev_of(device)?;
                conn.execute(
                    "INSERT OR REPLACE INTO cairn_batch_proofs (dev, number, batch) VALUES (?1, ?2, ?3)",
                    params![dev, write_number_to_i64(*number)?, batch],
                )?;
            }
            SyncChange::Sent(sent) => {
                let dev = self.dev_of(&sent.device)?;
                conn.execute(
                    "INSERT OR REPLACE INTO cairn_sent (dev, number, sealed, transactions, stored)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        dev,
                        write_number_to_i64(sent.number)?,
                        sent.sealed,
                        write_number_to_i64(sent.transactions)?,
                        if sent.may_be_stored { 0 } else { NOT_STORED }
                    ],
                )?;
            }
            SyncChange::MayBeStored {
                device,
                number,
                may_be_stored,
            } => {
                let dev = self.dev_of(device)?;
                conn.execute(
                    "UPDATE cairn_sent SET stored = ?3 WHERE dev = ?1 AND number = ?2",
                    params![
                        dev,
                        write_number_to_i64(*number)?,
                        if *may_be_stored { 0 } else { NOT_STORED }
                    ],
                )?;
            }
            SyncChange::Stored { device, number } => {
                let dev = self.dev_of(device)?;
                conn.execute(
                    "DELETE FROM cairn_sent WHERE dev = ?1 AND number = ?2",
                    params![dev, write_number_to_i64(*number)?],
                )?;
            }
            SyncChange::ForgetSent { device, from } => {
                let dev = self.dev_of(device)?;
                conn.execute(
                    "DELETE FROM cairn_sent WHERE dev = ?1 AND number >= ?2",
                    params![dev, write_number_to_i64(*from)?],
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The `dev` of device id `id`, added as another device's if the log does not know it.
    fn dev_of(&self, id: &DeviceId) -> Result<i64> {
        self.conn.execute(
            "INSERT OR IGNORE INTO cairn_devices (id, held) VALUES (?1, 0)",
            [id.to_vec()],
        )?;
        Ok(self.conn.query_row(
            "SELECT dev FROM cairn_devices WHERE id = ?1",
            [id.to_vec()],
            |r| r.get(0),
        )?)
    }

    fn column_list(&self, sql: &str) -> Result<Vec<Vec<u8>>> {
        let mut statement = self.conn.prepare(sql)?;
        Ok(statement
            .query_map([], |r| r.get::<_, Vec<u8>>(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

/// `bytes` as an array of `N`, or `storage` when another length is kept.
pub(super) fn fixed<const N: usize>(bytes: Vec<u8>) -> Result<[u8; N]> {
    bytes.try_into().map_err(|_| {
        Error::new(
            ErrorKind::Storage,
            "a sync row holds bytes of the wrong length",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_platform::TestPlatform;
    use crate::{Location, Schema};

    fn open() -> Database {
        open_as(7)
    }

    fn open_as(seed: u64) -> Database {
        let schema = Schema::from_json(&serde_json::json!({
            "version": 1,
            "collections": { "items": { "primaryKey": "id", "fields": { "id": { "type": "string" } } } }
        }))
        .unwrap();
        Database::open(
            Location::Memory,
            "t",
            &[schema],
            Box::new(TestPlatform::new(1, seed)),
        )
        .unwrap()
    }

    #[test]
    fn what_sync_writes_is_read_back() {
        let mut db = open();
        let own = db.device_id();
        let other = [5; 16];
        let batch = SyncBatch {
            device: other,
            number: 2,
            first: 3,
            last: 4,
            previous: [1; 32],
            hash: [2; 32],
            quarantined: true,
        };
        let sent = SyncSent {
            device: own,
            number: 1,
            sealed: vec![9, 9],
            transactions: 2,
            may_be_stored: true,
        };
        db.write_sync(&[
            SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16])),
            SyncChange::Entry {
                hash: [7; 32],
                number: 2,
                kind: 2,
                signer: [8; 32],
                entry: b"second",
            },
            SyncChange::Entry {
                hash: [9; 32],
                number: 1,
                kind: 1,
                signer: [8; 32],
                entry: b"first",
            },
            SyncChange::Grant(b"grant"),
            SyncChange::Grant(b"grant"),
            SyncChange::Batch(&batch),
            SyncChange::Sent(&sent),
            SyncChange::Report {
                fingerprint: [4; 32],
                report: b"old",
            },
            SyncChange::Report {
                fingerprint: [4; 32],
                report: b"new",
            },
            SyncChange::Snapshots(&[([1; 16], b"header".to_vec())]),
        ])
        .unwrap();
        let record = db.read_sync().unwrap();
        assert_eq!(record.meta(SyncMeta::SyncId), Some(&[3; 16][..]));
        assert_eq!(record.entries, [b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(record.grants, [b"grant".to_vec()]);
        assert_eq!(record.batches, [batch]);
        assert_eq!(record.sent, [sent]);
        assert_eq!(record.reports, [b"new".to_vec()]);
        assert_eq!(record.snapshots, [b"header".to_vec()]);
        // The other device's id is not this device's.
        assert_eq!(db.own_device_ids().unwrap(), [own]);

        db.write_sync(&[
            SyncChange::Meta(SyncMeta::SyncId, None),
            SyncChange::ForgetEntries(&[[7; 32]]),
            SyncChange::Stored {
                device: own,
                number: 1,
            },
            SyncChange::ForgetBatches {
                device: other,
                from: 2,
            },
            SyncChange::Snapshots(&[]),
        ])
        .unwrap();
        let record = db.read_sync().unwrap();
        assert_eq!(record.meta(SyncMeta::SyncId), None);
        assert_eq!(record.entries, [b"first".to_vec()]);
        assert!(record.batches.is_empty() && record.sent.is_empty() && record.snapshots.is_empty());
    }

    #[test]
    fn a_taken_device_id_is_written_under_and_kept_as_own() {
        let mut db = open();
        let first = db.device_id();
        let id = [0xab; 16];
        db.take_device_id(id).unwrap();
        assert_eq!(db.device_id(), id);
        db.write(|tx| {
            tx.insert(
                "items",
                &std::collections::BTreeMap::from([("id".to_owned(), crate::Value::from("a"))]),
            )
            .map(|_| ())
        })
        .unwrap();
        assert_eq!(db.version_vector().unwrap().get(&id), Some(&1));
        let mut own = vec![first, id];
        own.sort_unstable();
        assert_eq!(db.own_device_ids().unwrap(), own);
        // Again: nothing changes. The first id: refused, its numbers may be used.
        db.take_device_id(id).unwrap();
        let refused = db.take_device_id(first).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    }

    fn insert(db: &mut Database, keys: &[&str]) {
        db.write(|tx| {
            for key in keys {
                tx.insert(
                    "items",
                    &std::collections::BTreeMap::from([(
                        "id".to_owned(),
                        crate::Value::from(*key),
                    )]),
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    fn keys(db: &Database) -> Vec<bool> {
        ["a", "b", "c", "d", "e"]
            .iter()
            .map(|key| db.get("items", key).unwrap().is_some())
            .collect()
    }

    #[test]
    fn a_taken_id_moves_the_unsent_transactions_of_the_ids_given() {
        let mut db = open();
        let first = db.device_id();
        // Under the first id: a (sent, say), then b and c, in one transaction, never sent.
        insert(&mut db, &["a"]);
        insert(&mut db, &["b", "c"]);
        // Under an id no keys own: d.
        let orphan = [0x0d; 16];
        db.take_device_id(orphan).unwrap();
        insert(&mut db, &["d"]);
        let new = [0xab; 16];
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: new,
            from: &[(first, 1), (orphan, 0)],
            offset: 7,
        }])
        .unwrap();
        assert_eq!(db.device_id(), new);
        let vector = db.version_vector().unwrap();
        assert_eq!(vector.get(&first), Some(&1));
        assert_eq!(vector.get(&orphan), None);
        assert_eq!(vector.get(&new), Some(&3));
        db.check_derived_tables().unwrap();
        // The moved transactions read as new ones of the new id, which saw the write that
        // stays; a device that takes the log in holds the same records.
        let mut other = open_as(8);
        let report = other
            .apply(
                &db.entries_since(&std::collections::BTreeMap::new())
                    .unwrap(),
            )
            .unwrap();
        assert_eq!((report.applied, report.held_back), (3, 0));
        assert_eq!(keys(&other), keys(&db));
        assert_eq!(keys(&db), [true, true, true, true, false]);
        // Writes go on under the new id.
        insert(&mut db, &["e"]);
        assert_eq!(db.version_vector().unwrap().get(&new), Some(&4));
        // An id that is not this device's own moves nothing.
        let foreign = other.device_id();
        let refused = db
            .write_sync(&[SyncChange::TakeDeviceId {
                id: [0xcd; 16],
                from: &[(foreign, 0)],
                offset: 7,
            }])
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidValue);
        assert_eq!(db.device_id(), new);
    }

    /// The relay refused the second batch of an id for good after the device took another: what
    /// was in it is unsent again, so the next take moves it.
    #[test]
    fn what_a_dropped_batch_held_moves_from_an_earlier_id() {
        let mut db = open();
        let first = db.device_id();
        for number in 1..=2 {
            insert(&mut db, &[["a", "b"][usize::try_from(number).unwrap() - 1]]);
            let batch = SyncBatch {
                device: first,
                number,
                first: number,
                last: number,
                previous: [0; 32],
                hash: [1; 32],
                quarantined: false,
            };
            let batch = [SyncChange::Batch(&batch)];
            assert!(db.claim_batch(first, number, &batch).unwrap());
        }
        let take = |db: &mut Database, new: u8| {
            let from = db.sealed_own_ids().unwrap();
            db.write_sync(&[SyncChange::TakeDeviceId {
                id: [new; 16],
                from: &from,
                offset: 7,
            }])
            .unwrap();
            db.version_vector().unwrap()
        };
        assert_eq!(take(&mut db, 0xaa).get(&first), Some(&2));
        db.write_sync(&[SyncChange::ForgetBatches {
            device: first,
            from: 2,
        }])
        .unwrap();
        assert!(db.sealed_own_ids().unwrap().contains(&(first, 1)));
        let vector = take(&mut db, 0xbb);
        assert_eq!((vector[&first], vector[&[0xbb; 16]]), (1, 1));
        // Every batch of an id dropped: all of it is unsent.
        db.write_sync(&[SyncChange::ForgetBatches {
            device: first,
            from: 1,
        }])
        .unwrap();
        assert!(db.sealed_own_ids().unwrap().contains(&(first, 0)));
        db.check_derived_tables().unwrap();
    }

    /// The file does not hold the last batch claimed under an earlier id, as when the relay's
    /// are fetched again: what was sealed there is not known, so nothing of it moves.
    #[test]
    fn an_id_whose_last_claimed_batch_is_missing_is_left_out() {
        let mut db = open();
        let first = db.device_id();
        insert(&mut db, &["a"]);
        let mut batch = SyncBatch {
            device: first,
            number: 1,
            first: 1,
            last: 1,
            previous: [0; 32],
            hash: [1; 32],
            quarantined: false,
        };
        let change = [SyncChange::Batch(&batch)];
        assert!(db.claim_batch(first, 1, &change).unwrap());
        assert_eq!(db.sealed_own_ids().unwrap(), [(first, 1)]);
        insert(&mut db, &["b"]);
        assert!(db.claim_batch(first, 2, &[]).unwrap());
        assert_eq!(db.sealed_own_ids().unwrap(), []);
        (batch.number, batch.first, batch.last) = (2, 2, 2);
        db.write_sync(&[SyncChange::Batch(&batch)]).unwrap();
        assert_eq!(db.sealed_own_ids().unwrap(), [(first, 2)]);
    }

    /// A batch claimed is this device's own, also when the file does not hold it, but not once it
    /// was dropped, nor under an id that is not its own.
    #[test]
    fn a_device_knows_the_batches_it_made() {
        let mut db = open();
        let id = db.device_id();
        let made = |db: &Database| [1, 2, 3].map(|n| db.made_batch(&id, n).unwrap());
        assert_eq!(made(&db), [false; 3]);
        assert!(db.claim_batch(id, 1, &[]).unwrap());
        assert!(db.claim_batch(id, 2, &[]).unwrap());
        assert_eq!(made(&db), [true, true, false]);
        assert!(!db.made_batch(&[7; 16], 1).unwrap());
        let from = 2;
        db.write_sync(&[SyncChange::ForgetBatches { device: id, from }])
            .unwrap();
        assert_eq!(made(&db), [true, false, false]);
    }

    #[test]
    fn transactions_of_a_sealed_batch_do_not_move() {
        let mut db = open();
        let first = db.device_id();
        insert(&mut db, &["a"]);
        insert(&mut db, &["b"]);
        db.write_sync(&[SyncChange::Batch(&SyncBatch {
            device: first,
            number: 1,
            first: 1,
            last: 2,
            previous: [0; 32],
            hash: [1; 32],
            quarantined: false,
        })])
        .unwrap();
        // Write 2 was sealed: whoever holds batch 1 holds it, under this id.
        let refused = db
            .write_sync(&[SyncChange::TakeDeviceId {
                id: [0xab; 16],
                from: &[(first, 1)],
                offset: 7,
            }])
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidValue);
        assert_eq!(db.device_id(), first);
        assert_eq!(db.version_vector().unwrap().get(&first), Some(&2));
        // Above what was sealed, they move.
        insert(&mut db, &["c"]);
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: [0xab; 16],
            from: &[(first, 2)],
            offset: 7,
        }])
        .unwrap();
        assert_eq!(db.version_vector().unwrap().get(&[0xab; 16]), Some(&1));
    }
}
