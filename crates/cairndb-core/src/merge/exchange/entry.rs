//! An entry's canonical encoding (`spec/storage.md` section 5.6): built from the log for the
//! entries another device lacks, and decoded and checked for its encoding when received
//! (check 1 of section 5.5).

#![cfg_attr(
    not(feature = "raw-entries"),
    allow(
        dead_code,
        unused_imports,
        reason = "the calls that use it need `raw-entries`"
    )
)]

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::{Entry, EntryCursor, EntryPage, encoding};
use crate::database::Database;
use crate::encoding::cbor::{self, DecodeError, Encoder, Item, Walker};
use crate::error::{ErrorKind, Result, err};
use crate::platform::DeviceId;
use crate::schema::chain::CollectionId;
use crate::storage::of_transaction;

/// One received write.
pub(super) struct ReceivedWrite {
    pub(super) wall: i64,
    pub(super) count: i64,
    pub(super) kind: i64,
    pub(super) collection: CollectionId,
    pub(super) key: String,
    pub(super) on_delete: i64,
    pub(super) changes: Vec<ReceivedChange>,
    /// Its attachment changes, in order of id (`spec/storage.md` section 15.2).
    pub(super) attachments: Vec<ReceivedAttachment>,
}

/// One received attachment change.
pub(super) struct ReceivedAttachment {
    pub(super) id: String,
    pub(super) rule: String,
    /// The value's bytes, as they arrived: the attachment, or `null`.
    pub(super) value: Vec<u8>,
    pub(super) item: Item,
}

/// One received change.
pub(super) struct ReceivedChange {
    pub(super) field: i64,
    pub(super) op: i64,
    pub(super) rule: Option<String>,
    /// The value's bytes, as they arrived.
    pub(super) value: Vec<u8>,
    pub(super) item: Item,
}

/// A received transaction, decoded.
pub(super) struct Received {
    pub(super) device: DeviceId,
    pub(super) first: i64,
    pub(super) last: i64,
    pub(super) saw: Vec<(DeviceId, i64)>,
    pub(super) saw_bytes: Vec<u8>,
    pub(super) schema: u32,
    pub(super) hash: [u8; 32],
    pub(super) digest: [u8; 32],
    pub(super) writes: Vec<ReceivedWrite>,
}

/// A transaction's writes, in order: no scan, no sort.
pub(super) const WRITES_OF_TRANSACTION: &str = of_transaction!(
    "SELECT number, wall, count, kind, collection, key, onDelete",
    " ORDER BY number"
);

/// The most bytes a CBOR integer, or the head of a text, byte string or array, takes.
const MAX_HEAD: usize = 9;

/// The most bytes the encoding of a transaction with no writes takes, with `saw` of
/// `saw_bytes` bytes: what [`encode_transaction`] writes before the first write.
pub(crate) fn transaction_bound(saw_bytes: usize) -> usize {
    // The array of six, the device id, `first`, `saw`, the schema version, the hash, and the
    // head of the array of writes.
    1 + (MAX_HEAD + 16) + MAX_HEAD + saw_bytes + MAX_HEAD + (MAX_HEAD + 32) + MAX_HEAD
}

/// The most bytes a write of a record with a key of `key_bytes` bytes adds to its
/// transaction's encoding, given each change's rule name length, if it has a rule, and value
/// length: what [`encode_transaction`] writes for it.
pub(crate) fn write_bound(
    key_bytes: usize,
    changes: impl Iterator<Item = (Option<usize>, usize)>,
) -> usize {
    // The array of seven, the clock reading, the kind, the collection, the key, `onDelete`,
    // and the head of the array of changes.
    let head = 1 + 4 * MAX_HEAD + (MAX_HEAD + key_bytes) + MAX_HEAD + MAX_HEAD;
    head + changes
        .map(|(rule, value)| 1 + 2 * MAX_HEAD + rule.map_or(1, |r| MAX_HEAD + r) + value)
        .sum::<usize>()
}

