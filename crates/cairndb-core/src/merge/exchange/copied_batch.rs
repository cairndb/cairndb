//! A batch under an own device id that another copy of the whole machine sent: how much of it this
//! device holds too, since both had it before the machine was copied (`spec/sync.md` section 7.9).

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use super::Entry;
use super::entry::decode;
use crate::database::Database;
use crate::error::Result;
use crate::platform::DeviceId;

impl Database {
    /// Compares `transactions`, those of a batch of the own id `id` that this device did not make,
    /// with what the log holds under it, in order, up to the first that differs. The ones held
    /// here too are sent: the database keeps that others hold them, so they do not move when it
    /// takes another id. Returns whether the log holds them all.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn compare_batch(&mut self, id: &DeviceId, transactions: &[Entry]) -> Result<bool> {
        let row: Option<(i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT d.dev, max(d.brought, coalesce((SELECT max(b.last) FROM cairn_batches b
                                                        WHERE b.dev = d.dev), 0))
                 FROM cairn_devices d WHERE d.id = ?1 AND d.own = 1",
            )?
            .query_row([id.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((dev, sent)) = row else {
            return Ok(false);
        };
        let mut last = sent;
        let mut holds_all = true;
        for transaction in transactions {
            let Ok(received) = decode(transaction.as_bytes()) else {
                holds_all = false;
                break;
            };
            let is_held = received.device == *id
                && received.first <= last + 1
                && self.holds_as_is(dev, received.first, &received.digest)?;
            if !is_held {
                holds_all = false;
                break;
            }
            last = last.max(received.last);
        }
        if last > sent {
            self.conn.execute(
                "UPDATE cairn_devices SET brought = ?1 WHERE dev = ?2",
                params![last, dev],
            )?;
        }
        Ok(holds_all)
    }

    pub(super) fn holds_as_is(&self, dev: i64, first: i64, digest: &[u8; 32]) -> Result<bool> {
        let held: Option<Vec<u8>> = self
            .conn
            .prepare_cached("SELECT digest FROM cairn_transactions WHERE dev = ?1 AND first = ?2")?
            .query_row([dev, first], |r| r.get(0))
            .optional()?;
        Ok(held.is_some_and(|held| held == digest))
    }

    /// For each own id, the last write that others are known to hold though the file may not hold
    /// the batch that carried it: from a snapshot, or from [`Database::compare_batch`].
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    pub fn brought_writes(&self) -> Result<BTreeMap<DeviceId, u64>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, brought FROM cairn_devices WHERE own = 1 AND brought > 0",
        )?;
        let rows = statement.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get(1)?)))?;
        let mut brought = BTreeMap::new();
        for row in rows {
            let (id, last): (Vec<u8>, i64) = row?;
            brought.insert(
                super::set_aside::device_id(&id)?,
                u64::try_from(last).unwrap_or(0),
            );
        }
        Ok(brought)
    }
}
