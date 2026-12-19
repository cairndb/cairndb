//! The device store (`spec/storage.md` section 15.2, "Content"): each attachment's encrypted
//! stream in `cairn_contents` and `cairn_content_parts`, and the addresses that left use in
//! `cairn_unused`.
//!
//! The core keeps the stream's bytes as the attachments add-on gives them; it never decrypts
//! them. What is in use follows `cairn_attachments`: [`left_use`] runs whenever a record's rows
//! there change, inside the same SQLite transaction.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use crate::database::{Database, SqlTransaction};
use crate::encoding::cbor::Walker;
use crate::error::{Error, ErrorKind, Result, err};

/// The most bytes one row of `cairn_content_parts` holds: 1 MiB.
pub const MAX_PART_BYTES: usize = 1 << 20;

/// What the device store holds of one stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredContent {
    /// The stream's length in bytes.
    pub length: u64,
    /// How many of its bytes, from the start, the device holds: `length` when it holds it
    /// whole.
    pub stored: u64,
    /// Whether this device prepared it.
    pub own: bool,
    /// Whether the remote store is known to hold it whole.
    pub remote: bool,
}

impl StoredContent {
    /// Whether the device holds the whole stream.
    #[must_use]
    pub fn whole(&self) -> bool {
        self.stored == self.length
    }
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the device store holds {what}"))
}

fn to_i64(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| Error::new(ErrorKind::InvalidValue, "a length above 2^63"))
}

fn to_u64(n: i64) -> Result<u64> {
    u64::try_from(n).map_err(|_| corrupt("a negative length"))
}

/// The address an attachment value of the log names (its fifth item), without decoding the
/// key before it; `None` for a removal.
pub(crate) fn address_of(value: &[u8]) -> Result<Option<[u8; 32]>> {
    if value == super::NULL {
        return Ok(None);
    }
    let mut walker = Walker::new(value);
    let found = (|| {
        let (major, items) = walker.head()?;
        if major != 4 || items != 6 {
            return Ok(None);
        }
        for _ in 0..4 {
            walker.skip()?;
        }
        Ok::<_, crate::encoding::cbor::DecodeError>(
            walker
                .span()?
                .strip_prefix(&[0x58, 0x20])
                .and_then(|a| <[u8; 32]>::try_from(a).ok()),
        )
    })();
    match found {
        Ok(Some(address)) => Ok(Some(address)),
        _ => Err(Error::new(
            ErrorKind::Storage,
            "the change log holds an attachment that does not fit its form",
        )),
    }
}

/// Whether a row of `cairn_attachments` names `address`.
fn in_use(db: &Database, address: &[u8; 32]) -> Result<bool> {
    let mut statement = db.conn.prepare_cached(
        "SELECT c.value FROM cairn_attachments a
         JOIN cairn_attachment_changes c ON c.dev = a.dev AND c.number = a.number AND c.id = a.id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(r) = rows.next()? {
        let value = r.get_ref(0)?;
        let bytes = value
            .as_blob()
            .map_err(|_| corrupt("an attachment value that is not bytes"))?;
        if address_of(bytes)?.as_ref() == Some(address) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a transaction is quarantined (`spec/storage.md` section 5.7).
fn any_quarantined(db: &Database) -> Result<bool> {
    Ok(db
        .conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM cairn_quarantine)")?
        .query_row([], |r| r.get(0))?)
}

/// Whether the database syncs: it has a sync id (`spec/storage.md` section 15.1).
pub(crate) fn syncs(db: &Database) -> Result<bool> {
    Ok(db.conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM cairn_meta WHERE name = 'syncId')",
        [],
        |r| r.get(0),
    )?)
}

