//! The device store (`spec/storage.md` section 15.2, "Content"): each attachment's encrypted
//! stream in `cairn_contents` and `cairn_content_parts`, and the addresses that left use in
//! `cairn_unused`.
//!
//! The core keeps the stream's bytes as the attachments add-on gives them; it never decrypts
//! them. What is in use follows `cairn_attachments`: [`left_use`] runs whenever a record's rows
//! there change, inside the same SQLite transaction.

use std::collections::{BTreeMap, BTreeSet};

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

    /// Whether its length can be trusted against an attachment's: the device prepared it, or
    /// holds it whole and checked against its address. A download not yet whole has the
    /// length the attachment that asked for it gave, which nothing has checked.
    #[must_use]
    pub fn checked(&self) -> bool {
        self.own || self.whole()
    }
}

/// What a downloaded part did ([`Database::content_download_part`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Downloaded {
    /// The part is kept; the device holds this many bytes from the start.
    More(u64),
    /// The stream is whole, and its SHA-256 is its address.
    Whole,
    /// The stream's SHA-256 is not its address: every part of it was removed.
    Mismatch,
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

/// Whether a row of `cairn_attachments` names `address`: one lookup in the rows' address
/// index.
fn in_use(db: &Database, address: &[u8; 32]) -> Result<bool> {
    Ok(db
        .conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM cairn_attachments WHERE address = ?1)")?
        .query_row([&address[..]], |r| r.get(0))?)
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

