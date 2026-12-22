//! A record's writes as the change log holds them, in write order, and what each write saw
//! (`spec/storage.md` sections 5.2 to 5.4, `spec/merge-rules.md` sections 3.3 and 4).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    /// How many times what a write saw was looked at, for tests.
    #[cfg(test)]
    pub looks: std::cell::Cell<u64>,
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
        Ok(Self {
            writes,
            vectors,
            #[cfg(test)]
            looks: std::cell::Cell::new(0),
        })
    }

    /// The writes among `candidates` that no other write among them saw, in the order given.
    pub fn unseen(&self, candidates: &[usize]) -> Vec<usize> {
        self.unseen_by(candidates, candidates)
    }

    /// The writes in `of` that no write in `by` saw, in the order given. Equal to filtering with
    /// [`Self::saw`], in time linear in the two lists and the vectors of the transactions of
    /// `by`: it keeps, for each device, the highest write number of it that some write in `by`
    /// saw. No write sees itself, so the two lists may share writes.
    pub fn unseen_by(&self, of: &[usize], by: &[usize]) -> Vec<usize> {
        // Only the devices of `of` matter: a vector that names many others costs nothing more.
        let mut seen_up_to: HashMap<i64, i64> =
            of.iter().map(|&w| (self.writes[w].dev, i64::MIN)).collect();
        // A transaction's writes share its vector: it is read once.
        let mut read: HashSet<i64> = HashSet::new();
        for &x in by {
            self.look();
            let x = &self.writes[x];
            if let Some(up_to) = seen_up_to.get_mut(&x.dev) {
                *up_to = (*up_to).max(x.number - 1);
            }
            if !read.insert(x.txn) {
                continue;
            }
            let Some(vector) = self.vectors.get(&x.txn) else {
                continue;
            };
            if vector.len() <= seen_up_to.len() {
                for (dev, &held) in vector.iter().filter(|(dev, _)| **dev != x.dev) {
                    self.look();
                    if let Some(up_to) = seen_up_to.get_mut(dev) {
                        *up_to = (*up_to).max(held);
                    }
                }
            } else {
                for (dev, up_to) in seen_up_to.iter_mut().filter(|(dev, _)| **dev != x.dev) {
                    self.look();
                    if let Some(&held) = vector.get(dev) {
                        *up_to = (*up_to).max(held);
                    }
                }
            }
        }
        let unseen: Vec<usize> = of
            .iter()
            .copied()
            .filter(|&w| {
                let w = &self.writes[w];
                w.number > seen_up_to[&w.dev]
            })
            .collect();
        debug_assert!(
            of.len().max(by.len()) > 64 || unseen == self.unseen_by_definition(of, by),
            "the linear count of unseen writes differs from the definition"
        );
        unseen
    }

    /// [`Self::unseen_by`] as it is defined, one pair of writes at a time: what checks it.
    fn unseen_by_definition(&self, of: &[usize], by: &[usize]) -> Vec<usize> {
        of.iter()
            .copied()
            .filter(|&w| !by.iter().any(|&x| self.has_seen(x, w)))
            .collect()
    }

    /// Whether write `a` saw write `b` (`spec/storage.md` section 5.4).
    pub fn saw(&self, a: usize, b: usize) -> bool {
        self.look();
        self.has_seen(a, b)
    }

    fn has_seen(&self, a: usize, b: usize) -> bool {
        let (a, b) = (&self.writes[a], &self.writes[b]);
        if a.dev == b.dev {
            return b.number < a.number;
        }
        self.vectors
            .get(&a.txn)
            .and_then(|v| v.get(&b.dev))
            .is_some_and(|&held| b.number <= held)
    }

    /// Counts one look at what a write saw, for tests.
    #[inline]
    #[cfg_attr(
        not(test),
        allow(clippy::unused_self, reason = "it counts in tests only")
    )]
    fn look(&self) {
        #[cfg(test)]
        self.looks.set(self.looks.get() + 1);
    }

    /// A log made by hand, its writes in write order, for tests.
    #[cfg(test)]
    pub fn of(writes: Vec<LogWrite>, vectors: HashMap<i64, HashMap<i64, i64>>) -> Self {
        assert!(writes.is_sorted_by(|a, b| a.order(b) == Ordering::Less));
        Self {
            writes,
            vectors,
            looks: std::cell::Cell::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::kind;
    use crate::test_random::Random;

    /// A random log: each device's writes in transactions of one to four, each transaction
    /// with a vector of what it may have seen of the others. The vectors need not be closed:
    /// what is compared does not rely on it.
    fn random_log(rng: &mut Random, count: usize) -> RecordLog {
        let devices = 1 + rng.below(6);
        let mut held = vec![0_i64; devices];
        let mut writes = Vec::new();
        let mut vectors = HashMap::new();
        for txn in 0.. {
            if writes.len() >= count {
                break;
            }
            let dev = rng.below(devices);
            let mut vector = HashMap::new();
            for (other, &number) in held.iter().enumerate() {
                if other != dev && number > 0 && rng.chance(60) {
                    let seen = 1 + rng.below(usize::try_from(number).unwrap());
                    vector.insert(i64::try_from(other).unwrap(), i64::try_from(seen).unwrap());
                }
            }
            // Devices that wrote nothing to this record.
            for other in 100..100 + rng.below(8) {
                vector.insert(i64::try_from(other).unwrap(), 5);
            }
            vectors.insert(txn, vector);
            for _ in 0..=rng.below(4) {
                held[dev] += 1;
                writes.push(LogWrite {
                    dev: i64::try_from(dev).unwrap(),
                    number: held[dev],
                    device: [u8::try_from(dev).unwrap(); 16],
                    wall: i64::try_from(writes.len()).unwrap(),
                    count: 0,
                    kind: kind::UPDATE,
                    stored_kind: kind::UPDATE,
                    on_delete: 1,
                    schema: 1,
                    txn,
                    changes: BTreeMap::new(),
                    attachments: BTreeMap::new(),
                });
            }
        }
        RecordLog::of(writes, vectors)
    }

    #[test]
    fn unseen_writes_are_those_of_the_definition() {
        let mut rng = Random(7);
        for case in 0..2_000 {
            let count = 1 + rng.below(150);
            let log = random_log(&mut rng, count);
            let percent = [10, 50, 100][rng.below(3)];
            let mut some = || -> Vec<usize> {
                (0..log.writes.len())
                    .filter(|_| rng.chance(percent))
                    .collect()
            };
            let (of, by) = (some(), some());
            assert_eq!(
                log.unseen_by(&of, &by),
                log.unseen_by_definition(&of, &by),
                "case {case}"
            );
            assert_eq!(
                log.unseen(&of),
                log.unseen_by_definition(&of, &of),
                "case {case}"
            );
        }
    }
}
