//! Comparing a snapshot's content with the log, without taking it in: it holds writes that another
//! copy of the whole machine sent under this device's id, and some of them this device may hold too
//! (`spec/sync.md` section 7.9).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use rusqlite::{OptionalExtension, params};

use super::super::entry::decode;
use super::super::invalid;
use super::{MAX_ENTRY_BYTES, MAX_HEADER_BYTES, SnapshotLoad, at_end, encoding, read_item};
use crate::database::Database;
use crate::error::{Error, ErrorKind, Result};
use crate::platform::DeviceId;

/// How far the content and the log agree under one own id.
struct Compared {
    dev: i64,
    /// The last write that others were known to hold.
    sent: i64,
    /// The last write that both hold.
    last: i64,
    holds_all: bool,
}

impl Database {
    /// Checks a snapshot's content and compares what it holds of the own ids `own` with the log, in
    /// order, up to the first transaction that differs. The ones held here too are sent, as with
    /// [`Database::compare_batch`]. Gives for each id the content's last write, and whether the log
    /// holds all the content's transactions of it. Nothing of the content is taken in.
    ///
    /// Its form, its frontier, and that its transactions are exactly those up to it are checked, and
    /// that it holds no other transaction where the log has one that others hold.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// As [`Database::load_snapshot`]; then nothing is kept.
    pub fn compare_snapshot(
        &mut self,
        input: &mut dyn Read,
        options: &SnapshotLoad,
        own: &BTreeSet<DeviceId>,
    ) -> Result<BTreeMap<DeviceId, (u64, bool)>> {
        let header =
            read_item(input, MAX_HEADER_BYTES)?.ok_or_else(|| encoding("the snapshot is empty"))?;
        let header = self.read_snapshot_header(&header)?;
        let ids = options.ids.as_ref();
        if ids.is_some_and(|ids| !ids.iter().eq(header.frontier.keys())) {
            return Err(invalid(
                "the snapshot's frontier names other device ids than its signed header",
            ));
        }
        let mut compared = BTreeMap::new();
        for id in own {
            compared.insert(*id, self.sent_under(id)?);
        }
        let mut passed: BTreeMap<DeviceId, u64> = BTreeMap::new();
        for _ in 0..header.transactions {
            let bytes = read_item(input, MAX_ENTRY_BYTES)?
                .ok_or_else(|| encoding("the snapshot ends before its last transaction"))?;
            let received = decode(&bytes)?;
            let saw: BTreeMap<DeviceId, i64> = received.saw.iter().copied().collect();
            header.covers(
                received.device,
                received.last,
                &saw,
                received.schema,
                &received.hash,
            )?;
            let at = |id: &DeviceId| passed.get(id).copied().unwrap_or(0);
            if u64::try_from(received.first).ok() != at(&received.device).checked_add(1)
                || saw.iter().any(|(id, n)| at(id) < n.unsigned_abs())
            {
                return Err(invalid("a transaction of the snapshot is out of order"));
            }
            passed.insert(received.device, received.last.unsigned_abs());
            let (device, first, last) = (&received.device, received.first, received.last);
            match compared.get_mut(device) {
                Some(own) if first > own.sent => {
                    own.holds_all =
                        own.holds_all && self.holds_as_is(own.dev, first, &received.digest)?;
                    if own.holds_all {
                        own.last = last;
                    }
                }
                _ => self.refuse_another(device, first, &received.digest)?,
            }
        }
        if !at_end(input)? {
            return Err(encoding("bytes after the snapshot's last transaction"));
        }
        if passed != header.frontier {
            return Err(invalid(
                "the snapshot's transactions do not reach its frontier",
            ));
        }
        for own in compared.values().filter(|own| own.last > own.sent) {
            self.conn.execute(
                "UPDATE cairn_devices SET brought = ?1 WHERE dev = ?2",
                params![own.last, own.dev],
            )?;
        }
        let result = compared.into_iter().map(|(id, own)| {
            let last = header.frontier.get(&id).copied().unwrap_or(0);
            (id, (last, own.holds_all))
        });
        Ok(result.collect())
    }

    /// What others are known to hold under the own id `id`.
    fn sent_under(&self, id: &DeviceId) -> Result<Compared> {
        let row: Option<(i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT d.dev, max(d.brought, coalesce((SELECT max(b.last) FROM cairn_batches b
                                                        LEFT JOIN cairn_sent s
                                                        ON s.dev = b.dev AND s.number = b.number
                                                        WHERE b.dev = d.dev AND s.dev IS NULL), 0))
                 FROM cairn_devices d WHERE d.id = ?1 AND d.own = 1",
            )?
            .query_row([id.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (dev, sent) = row.ok_or_else(|| invalid("not an id of this device"))?;
        Ok(Compared {
            dev,
            sent,
            last: sent,
            holds_all: true,
        })
    }

    /// Refuses a content with another transaction than the log's at the same write id.
    fn refuse_another(&self, device: &DeviceId, first: i64, digest: &[u8; 32]) -> Result<()> {
        let held: Option<Vec<u8>> = self
            .conn
            .prepare_cached(
                "SELECT t.digest FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev
                 WHERE d.id = ?1 AND t.first = ?2",
            )?
            .query_row(params![device.as_slice(), first], |r| r.get(0))
            .optional()?;
        if held.is_some_and(|held| held != digest) {
            return Err(Error::new(
                ErrorKind::WriteIdReused,
                "the snapshot gives another transaction at write ids that this device holds",
            ));
        }
        Ok(())
    }
}
