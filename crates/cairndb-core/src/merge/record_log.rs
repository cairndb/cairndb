//! A record's writes as the change log holds them, in write order, and what each write saw
//! (`spec/storage.md` sections 5.2 to 5.4, `spec/merge-rules.md` sections 3.3 and 4).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use rusqlite::{Connection, params};

use crate::attachment::AttachmentManifest;
use crate::encoding::cbor::{self, Item};
use crate::error::{Error, ErrorKind, Result};
use crate::platform::DeviceId;
use crate::schema::chain::{CollectionId, FieldId};

/// One change of a write: what it does to one field.
#[derive(Clone, Debug)]
pub(crate) struct LogChange {
    /// The operation (`storage::op`).
    pub op: i64,
    /// The rule's name, for op 1 changes to value fields.
    pub rule: Option<String>,
    /// The value, deterministic CBOR, as stored.
    pub value: Vec<u8>,
    /// The schema version the change counts as made under: its transaction's, or a
    /// migration step's (`spec/storage.md` section 13).
    pub made: u32,
    /// For a step's output: the step's version and its place in that version's `migrate` list.
    pub step: Option<(u32, u32)>,
}

/// One write of a record.
#[derive(Clone, Debug)]
pub(crate) struct LogWrite {
    /// The local number of the device that made it.
    pub dev: i64,
    /// Its write number.
    pub number: i64,
    /// The id of the device that made it.
    pub device: DeviceId,
    /// Its clock reading.
    pub wall: i64,
    pub count: i64,
    /// Its kind (`storage::kind`): as stored, or in its shape at a newer version, translated by
    /// migrations (kinds 6 to 8).
    pub kind: i64,
    /// Its kind as `cairn_writes` stores it.
    pub stored_kind: i64,
    /// The delete rule its schema version gave the collection (1, 2 or 3).
    pub on_delete: i64,
    /// The schema version its transaction was made under.
    pub schema: u32,
    /// The local number of its transaction.
    pub txn: i64,
    /// Its changes, by field id.
    pub changes: BTreeMap<FieldId, LogChange>,
    /// Its attachment changes, by attachment id (`spec/storage.md` section 15.2). Migrations
    /// leave them as stored.
    pub attachments: BTreeMap<String, LogAttachment>,
}

/// One attachment change of a write: a put or a removal of one attachment id.
#[derive(Clone, Debug)]
pub(crate) struct LogAttachment {
    /// The rule's name: `keepBoth` or `lastWins`.
    pub rule: String,
    /// The attachment as the log holds it; `None` for a removal. Shared, so that a copy of
    /// the write (a migration's translation) does not copy its key.
    pub value: Option<Rc<AttachmentManifest>>,
}

impl LogWrite {
    /// The write order of `spec/merge-rules.md` section 3.3: clock reading, then device id,
    /// then write number.
    pub fn order(&self, other: &Self) -> Ordering {
        // A device's writes have increasing readings, but a faulty one could send two with the
        // same reading: the write number then decides, the same on every device, rather than
        // the order SQLite gives the rows in.
        (self.wall, self.count, self.device, self.number).cmp(&(
            other.wall,
            other.count,
            other.device,
            other.number,
        ))
    }
}