/// The most bytes a write's attachment changes add to its encoding, given each one's id, rule
/// name and value lengths (`spec/storage.md` section 15.2): the eighth part.
pub(crate) fn attachments_bound(changes: impl Iterator<Item = (usize, usize, usize)>) -> usize {
    let mut any = false;
    let parts: usize = changes
        .map(|(id, rule, value)| {
            any = true;
            1 + (MAX_HEAD + id) + (MAX_HEAD + rule) + value
        })
        .sum();
    if any { MAX_HEAD + parts } else { 0 }
}

/// Builds the canonical encoding of the transaction with local number `txn` from the log.
pub(crate) fn encode_transaction(conn: &Connection, txn: i64) -> Result<Vec<u8>> {
    let (dev, first, saw, schema, hash, device): (i64, i64, Vec<u8>, i64, Vec<u8>, Vec<u8>) = conn
        .prepare_cached(
            "SELECT t.dev, t.first, t.saw, t.schema, t.hash, d.id
             FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev WHERE t.txn = ?1",
        )?
        .query_row([txn], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
    let mut writes = conn.prepare_cached(WRITES_OF_TRANSACTION)?;
    let writes = writes
        .query_map([txn], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut changes = conn.prepare_cached(
        "SELECT c.field, c.op, r.name, c.value FROM cairn_changes c
         LEFT JOIN cairn_rules r ON r.rule = c.rule
         WHERE c.dev = ?1 AND c.number = ?2 ORDER BY c.field",
    )?;
    let mut attachment_changes = conn.prepare_cached(ATTACHMENT_CHANGES_OF_WRITE)?;
    let mut e = Encoder::new();
    e.array(6);
    e.bytes(&device);
    e.integer(first);
    e.raw(&saw);
    e.integer(schema);
    e.bytes(&hash);
    e.array(writes.len());
    for (number, wall, count, write_kind, collection, key, on_delete) in writes {
        let rows = changes
            .query_map(params![dev, number], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let attachments = attachment_changes
            .query_map(params![dev, number], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        e.array(if attachments.is_empty() { 7 } else { 8 });
        e.integer(wall);
        e.integer(count);
        e.integer(write_kind);
        e.integer(collection);
        e.text(&key);
        e.integer(on_delete);
        e.array(rows.len());
        for (field, change_op, rule, value) in rows {
            e.array(4);
            e.integer(field);
            e.integer(change_op);
            match rule {
                Some(name) => e.text(&name),
                None => e.null(),
            }
            e.raw(&value);
        }
        if !attachments.is_empty() {
            e.array(attachments.len());
            for (id, rule, value) in attachments {
                e.array(3);
                e.text(&id);
                e.text(&rule);
                e.raw(&value);
            }
        }
    }
    Ok(e.into_bytes())
}

/// A write's attachment changes, in order of the id's bytes (`spec/storage.md` section 15.2):
/// SQLite compares text with `BINARY`, byte by byte.
pub(crate) const ATTACHMENT_CHANGES_OF_WRITE: &str =
    "SELECT a.id, r.name, a.value FROM cairn_attachment_changes a
     JOIN cairn_rules r ON r.rule = a.rule
     WHERE a.dev = ?1 AND a.number = ?2 ORDER BY a.id";

/// How many times quarantine or take-back moved transactions out of the log or back in
/// (`spec/storage.md` section 4.1, `logMoves`): a cursor of [`Database::entries_page`] given
/// before a move reads the log again from the start.
pub(crate) fn log_moves(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT value FROM cairn_meta WHERE name = 'logMoves'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Counts one move of transactions out of the log or back in, in the SQLite transaction that
/// makes it.
pub(crate) fn count_log_move(conn: &Connection) -> Result<()> {
    let moves = log_moves(conn)?;
    crate::database::set_meta(conn, "logMoves", moves.saturating_add(1))
}

impl Database {
    /// The change log entries this device holds that a device with `vector` lacks, in an order in
    /// which they can be applied (each after every entry it saw). All at once: for a large log,
    /// [`Database::entries_page`] gives them in parts.
    ///
    /// **Unstable**: for tests and experiments, until sync between devices is built in a
    /// later version. It may change or go in any version, without notice.
    ///
    /// Only with the core's `raw-entries` feature (which `sync` turns on): entries hold
    /// attachment keys and addresses, which no app-facing call gives (`spec/data-model.md`
    /// section 4.1).
    ///
    /// # Errors
    ///
    /// As [`Database::entries_page`].
    #[cfg(feature = "raw-entries")]
    pub fn entries_since(&self, vector: &BTreeMap<DeviceId, u64>) -> Result<Vec<Entry>> {
        Ok(self.entries_page(vector, None, usize::MAX)?.entries)
    }

    /// The entries [`Database::entries_since`] gives, a part at a time: those after `after` (from
    /// the first when `None`), in the same order, up to `max_bytes` of encodings in all. A part
    /// holds at least one entry when any is left, even one larger than `max_bytes`. Give its
    /// [`EntryPage::next`] for the next part, with the same `vector`. Entries written in between
    /// come in a later part, and none comes twice: if the log lost or took back transactions
    /// since the cursor was given (a quarantine, or a take-back, of `spec/storage.md` section
    /// 5.7), the next part looks through the whole log again, past what was given.
    ///
    /// **Unstable**, as [`Database::entries_since`] is.
    ///
    /// Only with the core's `raw-entries` feature (which `sync` turns on): entries hold
    /// attachment keys and addresses, which no app-facing call gives (`spec/data-model.md`
    /// section 4.1).
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails or the log does not match its stored digests.
    #[cfg(feature = "raw-entries")]
    pub fn entries_page(
        &self,
        vector: &BTreeMap<DeviceId, u64>,
        after: Option<EntryCursor>,
        max_bytes: usize,
    ) -> Result<EntryPage> {
        let mut given = BTreeMap::new();
        let mut start = 0;
        let moves = log_moves(&self.conn)?;
        if let Some(cursor) = after {
            // A transaction number is used again once the rows above it are gone, and a
            // transaction taken back gets a new one: start after the cursor only while the log
            // has not moved since and its row is the one given.
            let digest: Option<Vec<u8>> = self
                .conn
                .query_row(
                    "SELECT digest FROM cairn_transactions WHERE txn = ?1",
                    [cursor.txn],
                    |r| r.get(0),
                )
                .optional()?;
            if cursor.moves == moves && digest.as_deref() == Some(cursor.digest.as_slice()) {
                start = cursor.txn;
            }
            given = cursor.given;
        }
        let mut statement = self.conn.prepare_cached(
            "SELECT t.txn, t.last, t.digest, d.id FROM cairn_transactions t
             JOIN cairn_devices d ON d.dev = t.dev WHERE d.local = 0 AND t.txn > ?1
             ORDER BY t.txn",
        )?;
        let mut rows = statement.query([start])?;
        let mut entries = Vec::new();
        let mut total = 0_usize;
        let mut last_taken = None;
        while let Some(row) = rows.next()? {
            let (txn, last, digest, device) = (
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            );
            let id = DeviceId::try_from(device.as_slice()).ok();
            let held = id
                .and_then(|id| {
                    let asked = vector.get(&id).copied();
                    let sent = given.get(&id).copied();
                    asked.max(sent)
                })
                .unwrap_or(0);
            let last = u64::try_from(last).ok();
            if last.is_some_and(|last| last <= held) {
                continue;
            }
            let bytes = encode_transaction(&self.conn, txn)?;
            if Sha256::digest(&bytes).as_slice() != digest.as_slice() {
                return err(
                    ErrorKind::Storage,
                    format!("transaction {txn} does not match its stored digest"),
                );
            }
            // `last_taken` is `None` only before the first entry, which is always given.
            if total.saturating_add(bytes.len()) > max_bytes
                && let Some((txn, digest)) = last_taken
            {
                return Ok(EntryPage {
                    entries,
                    next: Some(EntryCursor {
                        txn,
                        digest,
                        moves,
                        given,
                    }),
                });
            }
            total = total.saturating_add(bytes.len());
            if let (Some(id), Some(last)) = (id, last) {
                given.insert(id, last);
            }
            last_taken = Some((txn, digest));
            entries.push(Entry { bytes });
        }
        Ok(EntryPage {
            entries,
            next: None,
        })
    }
}

/// The largest entry taken in: 4 MiB, the largest canonical transaction there may be
/// (`spec/sync.md` section 14). A larger one is refused before it is decoded, so that its
/// decoded form, some 32 bytes for each byte of a flat array, is never built.
pub(crate) const MAX_ENTRY_BYTES: usize = 4 << 20;

/// For tests: the entry `bytes` with its `saw` replaced by `saw`, less the entry's own device,
/// in deterministic order. The digest of a received entry is computed from its bytes, so the
/// result is a well-formed entry that claims to have seen what `saw` says.
#[cfg(test)]
pub(crate) fn with_saw(bytes: &[u8], saw: &BTreeMap<DeviceId, u64>) -> Vec<u8> {
    let mut walker = Walker::new(bytes);
    walker.head().expect("an array head");
    let device = walker.span().expect("the device id").to_vec();
    let first = walker.span().expect("`first`").to_vec();
    let old_saw = walker.span().expect("`saw`").len();
    let rest = &bytes[1 + device.len() + first.len() + old_saw..];
    let own = cbor::decode(&device).expect("the device id");
    let entries: Vec<(&DeviceId, &u64)> = saw
        .iter()
        .filter(|(id, _)| !matches!(&own, Item::Bytes(b) if b.as_slice() == id.as_slice()))
        .collect();
    let mut e = Encoder::new();
    e.array(6);
    e.raw(&device);
    e.raw(&first);
    // 16-byte keys have heads of one length: their order is the ids' order.
    e.map(entries.len());
    for (id, number) in entries {
        e.bytes(id);
        e.unsigned(*number);
    }
    let mut out = e.into_bytes();
    out.extend_from_slice(rest);
    out
}

/// The canonical encoding of the writes of `received` as a transaction of `device` from write
/// number `first` that saw `saw`, with the clock readings the writes have now.
#[cfg(feature = "sync")]
pub(super) fn encode_as(
    received: &Received,
    device: &DeviceId,
    first: u64,
    saw: &BTreeMap<DeviceId, u64>,
) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(6);
    e.bytes(device);
    e.unsigned(first);
    e.map(saw.len());
    for (id, &number) in saw {
        e.bytes(id);
        e.unsigned(number);
    }
    e.unsigned(received.schema.into());
    e.bytes(&received.hash);
    e.array(received.writes.len());
    for write in &received.writes {
        e.array(if write.attachments.is_empty() { 7 } else { 8 });
        e.integer(write.wall);
        e.integer(write.count);
        e.integer(write.kind);
        e.integer(write.collection);
        e.text(&write.key);
        e.integer(write.on_delete);
        e.array(write.changes.len());
        for change in &write.changes {
            e.array(4);
            e.integer(change.field);
            e.integer(change.op);
            match &change.rule {
                Some(name) => e.text(name),
                None => e.null(),
            }
            e.raw(&change.value);
        }
        if !write.attachments.is_empty() {
            e.array(write.attachments.len());
            for change in &write.attachments {
                e.array(3);
                e.text(&change.id);
                e.text(&change.rule);
                e.raw(&change.value);
            }
        }
    }
    e.into_bytes()
}

/// Decodes an entry and checks its encoding (check 1 of `spec/storage.md` section 5.5).
#[expect(
    clippy::too_many_lines,
    reason = "one pass over the canonical encoding, part by part"
)]
pub(super) fn decode(bytes: &[u8]) -> Result<Received> {
    if bytes.len() > MAX_ENTRY_BYTES {
        return Err(encoding(format!(
            "an entry of {} bytes, larger than the largest transaction ({MAX_ENTRY_BYTES} bytes)",
            bytes.len()
        )));
    }
    let item = cbor::decode(bytes).map_err(|e| encoding(format!("not deterministic CBOR: {e}")))?;
    let Item::Array(parts) = item else {
        return Err(encoding("a transaction is a CBOR array"));
    };
    let [device, first, saw, schema, hash, writes] = parts.as_slice() else {
        return Err(encoding("a transaction has six parts"));
    };
    let device: DeviceId = match device {
        Item::Bytes(b) => b.as_slice().try_into().ok(),
        _ => None,
    }
    .ok_or_else(|| encoding("the device id is 16 bytes"))?;
    let first = positive(first).ok_or_else(|| encoding("`first` is a write number from 1"))?;
    let Item::Map(pairs) = saw else {
        return Err(encoding("`saw` is a CBOR map"));
    };
    let mut seen = Vec::with_capacity(pairs.len());
    for (key, number) in pairs {
        let id: DeviceId = match key {
            Item::Bytes(b) => b.as_slice().try_into().ok(),
            _ => None,
        }
        .ok_or_else(|| encoding("`saw` maps 16-byte device ids"))?;
        let number =
            positive(number).ok_or_else(|| encoding("`saw` maps to write numbers from 1"))?;
        if id == device {
            return Err(encoding("`saw` holds the sending device's own id"));
        }
        seen.push((id, number));
    }
    let schema = positive(schema)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| encoding("`schema` is a version from 1"))?;
    let hash: [u8; 32] = match hash {
        Item::Bytes(b) => b.as_slice().try_into().ok(),
        _ => None,
    }
    .ok_or_else(|| encoding("`hash` is 32 bytes"))?;
    let Item::Array(write_items) = writes else {
        return Err(encoding("`writes` is a CBOR array"));
    };
    if write_items.is_empty() {
        return Err(encoding("a transaction has at least one write"));
    }
    let count = i64::try_from(write_items.len()).map_err(|_| encoding("too many writes"))?;
    let last = first
        .checked_add(count - 1)
        .ok_or_else(|| encoding("write numbers beyond 64 bits"))?;
    // The raw bytes of `saw` and of every value, as they arrived.
    let mut walker = Walker::new(bytes);
    walked(walker.head())?;
    walked(walker.skip())?;
    walked(walker.skip())?;
    let saw_bytes = walked(walker.span())?.to_vec();
    walked(walker.skip())?;
    walked(walker.skip())?;
    walked(walker.head())?;
    let mut out = Vec::with_capacity(write_items.len());
    for write in write_items {
        let Item::Array(fields) = write else {
            return Err(encoding("a write is a CBOR array"));
        };
        let (head, attachment_part) = match fields.as_slice() {
            [head @ .., attachments] if fields.len() == 8 => (head, Some(attachments)),
            head => (head, None),
        };
        let [wall, count, write_kind, collection, key, on_delete, changes] = head else {
            return Err(encoding(
                "a write has seven parts, or eight with attachment changes",
            ));
        };
        let int = |item: &Item, what: &str| {
            item.as_i64()
                .ok_or_else(|| encoding(format!("a write's {what} is a 64-bit integer")))
        };
        let Item::Text(key) = key else {
            return Err(encoding("a write's key is a text string"));
        };
        let Item::Array(change_items) = changes else {
            return Err(encoding("a write's changes are a CBOR array"));
        };
        walked(walker.head())?;
        for _ in 0..6 {
            walked(walker.skip())?;
        }
        walked(walker.head())?;
        let mut parsed = Vec::with_capacity(change_items.len());
        for change in change_items {
            let Item::Array(parts) = change else {
                return Err(encoding("a change is a CBOR array"));
            };
            let [field, change_op, rule, value] = parts.as_slice() else {
                return Err(encoding("a change has four parts"));
            };
            let field = id(field, "field id")?;
            if parsed
                .last()
                .is_some_and(|c: &ReceivedChange| c.field >= field)
            {
                return Err(encoding("changes are in order of field id, one per field"));
            }
            let rule = match rule {
                Item::Null => None,
                Item::Text(name) => Some(name.clone()),
                _ => return Err(encoding("a change's rule is a name or null")),
            };
            walked(walker.head())?;
            for _ in 0..3 {
                walked(walker.skip())?;
            }
            parsed.push(ReceivedChange {
                field,
                op: int(change_op, "operation")?,
                rule,
                value: walked(walker.span())?.to_vec(),
                item: value.clone(),
            });
        }
        let attachments = match attachment_part {
            Some(part) => decode_attachments(part, &mut walker)?,
            None => Vec::new(),
        };
        out.push(ReceivedWrite {
            wall: int(wall, "clock reading")?,
            count: int(count, "clock count")?,
            kind: int(write_kind, "kind")?,
            collection: id(collection, "collection id")?,
            key: key.clone(),
            on_delete: int(on_delete, "delete rule")?,
            changes: parsed,
            attachments,
        });
    }
    Ok(Received {
        device,
        first,
        last,
        saw: seen,
        saw_bytes,
        schema,
        hash,
        digest: Sha256::digest(bytes).into(),
        writes: out,
    })
}

/// A write's eighth part, its attachment changes, checked for its encoding (check 1 of
/// `spec/storage.md` section 15.2): a non-empty array of `[id, rule, value]`, ids text strings in
/// strictly increasing order of their bytes, rules text strings. `walker` stands at the part.
fn decode_attachments(part: &Item, walker: &mut Walker<'_>) -> Result<Vec<ReceivedAttachment>> {
    let Item::Array(items) = part else {
        return Err(encoding("a write's attachment changes are a CBOR array"));
    };
    if items.is_empty() {
        return Err(encoding(
            "a write without attachment changes has seven parts, not an empty eighth",
        ));
    }
    walked(walker.head())?;
    let mut out: Vec<ReceivedAttachment> = Vec::with_capacity(items.len());
    for item in items {
        let Item::Array(parts) = item else {
            return Err(encoding("an attachment change is a CBOR array"));
        };
        let [Item::Text(id), Item::Text(rule), value] = parts.as_slice() else {
            return Err(encoding(
                "an attachment change has three parts: a text id, a text rule and a value",
            ));
        };
        if out.last().is_some_and(|a| a.id.as_bytes() >= id.as_bytes()) {
            return Err(encoding(
                "attachment changes are in order of id, one per attachment",
            ));
        }
        walked(walker.head())?;
        walked(walker.skip())?;
        walked(walker.skip())?;
        out.push(ReceivedAttachment {
            id: id.clone(),
            rule: rule.clone(),
            value: walked(walker.span())?.to_vec(),
            item: value.clone(),
        });
    }
    Ok(out)
}

/// A collection or field id: ids start at 1, so a smaller one names nothing any version has.
fn id(item: &Item, what: &str) -> Result<i64> {
    positive(item).ok_or_else(|| encoding(format!("a {what} is a whole number from 1 to 2^63 - 1")))
}

/// A whole number from 1 that fits a signed 64-bit integer.
pub(super) fn positive(item: &Item) -> Option<i64> {
    match item {
        Item::Unsigned(n) if *n >= 1 => i64::try_from(*n).ok(),
        _ => None,
    }
}

/// A step of the [`Walker`] over bytes already decoded once: an error there is still the
/// entry's encoding's.
pub(super) fn walked<T>(result: std::result::Result<T, DecodeError>) -> Result<T> {
    result.map_err(|e| encoding(e.to_string()))
}
