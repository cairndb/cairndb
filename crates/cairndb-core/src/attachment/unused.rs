//! Content that left use (`spec/storage.md` section 15.2, "What the device keeps"): the
//! addresses in `cairn_unused`, and when their content is dropped and may be deleted from the
//! remote store (`spec/sync.md` section 7.10, "Deleting content").
//!
//! What is in use follows `cairn_attachments`: [`left_use`] runs whenever a record's rows there
//! change, inside the same SQLite transaction.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, params};

use super::content::{any_quarantined, corrupt, in_use, remove, syncs, to_u64};
use crate::database::{Database, SqlTransaction};
use crate::error::Result;

/// After a record's `cairn_attachments` rows changed: `gone` are the addresses its removed rows
/// named, `came` those its new rows name. An address of `gone` that no row names any more left
/// use: it goes into `cairn_unused`, and its content leaves the device store at once if the
/// remote store holds it, the database does not sync, or the record is in a local-only
/// collection. While a transaction is quarantined, only content the remote store holds leaves
/// at once: the quarantined writes, out of the log until they are taken back, may name the
/// rest, whose only copy it may be; the next open with no quarantine removes it then, when the
/// database does not sync. An address of `came` is in use again and leaves `cairn_unused`.
pub(crate) fn left_use(
    db: &Database,
    gone: &BTreeSet<[u8; 32]>,
    came: &BTreeSet<[u8; 32]>,
    local_only: bool,
) -> Result<()> {
    #[cfg(feature = "attachments")]
    for address in came {
        if db.content_state(address)?.is_none_or(|held| !held.whole()) {
            db.transfers.borrow_mut().named = true;
        }
    }
    for address in came {
        db.conn
            .prepare_cached("DELETE FROM cairn_unused WHERE address = ?1")?
            .execute([&address[..]])?;
    }
    let mut no_remote = None;
    let mut quarantined = None;
    for address in gone.difference(came) {
        if in_use(db, address)? {
            continue;
        }
        db.conn
            .prepare_cached("INSERT OR IGNORE INTO cairn_unused (address) VALUES (?1)")?
            .execute([&address[..]])?;
        let held: Option<(i64, bool)> = db
            .conn
            .prepare_cached("SELECT content, remote FROM cairn_contents WHERE address = ?1")?
            .query_row([&address[..]], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((content, remote)) = held else {
            continue;
        };
        let alone = match no_remote {
            Some(alone) => alone,
            None => *no_remote.insert(local_only || !syncs(db)?),
        };
        let held_back = alone
            && match quarantined {
                Some(quarantined) => quarantined,
                None => *quarantined.insert(any_quarantined(db)?),
            };
        if remote || (alone && !held_back) {
            remove(db, content)?;
        }
    }
    Ok(())
}

/// After a received transaction is in: each address its writes name that no row names goes
/// into `cairn_unused`. The device never held such content, so nothing leaves the store.
pub(crate) fn named_out_of_use(
    db: &Database,
    addresses: impl IntoIterator<Item = [u8; 32]>,
) -> Result<()> {
    for address in addresses.into_iter().collect::<BTreeSet<_>>() {
        if !in_use(db, &address)? {
            db.conn
                .prepare_cached("INSERT OR IGNORE INTO cairn_unused (address) VALUES (?1)")?
                .execute([&address[..]])?;
        }
    }
    Ok(())
}

impl Database {
    /// The addresses of `cairn_unused` whose content is dropped (`spec/sync.md` section 7.10,
    /// "Deleting content"), among at most `scan` rows after `after`, in the order of their
    /// addresses: no row of `cairn_attachments` names it, and every write this device holds of
    /// every record whose writes name it is at or below `stable`, the last write of each device
    /// id's highest stable batch. A record's writes under an id with no stable batch, the
    /// local-only id's among them, are never stable. Rows whose deletion was already asked under
    /// `keys` are skipped. None while a transaction is quarantined.
    ///
    /// Content only writes to local-only collections name was never sent, and those writes are
    /// never stable: a row of it goes here, with the content if a quarantine had held it back.
    ///
    /// Also gives the last address read when `scan` rows were read, so that the next call goes
    /// on after it; `None` once the table's end was reached.
    pub(crate) fn content_dropped(
        &self,
        stable: &BTreeMap<[u8; 16], u64>,
        keys: &[u8; 32],
        after: Option<&[u8; 32]>,
        scan: usize,
    ) -> Result<DroppedPage> {
        if any_quarantined(self)? {
            return Ok(DroppedPage::default());
        }
        let limit = i64::try_from(scan).unwrap_or(i64::MAX);
        let rows: Vec<(Vec<u8>, Option<Vec<u8>>)> = self
            .conn
            .prepare_cached(
                "SELECT address, asked FROM cairn_unused WHERE address > ?1
                 ORDER BY address LIMIT ?2",
            )?
            .query_map(params![after.map_or(&[][..], |a| &a[..]), limit], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut page = DroppedPage::default();
        if rows.len() >= scan
            && let Some((last, _)) = rows.last()
        {
            page.next = Some(to_address(last)?);
        }
        for (address, asked) in rows {
            let address = to_address(&address)?;
            if asked.as_deref() == Some(&keys[..]) {
                continue;
            }
            if in_use(self, &address)? {
                continue;
            }
            if self.only_local(&address)? {
                self.content_deleted(&address)?;
            } else if self.all_stable(&address, stable)? {
                page.found.push(address);
            }
        }
        Ok(page)
    }

    /// Whether writes to local-only collections name `address`, and no other write does.
    fn only_local(&self, address: &[u8; 32]) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT COUNT(*) > 0 AND COALESCE(MIN(dev = ?2), 0)
                 FROM cairn_attachment_changes WHERE address = ?1",
            )?
            .query_row(params![&address[..], self.local.dev], |r| r.get(0))?)
    }

    /// Whether every write of every record whose writes name `address` is at or below
    /// `stable` for its device id: for each record, the highest write number of each `dev`.
    fn all_stable(&self, address: &[u8; 32], stable: &BTreeMap<[u8; 16], u64>) -> Result<bool> {
        let mut statement = self.conn.prepare_cached(
            "SELECT d.id, MAX(w.number) FROM cairn_writes w JOIN cairn_devices d ON d.dev = w.dev
             WHERE (w.collection, w.key) IN (
               SELECT r.collection, r.key FROM cairn_attachment_changes a
               JOIN cairn_writes r ON r.dev = a.dev AND r.number = a.number
               WHERE a.address = ?1)
             GROUP BY w.dev",
        )?;
        let highest = statement
            .query_map([&address[..]], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, number) in highest {
            let id = <[u8; 16]>::try_from(id.as_slice())
                .map_err(|_| corrupt("a device id that is not 16 bytes"))?;
            let number = to_u64(number)?;
            if stable.get(&id).is_none_or(|last| number > *last) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the content at `address` may still be deleted from the remote store: it is
    /// dropped, no record uses it again, and this device holds no quarantined transaction.
    pub(crate) fn content_still_dropped(&self, address: &[u8; 32]) -> Result<bool> {
        if any_quarantined(self)? || in_use(self, address)? {
            return Ok(false);
        }
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM cairn_unused WHERE address = ?1)")?
            .query_row([&address[..]], |r| r.get(0))?)
    }

    /// The remote store no longer holds the dropped content at `address`, will delete it, or
    /// never had it: it leaves `cairn_unused` and, if the device holds it, the device store. Does
    /// nothing to content in use again, nor while a transaction is quarantined. Returns whether
    /// it did.
    pub(crate) fn content_deleted(&self, address: &[u8; 32]) -> Result<bool> {
        let tx = SqlTransaction::begin(&self.conn)?;
        // A quarantine since the request: the device keeps its copy and the row, and asks
        // again once the content is found dropped again.
        if in_use(self, address)? || any_quarantined(self)? {
            return Ok(false);
        }
        self.conn
            .prepare_cached("DELETE FROM cairn_unused WHERE address = ?1")?
            .execute([&address[..]])?;
        let content: Option<i64> = self
            .conn
            .prepare_cached("SELECT content FROM cairn_contents WHERE address = ?1")?
            .query_row([&address[..]], |r| r.get(0))
            .optional()?;
        if let Some(content) = content {
            remove(self, content)?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// The remote store marked the dropped content at `address` for deletion after its grace
    /// period, asked under `keys` (`spec/sync.md` section 7.10): the content leaves the device
    /// store, and the address stays in `cairn_unused` with `keys`, so that it is asked again
    /// under other keys, whose mark stands when these keys' falls. Does nothing to content in
    /// use again, nor while a transaction is quarantined. Returns whether it did.
    pub(crate) fn content_marked(&self, address: &[u8; 32], keys: &[u8; 32]) -> Result<bool> {
        let tx = SqlTransaction::begin(&self.conn)?;
        if in_use(self, address)? || any_quarantined(self)? {
            return Ok(false);
        }
        let changed = self
            .conn
            .prepare_cached("UPDATE cairn_unused SET asked = ?2 WHERE address = ?1")?
            .execute(params![&address[..], &keys[..]])?;
        if changed == 0 {
            return Ok(false);
        }
        let content: Option<i64> = self
            .conn
            .prepare_cached("SELECT content FROM cairn_contents WHERE address = ?1")?
            .query_row([&address[..]], |r| r.get(0))
            .optional()?;
        if let Some(content) = content {
            remove(self, content)?;
        }
        tx.commit()?;
        Ok(true)
    }
}

/// What one look for dropped content found ([`Database::content_dropped`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DroppedPage {
    /// The addresses whose content is dropped, in order.
    pub found: Vec<[u8; 32]>,
    /// Where the next look goes on, after this address; `None` once every row was read.
    pub next: Option<[u8; 32]>,
}

fn to_address(bytes: &[u8]) -> Result<[u8; 32]> {
    <[u8; 32]>::try_from(bytes).map_err(|_| corrupt("an address that is not 32 bytes"))
}
