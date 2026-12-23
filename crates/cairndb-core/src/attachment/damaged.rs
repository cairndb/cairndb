//! Content this device holds whole whose bytes are not what its address says: the disk changed
//! them, say (`spec/storage.md` section 15.2, "Damaged content"). The damaged bytes stay until
//! good ones were downloaded beside them and found right.

use rusqlite::{OptionalExtension, params};

use super::content::{Downloaded, NOT_NEXT, StoredContent, remove, to_u64};
use crate::database::{Database, SqlTransaction};
use crate::error::{ErrorKind, Result, err};

impl Database {
    /// Whether the bytes held of the stream at `address`, which the device holds whole, are what
    /// the address says: they are read back and hashed one part at a time. If not, the content is
    /// known as damaged until the database closes or its bytes are downloaded again.
    pub(crate) fn content_check(&self, address: &[u8; 32]) -> Result<bool> {
        let held: Option<(i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT content, length FROM cairn_contents WHERE address = ?1
                   AND stored = length",
            )?
            .query_row([&address[..]], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((content, length)) = held else {
            return err(ErrorKind::NotFound, "no whole content at this address");
        };
        let fits = self.parts_fit(content, to_u64(length)?, address)?.is_ok();
        let damaged = &mut self.transfers.borrow_mut().damaged;
        if fits {
            damaged.remove(address);
        } else {
            damaged.entry(*address).or_insert(None);
        }
        Ok(fits)
    }

    /// Whether the content at `address` was found damaged ([`Database::content_check`]).
    pub(crate) fn content_is_damaged(&self, address: &[u8; 32]) -> bool {
        self.transfers.borrow().damaged.contains_key(address)
    }

    /// As [`Database::content_download_begin`], for content found damaged: its good bytes go into a
    /// row beside it. `None` if the content at `address` is not damaged.
    pub(crate) fn replacement_begin(&self, address: &[u8; 32], length: u64) -> Result<Option<u64>> {
        Ok(self
            .replacement(address, length, true)?
            .map(|(_, stored)| stored))
    }

    /// The row the good bytes of the damaged content at `address` are downloaded into, and how
    /// many it holds, while the damaged bytes are held whole at `length`. The row is made if
    /// `begin` says so. It has no address, as content being prepared, so one that never ends is
    /// removed when the database opens.
    fn replacement(
        &self,
        address: &[u8; 32],
        length: u64,
        begin: bool,
    ) -> Result<Option<(i64, u64)>> {
        let known = self.transfers.borrow().damaged.get(address).copied();
        let Some(row) = known else {
            return Ok(None);
        };
        let held = self.content_state(address)?.filter(StoredContent::whole);
        if held.is_some_and(|held| held.length != length) {
            // Another attachment gives the address a false length: that is no repair.
            return Ok(None);
        }
        if held.is_none() {
            // Released, or out of use: what comes now is a download like any other.
            self.end_replacement(address)?;
            self.transfers.borrow_mut().damaged.remove(address);
            return Ok(None);
        }
        if let Some(row) = row {
            match self.content_row(row) {
                Ok((None, _, stored)) => return Ok(Some((row, stored))),
                // It is in place, though the storage failed to say so.
                Ok((Some(_), ..)) => {
                    self.transfers.borrow_mut().damaged.remove(address);
                    return Ok(None);
                }
                // It was removed: it starts again.
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.transfers.borrow_mut().damaged.insert(*address, None);
                }
                Err(e) => return Err(e),
            }
        }
        if !begin {
            return Ok(None);
        }
        let row = self.content_begin(length)?;
        self.transfers
            .borrow_mut()
            .damaged
            .insert(*address, Some(row));
        Ok(Some((row, 0)))
    }

    /// As [`Database::content_download_part`], for content found damaged. The part that ends the
    /// good bytes puts them in the place of the damaged ones, if they are what the address says.
    /// `None` if the content at `address` is not damaged.
    pub(crate) fn replacement_part(
        &self,
        address: &[u8; 32],
        length: u64,
        offset: u64,
        bytes: &[u8],
    ) -> Result<Option<Downloaded>> {
        let Some((row, stored)) = self.replacement(address, length, false)? else {
            return Ok(None);
        };
        if offset != stored {
            return err(ErrorKind::InvalidValue, NOT_NEXT);
        }
        self.content_append(row, bytes)?;
        let end = offset + bytes.len() as u64;
        if end < length {
            return Ok(Some(Downloaded::More(end)));
        }
        self.replace_damaged(address, row, length).map(Some)
    }

    /// Puts good bytes that came whole in the place of the damaged ones at `address`, which the
    /// storage failed to do before. `None` if there are none.
    pub(crate) fn replacement_finish(
        &self,
        address: &[u8; 32],
        length: u64,
    ) -> Result<Option<Downloaded>> {
        match self.replacement(address, length, false)? {
            Some((row, stored)) if stored == length => {
                self.replace_damaged(address, row, length).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Puts `row`, which has all its bytes, in the place of the damaged content at `address`, or
    /// removes it if they are not what the address says. When the storage fails, `row` stays: its
    /// bytes need not come again.
    fn replace_damaged(&self, address: &[u8; 32], row: i64, length: u64) -> Result<Downloaded> {
        if self.parts_fit(row, length, address)?.is_err() {
            self.end_replacement(address)?;
            return Ok(Downloaded::Mismatch);
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let damaged: Option<i64> = self
            .conn
            .prepare_cached("SELECT content FROM cairn_contents WHERE address = ?1")?
            .query_row([&address[..]], |r| r.get(0))
            .optional()?;
        if let Some(damaged) = damaged {
            remove(self, damaged)?;
        }
        self.conn
            .prepare_cached(
                "UPDATE cairn_contents SET address = ?1, remote = 1 WHERE content = ?2",
            )?
            .execute(params![&address[..], row])?;
        tx.commit()?;
        self.transfers.borrow_mut().damaged.remove(address);
        Ok(Downloaded::Whole)
    }

    /// Removes what came of the good bytes of damaged content; the damaged ones stay.
    pub(crate) fn end_replacement(&self, address: &[u8; 32]) -> Result<()> {
        let row = self.transfers.borrow().damaged.get(address).copied();
        if let Some(Some(row)) = row {
            let tx = SqlTransaction::begin(&self.conn)?;
            // Only a row with no address: one that has it is the content itself.
            let there = self
                .conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM cairn_contents
                     WHERE content = ?1 AND address IS NULL)",
                )?
                .query_row([row], |r| r.get(0))?;
            if there {
                remove(self, row)?;
            }
            tx.commit()?;
            self.transfers.borrow_mut().damaged.insert(*address, None);
        }
        Ok(())
    }
}
