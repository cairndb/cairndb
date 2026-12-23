//! A record's writes as the change log holds them, in write order, and what each write saw
//! (`spec/storage.md` sections 5.2 to 5.4, `spec/merge-rules.md` sections 3.3 and 4).

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use rusqlite::{Connection, params};

use crate::attachment::AttachmentManifest;
use crate::encoding::cbor::{self, Item};
use crate::error::{Error, ErrorKind, Result};
use crate::platform::DeviceId;
use crate::schema::chain::{CollectionId, FieldId};
use crate::sort::{sort, sort_by, sort_by_key};

/// One change of a write: what it does to one field.
#[derive(Clone, Debug)]
pub(crate) struct LogChange {
    /// The operation (`storage::op`).
    pub op: i64,
    /// The rule's name, for op 1 changes to value fields.
    pub rule: Option<String>,
    /// The value, deterministic CBOR, as stored. For a step's output that is not kept with
    /// its write, what stands for it ([`crate::migrate::stand_in`]).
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

/// A set of a record's writes that holds, of each device, every write up to one: the number of
/// that last write by local device number, in their order. What a write saw is such a set
/// (`spec/storage.md` section 5.4), and so is what several writes all saw, or any of them, so
/// a few numbers name each exactly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Prefix(Vec<(i64, i64)>);

impl Prefix {
    /// The number of the last write of device `dev` in the set, or 0.
    pub fn up_to(&self, dev: i64) -> i64 {
        self.0
            .binary_search_by_key(&dev, |&(d, _)| d)
            .map_or(0, |i| self.0[i].1)
    }

    /// The last write of each device, as (local device number, write number).
    pub fn last(&self) -> &[(i64, i64)] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds `write`, and with it the writes of its device before it.
    pub fn add(&mut self, write: &LogWrite) {
        self.up_to_at_least(write.dev, write.number);
    }

    /// Adds every write of `other`.
    pub fn raise(&mut self, other: &Self) {
        for &(dev, number) in &other.0 {
            self.up_to_at_least(dev, number);
        }
    }

    fn up_to_at_least(&mut self, dev: i64, number: i64) {
        match self.0.binary_search_by_key(&dev, |&(d, _)| d) {
            Ok(i) => self.0[i].1 = self.0[i].1.max(number),
            Err(i) => self.0.insert(i, (dev, number)),
        }
    }