/// Removes a stream and its parts from the device store.
fn remove(db: &Database, content: i64) -> Result<()> {
    db.conn
        .prepare_cached("DELETE FROM cairn_content_parts WHERE content = ?1")?
        .execute([content])?;
    db.conn
        .prepare_cached("DELETE FROM cairn_contents WHERE content = ?1")?
        .execute([content])?;
    Ok(())
}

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
    /// Starts a stream of `length` bytes that this device prepares, and returns its number.
    pub(crate) fn content_begin(&self, length: u64) -> Result<i64> {
        self.conn
            .prepare_cached(
                "INSERT INTO cairn_contents (address, length, stored, own, remote)
                 VALUES (NULL, ?1, 0, 1, 0)",
            )?
            .execute([to_i64(length)?])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The device store's row of a stream being prepared or held, by number.
    fn content_row(&self, content: i64) -> Result<(Option<Vec<u8>>, u64, u64)> {
        let row: Option<(Option<Vec<u8>>, i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT address, length, stored FROM cairn_contents WHERE content = ?1",
            )?
            .query_row([content], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let (address, length, stored) =
            row.ok_or_else(|| Error::new(ErrorKind::NotFound, "no such prepared content"))?;
        Ok((address, to_u64(length)?, to_u64(stored)?))
    }

    /// Adds the next bytes of a stream being prepared, in a SQLite transaction of its own.
    pub(crate) fn content_append(&self, content: i64, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() || bytes.len() > MAX_PART_BYTES {
            return err(ErrorKind::InvalidValue, "a part is 1 byte to 1 MiB");
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let (address, length, stored) = self.content_row(content)?;
        let end = stored + bytes.len() as u64;
        if address.is_some() || end > length {
            return err(
                ErrorKind::InvalidValue,
                "more bytes than the stream's length",
            );
        }
        self.conn
            .prepare_cached(
                "INSERT INTO cairn_content_parts (content, offset, bytes) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![content, to_i64(stored)?, bytes])?;
        self.conn
            .prepare_cached("UPDATE cairn_contents SET stored = ?1 WHERE content = ?2")?
            .execute(params![to_i64(end)?, content])?;
        tx.commit()
    }

    /// Ends a stream being prepared: every byte is held, and `address` is its SHA-256.
    pub(crate) fn content_finish(&self, content: i64, address: &[u8; 32]) -> Result<()> {
        let tx = SqlTransaction::begin(&self.conn)?;
        let (held, length, stored) = self.content_row(content)?;
        if held.is_some() || stored != length {
            return err(ErrorKind::InvalidValue, "the stream is not whole");
        }
        self.conn
            .prepare_cached("UPDATE cairn_contents SET address = ?1 WHERE content = ?2")?
            .execute(params![&address[..], content])?;
        tx.commit()
    }

    /// Removes prepared content `content` with `address` (none: not yet ended) that no
    /// committed write names; does nothing to content one does, or to content of another
    /// address, such as content that took the number of removed content. While a transaction
    /// is quarantined it removes only content that never ended, since a quarantined write may
    /// name it and its body is not read here.
    pub(crate) fn content_discard(&self, content: i64, address: Option<&[u8; 32]>) -> Result<()> {
        let tx = SqlTransaction::begin(&self.conn)?;
        let held: Option<Option<Vec<u8>>> = self
            .conn
            .prepare_cached("SELECT address FROM cairn_contents WHERE content = ?1 AND own = 1")?
            .query_row([content], |r| r.get(0))
            .optional()?;
        let Some(held) = held else {
            return Ok(());
        };
        if held.as_deref() != address.map(|a| &a[..]) {
            return Ok(());
        }
        let named = match address {
            None => false,
            Some(address) => any_quarantined(self)? || self.named_addresses()?.contains(address),
        };
        if !named {
            remove(self, content)?;
        }
        tx.commit()
    }

    /// Whether the device store holds this device's content `content` whole, at `address`.
    pub(crate) fn content_is_prepared(&self, content: i64, address: &[u8; 32]) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM cairn_contents WHERE content = ?1 AND address = ?2
                   AND own = 1 AND stored = length)",
            )?
            .query_row(params![content, &address[..]], |r| r.get(0))?)
    }

    /// Whether an attachment change of the log names `address`.
    pub(crate) fn is_named(&self, address: &[u8; 32]) -> Result<bool> {
        Ok(self.named_addresses()?.contains(address))
    }

    /// Every address the log's attachment changes name.
    fn named_addresses(&self) -> Result<BTreeSet<[u8; 32]>> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT value FROM cairn_attachment_changes")?;
        let mut rows = statement.query([])?;
        let mut out = BTreeSet::new();
        while let Some(r) = rows.next()? {
            let value = r.get_ref(0)?;
            let bytes = value
                .as_blob()
                .map_err(|_| corrupt("an attachment value that is not bytes"))?;
            out.extend(address_of(bytes)?);
        }
        Ok(out)
    }

    /// At open: removes prepared content that no committed write names
    /// (`spec/storage.md` section 15.2, "Preparing"), and in a database that does not sync,
    /// content that left use while a transaction was quarantined. While one is, it removes
    /// only content that never ended.
    pub(crate) fn content_clean_up(&self) -> Result<()> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT content, address FROM cairn_contents WHERE own = 1")?;
        let own = statement
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if own.is_empty() {
            return Ok(());
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let named = self.named_addresses()?;
        // A quarantined transaction's writes may name ended content: keep it all until the
        // quarantine is empty.
        let quarantined = any_quarantined(self)?;
        if !quarantined && !syncs(self)? {
            // Content that left use while a transaction was quarantined, held back then.
            self.conn.execute(
                "DELETE FROM cairn_content_parts WHERE content IN (SELECT content FROM cairn_contents
                   WHERE address IN (SELECT address FROM cairn_unused))",
                [],
            )?;
            self.conn.execute(
                "DELETE FROM cairn_contents WHERE address IN (SELECT address FROM cairn_unused)",
                [],
            )?;
        }
        for (content, address) in own {
            let kept = address
                .and_then(|a| <[u8; 32]>::try_from(a).ok())
                .is_some_and(|a| quarantined || named.contains(&a));
            if !kept {
                remove(self, content)?;
            }
        }
        tx.commit()
    }

    /// What the device store holds of the stream at `address`, if anything.
    pub(crate) fn content_state(&self, address: &[u8; 32]) -> Result<Option<StoredContent>> {
        let row: Option<(i64, i64, bool, bool)> = self
            .conn
            .prepare_cached(
                "SELECT length, stored, own, remote FROM cairn_contents WHERE address = ?1",
            )?
            .query_row([&address[..]], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        row.map(|(length, stored, own, remote)| {
            Ok(StoredContent {
                length: to_u64(length)?,
                stored: to_u64(stored)?,
                own,
                remote,
            })
        })
        .transpose()
    }

    /// Appends to `out` the bytes of the stream at `address` from `offset`, up to the end of
    /// the part that holds `offset`. Appends nothing past what the device holds. A part of
    /// another size than 1 byte to [`MAX_PART_BYTES`] is damage (`storage`), refused before
    /// its bytes are loaded, so a changed file cannot make a read hold more than one part.
    pub(crate) fn content_read(
        &self,
        address: &[u8; 32],
        offset: u64,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        // `length` of a blob does not load its bytes, and the bytes of a part of another size
        // are not selected.
        let part: Option<(i64, Option<Vec<u8>>)> = self
            .conn
            .prepare_cached(
                "SELECT p.offset, CASE WHEN length(p.bytes) BETWEEN 1 AND ?3 THEN p.bytes END
                 FROM cairn_content_parts p
                 JOIN cairn_contents c ON c.content = p.content
                 WHERE c.address = ?1 AND p.offset <= ?2
                 ORDER BY p.offset DESC LIMIT 1",
            )?
            .query_row(
                params![
                    &address[..],
                    to_i64(offset)?,
                    to_i64(MAX_PART_BYTES as u64)?
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((start, bytes)) = part else {
            return Ok(());
        };
        let bytes = bytes.ok_or_else(|| corrupt("a part of another size than 1 byte to 1 MiB"))?;
        let skip = usize::try_from(offset - to_u64(start)?)
            .map_err(|_| corrupt("a part longer than memory"))?;
        if let Some(rest) = bytes.get(skip..) {
            out.extend_from_slice(rest);
        }
        Ok(())
    }

    /// Removes the device's copy of the stream at `address` if the remote store holds it
    /// whole; does nothing to other content (`spec/storage.md` section 15.2, "Releasing").
    /// Returns whether it removed it: `false` when it was already gone.
    pub(crate) fn content_release(&self, address: &[u8; 32]) -> Result<bool> {
        let tx = SqlTransaction::begin(&self.conn)?;
        let content: Option<i64> = self
            .conn
            .prepare_cached("SELECT content FROM cairn_contents WHERE address = ?1 AND remote = 1 AND stored > 0")?
            .query_row([&address[..]], |r| r.get(0))
            .optional()?;
        let Some(content) = content else {
            return Ok(false);
        };
        self.conn
            .prepare_cached("DELETE FROM cairn_content_parts WHERE content = ?1")?
            .execute([content])?;
        self.conn
            .prepare_cached("UPDATE cairn_contents SET stored = 0 WHERE content = ?1")?
            .execute([content])?;
        tx.commit()?;
        Ok(true)
    }
}