/// A record's writes, in write order, with the version vector of each transaction.
pub(crate) struct RecordLog {
    pub writes: Vec<LogWrite>,
    /// What each transaction saw: by local transaction number, the highest write number held
    /// of each other device (by local device number).
    vectors: HashMap<i64, HashMap<i64, i64>>,
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

/// Reads a stored `saw` vector: device ids mapped to local device numbers.
pub(crate) fn read_vector(
    bytes: &[u8],
    devs: &HashMap<DeviceId, i64>,
) -> Result<HashMap<i64, i64>> {
    let Ok(Item::Map(pairs)) = cbor::decode(bytes) else {
        return Err(corrupt("a `saw` vector that is not a CBOR map"));
    };
    let mut out = HashMap::with_capacity(pairs.len());
    for (key, number) in pairs {
        let (Item::Bytes(id), Some(number)) = (key, number.as_i64()) else {
            return Err(corrupt("a `saw` vector with a malformed entry"));
        };
        let id: DeviceId = id
            .try_into()
            .map_err(|_| corrupt("a `saw` vector with a device id that is not 16 bytes"))?;
        let dev = devs
            .get(&id)
            .ok_or_else(|| corrupt("a `saw` vector naming an unknown device"))?;
        out.insert(*dev, number);
    }
    Ok(out)
}

/// Every device this database knows: id to local number.
pub(crate) fn device_numbers(conn: &Connection) -> Result<HashMap<DeviceId, i64>> {
    let mut statement = conn.prepare_cached("SELECT dev, id FROM cairn_devices")?;
    let rows = statement.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
    let mut out = HashMap::new();
    for row in rows {
        let (dev, id) = row?;
        let id: DeviceId = id
            .try_into()
            .map_err(|_| corrupt("a device id that is not 16 bytes"))?;
        out.insert(id, dev);
    }
    Ok(out)
}

impl RecordLog {
    /// Loads every write of one record.
    pub fn load(conn: &Connection, collection: CollectionId, key: &str) -> Result<Self> {
        let devs = device_numbers(conn)?;
        let ids: HashMap<i64, DeviceId> = devs.iter().map(|(id, dev)| (*dev, *id)).collect();
        let mut statement = conn.prepare_cached(
            "SELECT w.dev, w.number, w.wall, w.count, w.kind, w.onDelete, t.schema, t.txn, t.saw
             FROM cairn_writes w JOIN cairn_transactions t ON t.txn = w.txn
             WHERE w.collection = ?1 AND w.key = ?2",
        )?;
        let mut rows = statement.query(params![collection, key])?;
        let mut writes = Vec::new();
        let mut vectors = HashMap::new();
        let mut index: HashMap<(i64, i64), usize> = HashMap::new();
        while let Some(row) = rows.next()? {
            let dev: i64 = row.get(0)?;
            let number: i64 = row.get(1)?;
            let txn: i64 = row.get(7)?;
            if let std::collections::hash_map::Entry::Vacant(entry) = vectors.entry(txn) {
                let saw: Vec<u8> = row.get(8)?;
                entry.insert(read_vector(&saw, &devs)?);
            }
            let schema: i64 = row.get(6)?;
            index.insert((dev, number), writes.len());
            writes.push(LogWrite {
                dev,
                number,
                device: *ids
                    .get(&dev)
                    .ok_or_else(|| corrupt("a write of an unknown device"))?,
                wall: row.get(2)?,
                count: row.get(3)?,
                kind: row.get(4)?,
                stored_kind: row.get(4)?,
                on_delete: row.get(5)?,
                schema: u32::try_from(schema)
                    .map_err(|_| corrupt("a schema version beyond 32 bits"))?,
                txn,
                changes: BTreeMap::new(),
                attachments: BTreeMap::new(),
            });
        }
        drop(rows);
        let mut statement = conn.prepare_cached(
            "SELECT c.dev, c.number, c.field, c.op, r.name, c.value
             FROM cairn_changes c
             JOIN cairn_writes w ON w.dev = c.dev AND w.number = c.number
             LEFT JOIN cairn_rules r ON r.rule = c.rule
             WHERE w.collection = ?1 AND w.key = ?2",
        )?;
        let mut rows = statement.query(params![collection, key])?;
        while let Some(row) = rows.next()? {
            let at = index
                .get(&(row.get(0)?, row.get(1)?))
                .copied()
                .ok_or_else(|| corrupt("a change without its write"))?;
            let made = writes[at].schema;
            writes[at].changes.insert(
                row.get(2)?,
                LogChange {
                    op: row.get(3)?,
                    rule: row.get(4)?,
                    value: row.get(5)?,
                    made,
                    step: None,
                },
            );
        }
        drop(rows);
        let mut statement = conn.prepare_cached(
            "SELECT a.dev, a.number, a.id, r.name, a.value
             FROM cairn_attachment_changes a
             JOIN cairn_writes w ON w.dev = a.dev AND w.number = a.number
             JOIN cairn_rules r ON r.rule = a.rule
             WHERE w.collection = ?1 AND w.key = ?2",
        )?;
        let mut rows = statement.query(params![collection, key])?;
        while let Some(row) = rows.next()? {
            let at = index
                .get(&(row.get(0)?, row.get(1)?))
                .copied()
                .ok_or_else(|| corrupt("an attachment change without its write"))?;
            let bytes: Vec<u8> = row.get(4)?;
            let value = AttachmentManifest::from_stored(&bytes)?.map(Rc::new);
            writes[at].attachments.insert(
                row.get(2)?,
                LogAttachment {
                    rule: row.get(3)?,
                    value,
                },
            );
        }
        writes.sort_by(LogWrite::order);
        Ok(Self { writes, vectors })
    }

    /// The writes among `candidates` that no other write among them saw, in the order given.
    /// Equal to filtering with [`Self::saw`], in time linear in the writes and devices: it
    /// keeps, for each device, the highest write number of it that some candidate saw.
    pub fn unseen(&self, candidates: &[usize]) -> Vec<usize> {
        let mut seen_up_to: HashMap<i64, i64> = HashMap::new();
        let mut raise = |dev: i64, number: i64| {
            let entry = seen_up_to.entry(dev).or_insert(number);
            *entry = (*entry).max(number);
        };
        for &o in candidates {
            let o = &self.writes[o];
            raise(o.dev, o.number - 1);
            if let Some(vector) = self.vectors.get(&o.txn) {
                for (&dev, &held) in vector {
                    if dev != o.dev {
                        raise(dev, held);
                    }
                }
            }
        }
        let unseen: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&w| {
                let w = &self.writes[w];
                seen_up_to.get(&w.dev).is_none_or(|&up_to| w.number > up_to)
            })
            .collect();
        debug_assert!(
            candidates.len() > 64
                || unseen
                    == candidates
                        .iter()
                        .copied()
                        .filter(|&w| !candidates.iter().any(|&o| o != w && self.saw(o, w)))
                        .collect::<Vec<_>>(),
            "the linear count of current versions differs from the definition"
        );
        unseen
    }

    /// Whether write `a` saw write `b` (`spec/storage.md` section 5.4).
    pub fn saw(&self, a: usize, b: usize) -> bool {
        let (a, b) = (&self.writes[a], &self.writes[b]);
        if a.dev == b.dev {
            return b.number < a.number;
        }
        self.vectors
            .get(&a.txn)
            .and_then(|v| v.get(&b.dev))
            .is_some_and(|&held| b.number <= held)
    }
}