    /// Whether the set holds `write`.
    pub fn holds(&self, write: &LogWrite) -> bool {
        write.number <= self.up_to(write.dev)
    }
}

/// A record's writes, in write order, with the version vector of each transaction.
pub(crate) struct RecordLog {
    pub writes: Vec<LogWrite>,
    /// The numbers of each device's writes, in order, with their places in `writes`.
    by_device: BTreeMap<i64, Vec<(i64, usize)>>,
    /// What each transaction saw: by local transaction number, the highest write number held
    /// of each other device (by local device number).
    vectors: HashMap<i64, HashMap<i64, i64>>,
    /// See [`Self::order`], once asked for.
    order: OnceCell<Order>,
    /// How many times what a write saw was looked at, for tests.
    #[cfg(test)]
    pub looks: std::cell::Cell<u64>,
}

/// A record's writes in an order that puts each after every write it saw.
struct Order {
    writes: Vec<usize>,
    /// The place of each write in `writes`.
    places: Vec<usize>,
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

/// The numbers of each device's writes, in order, with their places in `writes`.
fn by_device(writes: &[LogWrite]) -> BTreeMap<i64, Vec<(i64, usize)>> {
    let mut out: BTreeMap<i64, Vec<(i64, usize)>> = BTreeMap::new();
    for (w, write) in writes.iter().enumerate() {
        out.entry(write.dev).or_default().push((write.number, w));
    }
    for numbers in out.values_mut() {
        sort(numbers);
    }
    out
}

/// The writes of record `?2` of collection `?1`, each with its transaction.
pub(crate) const WRITES_OF_RECORD: &str =
    "SELECT w.dev, w.number, w.wall, w.count, w.kind, w.onDelete, t.schema, t.txn, t.saw
     FROM cairn_writes w JOIN cairn_transactions t ON t.txn = w.txn
     WHERE w.collection = ?1 AND w.key = ?2";

impl RecordLog {
    /// Loads every write of one record.
    pub fn load(conn: &Connection, collection: CollectionId, key: &str) -> Result<Self> {
        let devs = device_numbers(conn)?;
        let ids: HashMap<i64, DeviceId> = devs.iter().map(|(id, dev)| (*dev, *id)).collect();
        let mut statement = conn.prepare_cached(WRITES_OF_RECORD)?;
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
        sort_by(&mut writes, LogWrite::order);
        Ok(Self {
            by_device: by_device(&writes),
            writes,
            vectors,
            order: OnceCell::new(),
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

    /// Whether each write saw every one before it in write order. Seeing the one before it is
    /// not enough: a faulty device's write may leave out what that one had seen.
    pub fn is_chain(&self) -> bool {
        let mut last: BTreeMap<i64, i64> = BTreeMap::new();
        self.writes.iter().enumerate().all(|(w, write)| {
            let saw_all = (last.iter()).all(|(&dev, &number)| number <= self.seen_of(w, dev));
            let number = last.entry(write.dev).or_default();
            *number = (*number).max(write.number);
            saw_all
        })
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

    /// The highest write number of each other device that write `w` saw, by local device number.
    pub fn saw_of_others(&self, w: usize) -> impl Iterator<Item = (i64, i64)> {
        self.look();
        let write = &self.writes[w];
        self.vectors
            .get(&write.txn)
            .into_iter()
            .flatten()
            .map(|(&dev, &held)| (dev, held))
            .filter(|&(dev, _)| dev != write.dev)
    }

    /// The highest write number of device `dev` that write `w` saw, or 0.
    pub fn seen_of(&self, w: usize, dev: i64) -> i64 {
        self.look();
        let write = &self.writes[w];
        if write.dev == dev {
            return write.number - 1;
        }
        self.vectors
            .get(&write.txn)
            .and_then(|v| v.get(&dev))
            .copied()
            .unwrap_or(0)
    }

    /// The set that holds, of each device, its writes up to the number `up_to` gives for it.
    fn prefix(&self, up_to: impl Fn(i64) -> i64) -> Prefix {
        Prefix(
            self.by_device
                .iter()
                .filter_map(|(&dev, numbers)| {
                    let up_to = up_to(dev);
                    let count = numbers.partition_point(|&(number, _)| number <= up_to);
                    Some((dev, numbers.get(count.checked_sub(1)?)?.0))
                })
                .collect(),
        )
    }

    /// Every write of the record.
    pub fn whole(&self) -> Prefix {
        self.prefix(|_| i64::MAX)
    }

    /// The writes that write `w` saw.
    pub fn past(&self, w: usize) -> Prefix {
        self.prefix(|dev| self.seen_of(w, dev))
    }

    /// The writes that any write in `by` saw.
    pub fn seen_by_any(&self, by: &[usize]) -> Prefix {
        let mut up_to: HashMap<i64, i64> = HashMap::new();
        // A transaction's writes share its vector: it is read once.
        let mut read: HashSet<i64> = HashSet::new();
        for &w in by {
            let write = &self.writes[w];
            let own = up_to.entry(write.dev).or_default();
            *own = (*own).max(write.number - 1);
            if read.insert(write.txn) {
                for (dev, held) in self.saw_of_others(w) {
                    let seen = up_to.entry(dev).or_default();
                    *seen = (*seen).max(held);
                }
            }
        }
        self.prefix(|dev| up_to.get(&dev).copied().unwrap_or(0))
    }

    /// The writes in an order that puts each after every write it saw, whatever the clocks say.
    pub fn in_causal_order(&self) -> &[usize] {
        &self.order().writes
    }

    /// The order this device took the writes in. A transaction is taken in only once all it saw
    /// is held, so each comes after the writes it saw. The exceptions follow a start again from
    /// a snapshot (`spec/storage.md` section 5.9): this device's originals that come back after
    /// writes that saw them, and own transactions that an earlier version made again without
    /// a new place in the log. Then the writes are put in order by what they saw.
    fn order(&self) -> &Order {
        self.order.get_or_init(|| {
            let mut writes: Vec<usize> = (0..self.writes.len()).collect();
            sort_by_key(&mut writes, |&w| {
                (self.writes[w].txn, self.writes[w].number)
            });
            // How many writes of each device came so far.
            let mut came: HashMap<i64, usize> = HashMap::new();
            let ordered = writes.iter().all(|&w| {
                let after = self.comes_after(w, &came);
                *came.entry(self.writes[w].dev).or_default() += 1;
                after
            });
            if !ordered {
                writes = self.ordered_by_what_they_saw();
            }
            let mut places = vec![0; writes.len()];
            for (place, &w) in writes.iter().enumerate() {
                places[w] = place;
            }
            Order { writes, places }
        })
    }

    /// Whether every write that `w` saw is among those that `came`: so many of each device.
    fn comes_after(&self, w: usize, came: &HashMap<i64, usize>) -> bool {
        let write = &self.writes[w];
        let all = |dev: i64, up_to: i64| {
            self.by_device.get(&dev).is_none_or(|numbers| {
                numbers.partition_point(|&(number, _)| number <= up_to)
                    <= came.get(&dev).copied().unwrap_or(0)
            })
        };
        all(write.dev, write.number - 1) && self.saw_of_others(w).all(|(dev, held)| all(dev, held))
    }

    fn ordered_by_what_they_saw(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.writes.len());
        let mut came: HashMap<i64, usize> = HashMap::new();
        loop {
            let before = out.len();
            for (&dev, numbers) in &self.by_device {
                let mut next = came.get(&dev).copied().unwrap_or(0);
                while let Some(&(_, w)) = numbers.get(next)
                    && self.comes_after(w, &came)
                {
                    out.push(w);
                    next += 1;
                    came.insert(dev, next);
                }
            }
            if out.len() == before {
                break;
            }
        }
        // None is left, unless writes saw one another, which no log can hold.
        for (dev, numbers) in &self.by_device {
            let next = came.get(dev).copied().unwrap_or(0);
            out.extend(numbers[next..].iter().map(|&(_, w)| w));
        }
        out
    }

    /// The writes of `set` that `fewer`, a set within it, lacks, each after those it saw;
    /// `None` if `fewer` is not within it or lacks more than `most`.
    pub fn lacking(&self, fewer: &Prefix, set: &Prefix, most: usize) -> Option<Vec<usize>> {
        if fewer.0.iter().any(|&(dev, number)| set.up_to(dev) < number) {
            return None;
        }
        let mut out = Vec::new();
        for &(dev, up_to) in &set.0 {
            let from = fewer.up_to(dev);
            if from == up_to {
                continue;
            }
            let numbers = self.by_device.get(&dev)?;
            let first = numbers.partition_point(|&(number, _)| number <= from);
            let lacks = numbers[first..].iter().take_while(|&&(n, _)| n <= up_to);
            for &(_, w) in lacks {
                if out.len() == most {
                    return None;
                }
                out.push(w);
            }
        }
        sort_by_key(&mut out, |&w| self.order().places[w]);
        Some(out)
    }

    /// The place of the write of `set` that comes last in [`Self::in_causal_order`]: no other
    /// write of the set saw it. `None` for the empty set.
    pub fn last_taken(&self, set: &Prefix) -> Option<usize> {
        set.0
            .iter()
            .filter_map(|&(dev, number)| self.place(dev, number))
            .max_by_key(|&w| self.order().places[w])
    }

    /// `set` without the write `w`, the last of its device in it.
    pub fn without(&self, set: &Prefix, w: usize) -> Prefix {
        let write = &self.writes[w];
        let before = self.by_device[&write.dev]
            .partition_point(|&(number, _)| number < write.number)
            .checked_sub(1)
            .map(|i| self.by_device[&write.dev][i].0);
        let mut out = set.clone();
        if let Ok(i) = out.0.binary_search_by_key(&write.dev, |&(d, _)| d) {
            match before {
                Some(number) => out.0[i].1 = number,
                None => {
                    out.0.remove(i);
                }
            }
        }
        out
    }

    /// The writes of device `dev` numbered above `after` and up to `up_to`, as their places
    /// among the device's writes ([`Self::of_device`]).
    pub fn between(&self, dev: i64, after: i64, up_to: i64) -> Range<usize> {
        let Some(numbers) = self.by_device.get(&dev) else {
            return 0..0;
        };
        let place = |last: i64| numbers.partition_point(|&(number, _)| number <= last);
        place(after)..place(up_to)
    }

    /// The write at `place` among the writes of device `dev`, by number.
    pub fn of_device(&self, dev: i64, place: usize) -> Option<usize> {
        Some(self.by_device.get(&dev)?.get(place)?.1)
    }

    /// The place of write `number` of device `dev`.
    pub fn place(&self, dev: i64, number: i64) -> Option<usize> {
        let numbers = self.by_device.get(&dev)?;
        let i = numbers.binary_search_by_key(&number, |&(n, _)| n).ok()?;
        Some(numbers[i].1)
    }

    /// The writes of `set`, in write order.
    pub fn members(&self, set: &Prefix) -> Vec<usize> {
        (0..self.writes.len())
            .filter(|&w| set.holds(&self.writes[w]))
            .collect()
    }

    /// The writes of `within` that every write in `by` saw.
    pub fn seen_by_all(&self, within: &Prefix, by: &[usize]) -> Prefix {
        self.prefix(|dev| {
            by.iter()
                .map(|&w| self.seen_of(w, dev))
                .fold(within.up_to(dev), i64::min)
        })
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
            by_device: by_device(&writes),
            writes,
            vectors,
            order: OnceCell::new(),
            looks: std::cell::Cell::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::rounds::Rounds;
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
            // Those up to what one or two writes both saw, as the base of a conflict needs.
            let both: Vec<usize> = (0..=rng.below(2)).map(|_| rng.below(count)).collect();
            let within = log.seen_by_all(&log.whole(), &both);
            let below: Vec<usize> = (of.iter().copied())
                .filter(|&w| both.iter().all(|&x| log.has_seen(x, w)))
                .collect();
            assert!(below.iter().all(|&w| within.holds(&log.writes[w])));
            assert_eq!(
                Rounds::new(&log, &of).current(&within),
                log.unseen_by_definition(&below, &below),
                "case {case}"
            );
        }
    }
}
