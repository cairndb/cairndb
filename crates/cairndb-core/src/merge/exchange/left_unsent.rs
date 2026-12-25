//! The transactions of an id left to another copy of the files that no batch holds, once this
//! device removed the keys of that id (`spec/sync.md` section 7.9): whether they may go on under
//! this device's new id, or whether that copy may have moved or sent them.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use super::entry::{Received, decode, encode_as, encode_transaction};
use super::set_aside::LASTING_REASONS;
use crate::database::Database;
use crate::error::Result;
use crate::platform::DeviceId;

/// What becomes of the transactions of an id left to another copy ([`Database::judge_left`]).
///
/// **Unstable**: for the sync host. It may change or go in any version, without notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LeftUnsent {
    /// There are none, or all are here under another id: nothing is to do.
    None,
    /// Nobody else holds them, as far as this device can know: those after this write number
    /// move with the next [`SyncChange::TakeDeviceId`](crate::SyncChange::TakeDeviceId).
    Move(u64),
    /// Another copy may hold some of them under another id: they stay, and count nowhere.
    Stay,
}

/// What a transaction wrote, and when, without the id and the numbers a move changes.
fn content(received: &Received) -> Vec<u8> {
    encode_as(received, &[0; 16], 1, &BTreeMap::new())
}

/// Where else the log holds a transaction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Elsewhere {
    No,
    Yes,
    /// Another transaction wrote the same record at the same clock reading.
    Perhaps,
}

impl Database {
    /// Judges the transactions of `id`, an id left to another copy of the files
    /// ([`Database::left_device_ids`]) whose keys this device removed, that are in no batch this
    /// file knows. `added` are the ids of the devices that the removed keys added since the copy
    /// was made: each may be the other copy under new keys. One that sent a write as late as the
    /// last of these transactions would have sent these before it, so it does not hold them.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite or the record of write numbers fails.
    pub fn judge_left(&self, id: &DeviceId, added: &[DeviceId]) -> Result<LeftUnsent> {
        let row: Option<(i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT d.dev, max(d.brought, coalesce((SELECT max(b.last) FROM cairn_batches b
                                                        WHERE b.dev = d.dev), 0))
                 FROM cairn_devices d WHERE d.id = ?1 AND d.own = 1 AND d.capped = 1",
            )?
            .query_row([id.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((dev, after)) = row else {
            return Ok(LeftUnsent::None);
        };
        let Some(unsent) = self.unsent_of(dev, after)? else {
            return Ok(LeftUnsent::Stay);
        };
        let mut elsewhere = Vec::new();
        for received in &unsent {
            elsewhere.push(self.is_elsewhere(dev, received)?);
        }
        if elsewhere.iter().all(|at| *at == Elsewhere::Yes) {
            return Ok(LeftUnsent::None);
        }
        let last = unsent.iter().flat_map(|received| &received.writes);
        let last = last.map(|write| (write.wall, write.count)).max();
        if elsewhere.iter().any(|at| *at != Elsewhere::No)
            || self.is_taken_elsewhere(id, dev)?
            || !self.all_wrote_since(added, last.unwrap_or_default())?
        {
            return Ok(LeftUnsent::Stay);
        }
        Ok(LeftUnsent::Move(u64::try_from(after).unwrap_or(0)))
    }

    /// The transactions of the device row `dev` after its write `after`, in the log or set aside;
    /// `None` when a schema move set one aside, which keeps those of its id where they are.
    fn unsent_of(&self, dev: i64, after: i64) -> Result<Option<Vec<Received>>> {
        let mut unsent = Vec::new();
        let mut set_aside = self.conn.prepare_cached(
            "SELECT reason, body FROM cairn_quarantine WHERE dev = ?1 AND first > ?2",
        )?;
        let rows = set_aside.query_map(params![dev, after], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (reason, body) = row?;
            if LASTING_REASONS.contains(&reason.as_str()) {
                return Ok(None);
            }
            unsent.push(decode(&body)?);
        }
        let in_log: Vec<i64> = self
            .conn
            .prepare_cached("SELECT txn FROM cairn_transactions WHERE dev = ?1 AND first > ?2")?
            .query_map(params![dev, after], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for txn in in_log {
            unsent.push(decode(&encode_transaction(&self.conn, txn)?)?);
        }
        Ok(Some(unsent))
    }

    /// Whether the log holds `received`, of the device row `dev`, under another id too: a move
    /// keeps the clock readings and the changes.
    fn is_elsewhere(&self, dev: i64, received: &Received) -> Result<Elsewhere> {
        let Some(write) = received.writes.first() else {
            return Ok(Elsewhere::No);
        };
        let same_time: Vec<i64> = self
            .conn
            .prepare_cached(
                "SELECT txn FROM cairn_writes
                 WHERE collection = ?1 AND key = ?2 AND wall = ?3 AND count = ?4 AND dev != ?5",
            )?
            .query_map(
                params![write.collection, write.key, write.wall, write.count, dev],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        for txn in &same_time {
            let other = decode(&encode_transaction(&self.conn, *txn)?)?;
            if content(&other) == content(received) {
                return Ok(Elsewhere::Yes);
            }
        }
        Ok(if same_time.is_empty() {
            Elsewhere::No
        } else {
            Elsewhere::Perhaps
        })
    }

    /// Whether the log holds a write of each of `ids` made at the clock reading `at` or later.
    fn all_wrote_since(&self, ids: &[DeviceId], at: (i64, i64)) -> Result<bool> {
        for id in ids {
            let has_written: bool = self
                .conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM cairn_writes
                                    WHERE dev = (SELECT dev FROM cairn_devices WHERE id = ?1)
                                      AND (wall, count) >= (?2, ?3))",
                )?
                .query_row(params![id.as_slice(), at.0, at.1], |r| r.get(0))?;
            if !has_written {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
