//! What the set-aside transactions of each device hold, told so that a person can judge whether
//! they want them back (`spec/sync.md` section 7.11).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;
use sha2::{Digest, Sha256};

use super::entry::decode;
use crate::database::Database;
use crate::error::Result;
use crate::platform::DeviceId;
use crate::storage::kind;

/// What sync's rules set aside of one device id's work, and how much of it stays out when the
/// person starts over ([`Database::start_over`](crate::Database::start_over)).
///
/// **Unstable**: for the sync host. It may change or go in any version, without notice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SetAsideWork {
    /// How many transactions are set aside.
    pub transactions: u64,
    /// How many records they insert, change or delete.
    pub records: u64,
    /// How many of those records they delete.
    pub deleted: u64,
    /// The clock readings of the first and the last write, in milliseconds since the Unix epoch,
    /// as the device that made them had them: a device can lie about its clock.
    pub first: i64,
    /// See `first`.
    pub last: i64,
    /// How many of the transactions stay out.
    pub stays_out: u64,
    /// How many of those stay out only because they build on others that stay out.
    pub dependent: u64,
    /// How many of those that stay out by themselves are under an earlier id of this device, which
    /// may have made them itself: the file cannot tell its own from a copy's.
    pub maybe_own: u64,
    /// Names the transactions, and which of them stay out: other ones have another digest.
    pub digest: [u8; 32],
}

impl Database {
    /// What is set aside, by device id, but for what stayed out when the person started over
    /// before.
    pub(crate) fn set_aside_work(&self) -> Result<BTreeMap<DeviceId, SetAsideWork>> {
        let mut devices = self
            .conn
            .prepare("SELECT DISTINCT dev FROM cairn_quarantine WHERE reason != 'startedOver'")?;
        let devices = devices
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        let mut all = BTreeMap::new();
        for dev in devices {
            let (id, work) = self.set_aside_work_of(dev)?;
            all.insert(id, work);
        }
        Ok(all)
    }

    fn set_aside_work_of(&self, dev: i64) -> Result<(DeviceId, SetAsideWork)> {
        let mut id = DeviceId::default();
        let mut work = SetAsideWork {
            first: i64::MAX,
            last: i64::MIN,
            ..SetAsideWork::default()
        };
        let mut digest = Sha256::new();
        let mut records = BTreeSet::new();
        let mut deleted = BTreeSet::new();
        let mut read = self.conn.prepare_cached(
            "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND reason != 'startedOver'
             ORDER BY first",
        )?;
        let mut rows = read.query([dev])?;
        while let Some(row) = rows.next()? {
            let received = decode(row.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?)?;
            id = received.device;
            digest.update(received.digest);
            work.transactions += 1;
            for write in received.writes {
                work.first = work.first.min(write.wall);
                work.last = work.last.max(write.wall);
                let record = (write.collection, write.key);
                if kind::is_delete(write.kind) {
                    deleted.insert(record.clone());
                }
                records.insert(record);
            }
        }
        work.records = records.len() as u64;
        work.deleted = deleted.len() as u64;
        work.digest = digest.finalize().into();
        Ok((id, work))
    }

    /// Counts into `works` what is still set aside of each.
    pub(crate) fn count_stays_out(
        &self,
        works: &mut BTreeMap<DeviceId, SetAsideWork>,
    ) -> Result<()> {
        let mut left = self.conn.prepare_cached(
            "SELECT q.first, q.reason = 'dependent', q.reason = 'removed' AND d.own = 1
             FROM cairn_quarantine q JOIN cairn_devices d ON d.dev = q.dev
             WHERE d.id = ?1 AND q.reason != 'startedOver' ORDER BY q.first",
        )?;
        for (id, work) in works {
            let mut digest = Sha256::new();
            digest.update(work.digest);
            let mut rows = left.query(params![id.as_slice()])?;
            while let Some(row) = rows.next()? {
                work.stays_out += 1;
                work.dependent += u64::from(row.get::<_, bool>(1)?);
                work.maybe_own += u64::from(row.get::<_, bool>(2)?);
                digest.update(row.get::<_, i64>(0)?.to_be_bytes());
            }
            work.digest = digest.finalize().into();
        }
        Ok(())
    }

    /// The last write under `id` that this device surely made itself: that of the last batch it
    /// sealed, as far as this file knows; 0 for an id that is not its own. Who made a later one the
    /// file cannot tell. It was a copy of this device's files, or this device itself before its
    /// file was put back from a backup.
    pub(crate) fn last_made_here(&self, id: &DeviceId) -> Result<u64> {
        let last: i64 = self.conn.query_row(
            "SELECT coalesce(max(b.last), 0)
             FROM cairn_devices d JOIN cairn_batches b ON b.dev = d.dev
             WHERE d.id = ?1 AND d.own = 1 AND b.number <= d.claimed
               AND (d.dropped = 0 OR b.number < d.dropped)",
            [id.as_slice()],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(last).unwrap_or(0))
    }
}
