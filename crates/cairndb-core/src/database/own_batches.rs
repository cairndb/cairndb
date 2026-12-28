//! This device's own batches as the log still holds them, for a relay that lost them
//! (`spec/sync.md` section 7.5, "A relay that lost data").

use rusqlite::params;

use super::Database;
use super::meta::{to_u64, write_number_to_i64};
use super::sync_record::{SyncBatch, fixed};
use crate::Entry;
use crate::error::Result;
use crate::merge::exchange::encode_transaction;
use crate::platform::DeviceId;

impl Database {
    /// The batches of `id` from number `from` up to `to`, in order and with no hole, each with the
    /// transactions of the log that lie within its writes. It stops before they come to more than
    /// `max_bytes` of encodings, but gives one batch at least. None if batch `from` is not known.
    ///
    /// The log may hold less than a batch had: whoever uses it compares the batch's hash.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails or a row does not read.
    pub fn batches_from_log(
        &self,
        id: &DeviceId,
        (from, to): (u64, u64),
        max_bytes: usize,
    ) -> Result<Vec<(SyncBatch, Vec<Entry>)>> {
        let mut rows = self.conn.prepare_cached(
            "SELECT b.number, b.first, b.last, b.previous, b.hash, b.quarantined
             FROM cairn_batches b JOIN cairn_devices d ON d.dev = b.dev
             WHERE d.id = ?1 AND b.number BETWEEN ?2 AND ?3 ORDER BY b.number",
        )?;
        let mut within = self.conn.prepare_cached(
            "SELECT t.txn FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev
             WHERE d.id = ?1 AND t.first BETWEEN ?2 AND ?3 ORDER BY t.first",
        )?;
        let range = params![
            id.as_slice(),
            write_number_to_i64(from)?,
            write_number_to_i64(to)?
        ];
        let mut rows = rows.query(range)?;
        let mut batches: Vec<(SyncBatch, Vec<Entry>)> = Vec::new();
        let mut total = 0_usize;
        let mut next = from;
        while let Some(row) = rows.next()? {
            let (first, last): (i64, i64) = (row.get(1)?, row.get(2)?);
            let batch = SyncBatch {
                device: *id,
                number: to_u64(row.get(0)?)?,
                first: to_u64(first)?,
                last: to_u64(last)?,
                previous: fixed(row.get(3)?)?,
                hash: fixed(row.get(4)?)?,
                quarantined: row.get::<_, i64>(5)? != 0,
            };
            if batch.number != next {
                break;
            }
            let mut entries = Vec::new();
            let mut numbers = within.query(params![id.as_slice(), first, last])?;
            while let Some(row) = numbers.next()? {
                let bytes = encode_transaction(&self.conn, row.get(0)?)?;
                total = total.saturating_add(bytes.len());
                if total > max_bytes && !batches.is_empty() {
                    return Ok(batches);
                }
                entries.push(Entry::from_bytes(bytes));
            }
            batches.push((batch, entries));
            next += 1;
        }
        Ok(batches)
    }
}
