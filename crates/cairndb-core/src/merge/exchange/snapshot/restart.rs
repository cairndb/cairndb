//! Starting again from a snapshot's content on a device that holds a log (`spec/storage.md`
//! section 5.9, "Starting again"). The content's transactions the device lacks are taken in,
//! and those it holds must be the same. Its own transactions above the frontier stay as they
//! are, with their id, numbers, clock readings and `saw`: they merge with the content's as
//! any writes made apart do. All of it runs in the load's one SQLite transaction.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::super::invalid;
use crate::database::{Database, write_number_to_i64};
use crate::error::{Error, ErrorKind, Result};
use crate::platform::DeviceId;

impl Database {
    /// For a transaction of the content (`device`'s, from write `first`, with `digest`) at
    /// the write ids of a transaction the quarantine holds: the same one is taken in and its
    /// row goes; another is refused (`writeIdReused`), and the whole load with it, so the row
    /// stays as the evidence (`spec/storage.md` section 5.9).
    pub(super) fn settle_quarantined(
        &self,
        device: &DeviceId,
        first: i64,
        digest: &[u8],
    ) -> Result<()> {
        let row: Option<(i64, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT q.dev, q.body FROM cairn_quarantine q JOIN cairn_devices d ON d.dev = q.dev
                 WHERE d.id = ?1 AND q.first = ?2",
                params![device.to_vec(), first],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((dev, body)) = row else {
            return Ok(());
        };
        if Sha256::digest(&body).as_slice() != digest {
            return Err(Error::new(
                ErrorKind::WriteIdReused,
                "the snapshot gives another transaction at the write ids of a quarantined one",
            ));
        }
        self.conn.execute(
            "DELETE FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
            params![dev, first],
        )?;
        Ok(())
    }

    /// After the content: a quarantined transaction of another device that the frontier
    /// covers is one the content did not give as it is, at its write ids (`writeIdReused`).
    pub(super) fn quarantine_given(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT d.id, min(q.first) FROM cairn_quarantine q
             JOIN cairn_devices d ON d.dev = q.dev WHERE d.own = 0 AND d.local = 0 GROUP BY d.id",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: Vec<u8> = row.get(0)?;
            let first: i64 = row.get(1)?;
            let covered = DeviceId::try_from(id.as_slice())
                .ok()
                .and_then(|id| frontier.get(&id))
                .is_some_and(|&at| u64::try_from(first).is_ok_and(|first| first <= at));
            if covered {
                return Err(Error::new(
                    ErrorKind::WriteIdReused,
                    "the snapshot does not give a quarantined transaction its frontier covers",
                ));
            }
        }
        Ok(())
    }

    /// Refuses, before the load's SQLite transaction, a content whose frontier names more
    /// writes under this device's own id than it made: another copy of it made them. What it
    /// lacks of an earlier own id is taken in: a backup put back lacks what the device wrote
    /// after it (`spec/storage.md` sections 4.5 and 5.5).
    pub(super) fn check_own_writes(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<()> {
        let Some(&at) = frontier.get(&self.device) else {
            return Ok(());
        };
        let held: i64 = self.conn.query_row(
            "SELECT held FROM cairn_devices WHERE dev = ?1",
            [self.device_row],
            |r| r.get(0),
        )?;
        if u64::try_from(held).unwrap_or(0) < at {
            return Err(invalid(
                "the snapshot's frontier is beyond what this device wrote under its own id",
            ));
        }
        Ok(())
    }

    /// After the content: keeps, for each own id the frontier names, that others hold its
    /// writes up to there. The content comes without the batches that carried them, and once
    /// the id is left, what new writes saw of it stops at what the others are known to hold
    /// (`spec/storage.md` section 4.5).
    pub(super) fn keep_brought(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<()> {
        let mut statement = self.conn.prepare(
            "UPDATE cairn_devices SET brought = max(brought, ?1) WHERE id = ?2 AND own = 1",
        )?;
        for (id, &at) in frontier {
            statement.execute(params![write_number_to_i64(at)?, id.as_slice()])?;
        }
        Ok(())
    }

    /// After the content: every id the frontier names holds at least its number there. Those
    /// held beyond it keep their writes.
    pub(super) fn check_frontier_reached(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<()> {
        let held = self.version_vector()?;
        if frontier
            .iter()
            .all(|(id, &at)| held.get(id).copied().unwrap_or(0) >= at)
        {
            return Ok(());
        }
        Err(invalid(
            "the snapshot's transactions do not reach its frontier",
        ))
    }
}