/// The streams of `cairn_contents c` sync uploads, with `?1` the local device id: this
/// device's, whole, not held by the remote store, and named by a write that syncs.
const TO_UPLOAD: &str = "c.own = 1 AND c.remote = 0 AND c.address IS NOT NULL
    AND c.stored = c.length
    AND EXISTS (SELECT 1 FROM cairn_attachment_changes a
                WHERE a.address = c.address AND a.dev != ?1)";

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
            Some(address) => any_quarantined(self)? || self.is_named(address)?,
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

    /// Whether an attachment change of the log names `address` (one lookup in the changes'
    /// address index), or a quarantined transaction may: one whose body holds the address
    /// as the byte string an attachment value writes it as. A quarantined body is the
    /// transaction's canonical encoding, which holds each attachment value as it is.
    pub(crate) fn is_named(&self, address: &[u8; 32]) -> Result<bool> {
        let named: bool = self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM cairn_attachment_changes WHERE address = ?1)",
            )?
            .query_row([&address[..]], |r| r.get(0))?;
        if named {
            return Ok(true);
        }
        let mut item = Vec::with_capacity(34);
        item.extend_from_slice(&[0x58, 0x20]);
        item.extend_from_slice(address);
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM cairn_quarantine WHERE instr(body, ?1) > 0)",
            )?
            .query_row([&item], |r| r.get(0))?)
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
            let kept = match address.and_then(|a| <[u8; 32]>::try_from(a).ok()) {
                Some(address) => quarantined || self.is_named(&address)?,
                None => false,
            };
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
    /// the part that holds `offset`. Appends nothing past what the device holds, and nothing
    /// of a stream that is not whole: content this device prepared is whole once it ended
    /// (only then does it have an address), and a download only once
    /// [`Database::content_download_part`] found it matches its address. So nothing gives
    /// bytes of a download not checked. A part of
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
                 WHERE c.address = ?1 AND p.offset <= ?2 AND c.stored = c.length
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

    /// Starts, or goes on with, downloading the stream at `address` of `length` bytes into
    /// the device store (`spec/sync.md` section 7.10, "Downloading"), and returns how many of
    /// its bytes, from the start, the device holds. A new row has `own` 0 and `remote` 1: only
    /// what the remote store gave is downloaded, so content that leaves use while it downloads
    /// leaves the store at once. Only content in use is downloaded.
    ///
    /// The stream counts as whole only once [`Database::content_download_part`] has checked
    /// its bytes against its address, so a read never gives bytes of a stream not checked.
    pub(crate) fn content_download_begin(&self, address: &[u8; 32], length: u64) -> Result<u64> {
        let tx = SqlTransaction::begin(&self.conn)?;
        if let Some(held) = self.content_state(address)? {
            if held.length == length {
                return Ok(held.stored);
            }
            if held.checked() {
                return err(
                    ErrorKind::InvalidValue,
                    "the device store holds the stream at another length",
                );
            }
            // A download begun for an attachment that gave another length, not checked yet:
            // dropped, and begun again at this one.
            self.conn
                .prepare_cached(
                    "DELETE FROM cairn_content_parts WHERE content =
                       (SELECT content FROM cairn_contents WHERE address = ?1)",
                )?
                .execute([&address[..]])?;
            self.conn
                .prepare_cached("DELETE FROM cairn_contents WHERE address = ?1")?
                .execute([&address[..]])?;
        }
        if !in_use(self, address)? {
            return err(
                ErrorKind::NotFound,
                "no record shows content at this address",
            );
        }
        self.conn
            .prepare_cached(
                "INSERT INTO cairn_contents (address, length, stored, own, remote)
                 VALUES (?1, ?2, 0, 0, 1)",
            )?
            .execute(params![&address[..], to_i64(length)?])?;
        tx.commit()?;
        Ok(0)
    }

    /// Adds downloaded bytes at `offset`, where the bytes held end, to the stream at
    /// `address`, in a SQLite transaction of its own. The bytes that end the stream are kept
    /// only if the SHA-256 of the whole stream is its address: the parts are read back and
    /// hashed one at a time, then the stream is whole. Otherwise every part is removed, so the
    /// device store never holds a whole stream of wrong bytes (`spec/storage.md` section 15.2,
    /// "Tampered content").
    pub(crate) fn content_download_part(
        &self,
        address: &[u8; 32],
        offset: u64,
        bytes: &[u8],
    ) -> Result<Downloaded> {
        use sha2::{Digest, Sha256};
        if bytes.is_empty() || bytes.len() > MAX_PART_BYTES {
            return err(ErrorKind::InvalidValue, "a part is 1 byte to 1 MiB");
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let row: Option<(i64, i64, i64, bool)> = self
            .conn
            .prepare_cached(
                "SELECT content, length, stored, own FROM cairn_contents WHERE address = ?1",
            )?
            .query_row([&address[..]], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let (content, length, stored, own) =
            row.ok_or_else(|| Error::new(ErrorKind::NotFound, "no download of this content"))?;
        let (length, stored) = (to_u64(length)?, to_u64(stored)?);
        let end = offset.checked_add(bytes.len() as u64);
        if offset != stored || stored == length || end.is_none_or(|end| end > length) {
            return err(
                ErrorKind::InvalidValue,
                "downloaded bytes that do not follow the bytes held, or go past the stream's length",
            );
        }
        let end = end.unwrap_or(length);
        self.conn
            .prepare_cached(
                "INSERT INTO cairn_content_parts (content, offset, bytes) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![content, to_i64(offset)?, bytes])?;
        if end < length {
            self.conn
                .prepare_cached("UPDATE cairn_contents SET stored = ?1 WHERE content = ?2")?
                .execute(params![to_i64(end)?, content])?;
            tx.commit()?;
            return Ok(Downloaded::More(end));
        }
        let mut hasher = Sha256::new();
        let mut next = 0;
        {
            let mut statement = self.conn.prepare_cached(
                "SELECT offset, CASE WHEN length(bytes) BETWEEN 1 AND ?2 THEN bytes END
                 FROM cairn_content_parts WHERE content = ?1 ORDER BY offset",
            )?;
            let mut rows = statement.query(params![content, to_i64(MAX_PART_BYTES as u64)?])?;
            while let Some(r) = rows.next()? {
                let start: i64 = r.get(0)?;
                // A part of another size is not loaded: it is not one this device wrote.
                let part = r
                    .get_ref(1)?
                    .as_blob()
                    .map_err(|_| corrupt("a part that is not bytes of an allowed size"))?;
                if to_u64(start)? != next {
                    return Err(corrupt("parts with a gap or an overlap"));
                }
                hasher.update(part);
                next += part.len() as u64;
            }
        }
        if next != length || <[u8; 32]>::from(hasher.finalize()) != *address {
            self.conn
                .prepare_cached("DELETE FROM cairn_content_parts WHERE content = ?1")?
                .execute([content])?;
            if own {
                self.conn
                    .prepare_cached("UPDATE cairn_contents SET stored = 0 WHERE content = ?1")?
                    .execute([content])?;
            } else {
                self.conn
                    .prepare_cached("DELETE FROM cairn_contents WHERE content = ?1")?
                    .execute([content])?;
            }
            tx.commit()?;
            return Ok(Downloaded::Mismatch);
        }
        self.conn
            .prepare_cached(
                "UPDATE cairn_contents SET stored = length, remote = 1 WHERE content = ?1",
            )?
            .execute([content])?;
        tx.commit()?;
        Ok(Downloaded::Whole)
    }

    /// Removes what a download holds of the stream at `address`: content this device did not
    /// prepare, and not yet whole. Does nothing to other content.
    pub(crate) fn content_download_drop(&self, address: &[u8; 32]) -> Result<()> {
        let tx = SqlTransaction::begin(&self.conn)?;
        let content: Option<i64> = self
            .conn
            .prepare_cached(
                "SELECT content FROM cairn_contents WHERE address = ?1 AND own = 0 AND stored < length",
            )?
            .query_row([&address[..]], |r| r.get(0))
            .optional()?;
        if let Some(content) = content {
            remove(self, content)?;
        }
        tx.commit()
    }

    /// The content this device prepared that a committed write of a collection that syncs
    /// names and that the remote store does not hold yet (`own` 1, `remote` 0), oldest first:
    /// what sync uploads (`spec/storage.md` section 15.2, "Uploading"). Writes to local-only
    /// collections are under the local id, so a write under another id is one that syncs.
    pub(crate) fn content_to_upload(&self, limit: usize) -> Result<Vec<([u8; 32], u64)>> {
        let mut statement = self.conn.prepare_cached(&format!(
            "SELECT c.address, c.length FROM cairn_contents c WHERE {TO_UPLOAD}
             ORDER BY c.content LIMIT ?2"
        ))?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement
            .query_map(params![self.local.dev, limit], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(address, length)| {
                let address = <[u8; 32]>::try_from(address.as_slice())
                    .map_err(|_| corrupt("an address that is not 32 bytes"))?;
                Ok((address, to_u64(length)?))
            })
            .collect()
    }

    /// How many streams [`Database::content_to_upload`] gives with no limit, and their bytes.
    pub(crate) fn content_upload_totals(&self) -> Result<(u64, u64)> {
        let (count, bytes): (i64, i64) = self
            .conn
            .prepare_cached(&format!(
                "SELECT COUNT(*), COALESCE(SUM(c.length), 0) FROM cairn_contents c
                 WHERE {TO_UPLOAD}"
            ))?
            .query_row([self.local.dev], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((to_u64(count)?, to_u64(bytes)?))
    }

    /// Whether the stream at `address` is one [`Database::content_to_upload`] gives.
    pub(crate) fn content_uploading(&self, address: &[u8; 32]) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM cairn_contents c
                 WHERE c.address = ?1 AND c.own = 1 AND c.remote = 0 AND c.stored = c.length
                   AND EXISTS (SELECT 1 FROM cairn_attachment_changes a
                               WHERE a.address = c.address AND a.dev != ?2))",
            )?
            .query_row(params![&address[..], self.local.dev], |r| r.get(0))?)
    }

    /// The attachments records show with content at `address`: (collection, key, id), each
    /// once, in a collection the running schema has. A record that names it only as a
    /// conflict's base does not show it.
    pub(crate) fn content_shown_at(
        &self,
        address: &[u8; 32],
    ) -> Result<Vec<(String, String, String)>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT DISTINCT collection, key, id FROM cairn_attachments
             WHERE address = ?1 AND role = 2 ORDER BY collection, key, id",
        )?;
        let rows = statement
            .query_map([&address[..]], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(collection, key, id)| {
                let view = self.view_by_id(collection)?;
                Some((view.name.to_owned(), key, id))
            })
            .collect())
    }

    /// Up to `limit` addresses of `cairn_unused` whose content is dropped (`spec/sync.md`
    /// section 7.10, "Deleting content"): no row names it, and every write this device holds
    /// of every record whose writes name it is at or below `stable`, the last write of each
    /// device id's highest stable batch. None while a transaction is quarantined. A record's
    /// writes under an id with no stable batch, the local-only id's among them, are never
    /// stable.
    pub(crate) fn content_dropped(
        &self,
        stable: &BTreeMap<[u8; 16], u64>,
        limit: usize,
    ) -> Result<Vec<[u8; 32]>> {
        if any_quarantined(self)? {
            return Ok(Vec::new());
        }
        let unused: Vec<Vec<u8>> = self
            .conn
            .prepare_cached("SELECT address FROM cairn_unused ORDER BY address")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut dropped = Vec::new();
        for address in unused {
            if dropped.len() >= limit {
                break;
            }
            let address = <[u8; 32]>::try_from(address.as_slice())
                .map_err(|_| corrupt("an address that is not 32 bytes"))?;
            if !in_use(self, &address)? && self.all_stable(&address, stable)? {
                dropped.push(address);
            }
        }
        Ok(dropped)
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

    /// The remote store no longer holds the dropped content at `address`, or will delete it:
    /// it leaves `cairn_unused` and, if the device holds it, the device store. Does nothing
    /// to content in use again, nor while a transaction is quarantined. Returns whether it did.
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

    /// The remote store holds the stream at `address` whole: `remote` becomes 1.
    pub(crate) fn content_uploaded(&self, address: &[u8; 32]) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE cairn_contents SET remote = 1 WHERE address = ?1")?
            .execute([&address[..]])?;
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
