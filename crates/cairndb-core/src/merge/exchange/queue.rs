//! The order received entries are tried in: each once this device holds what it needs, its
//! sender's write before it and what its `saw` names, so that each is tried once.

use std::collections::{BTreeMap, HashMap, VecDeque};

use rusqlite::OptionalExtension;

use crate::database::Database;
use crate::error::Result;
use crate::platform::DeviceId;

/// The entries of one `apply` call and what they wait for.
pub(super) struct Queue {
    /// This device's `held`, by device, as read or as taken in during the call.
    pub(super) held: HashMap<DeviceId, i64>,
    /// Whether this device refuses each sender, as read.
    pub(super) refused: HashMap<DeviceId, bool>,
    /// Each entry's needs: its sender's write before it, then what its `saw` names.
    pub(super) needs: Vec<Vec<(DeviceId, i64)>>,
    /// The first need of each entry not yet known to be held.
    pub(super) next: Vec<usize>,
    /// Whether each entry is in, or has been through, `ready`.
    pub(super) queued: Vec<bool>,
    /// By device, then by write number: the entries waiting for that write.
    pub(super) waiting: HashMap<DeviceId, BTreeMap<i64, Vec<usize>>>,
    /// By sender: its entries not ready, which a refusal of the sender makes ready.
    pub(super) unready: HashMap<DeviceId, Vec<usize>>,
    /// The entries to try, in order.
    pub(super) ready: VecDeque<usize>,
}

impl Queue {
    pub(super) fn new(entries: usize) -> Self {
        Self {
            held: HashMap::new(),
            refused: HashMap::new(),
            needs: vec![Vec::new(); entries],
            next: vec![0; entries],
            queued: vec![false; entries],
            waiting: HashMap::new(),
            unready: HashMap::new(),
            ready: VecDeque::new(),
        }
    }

    /// The order entry `index` is tried in among others ready at once: by sender, then by
    /// `first`, then by its place in the list, which decides only between two entries of one
    /// sender with the same `first` (a fork: the first one taken in stays, `spec/storage.md`
    /// section 5.5). Its first need is its sender's write before it.
    pub(super) fn order(&self, index: usize) -> (DeviceId, i64, usize) {
        let (device, before) = self.needs[index][0];
        (device, before, index)
    }

    /// Takes out the entries waiting for writes of `device` up to `last`, now held.
    pub(super) fn met(&mut self, device: DeviceId, last: i64) -> Vec<usize> {
        let Some(by_number) = self.waiting.get_mut(&device) else {
            return Vec::new();
        };
        let later = by_number.split_off(&last.saturating_add(1));
        let met = std::mem::replace(by_number, later);
        met.into_values().flatten().collect()
    }
}

impl Database {
    /// Moves entry `index` past the needs this device holds. Returns whether it has none
    /// left; otherwise it waits for the first it lacks.
    pub(super) fn next_need(&self, queue: &mut Queue, index: usize) -> Result<bool> {
        while let Some(&(device, number)) = queue.needs[index].get(queue.next[index]) {
            if self.held_number(&mut queue.held, device)? < number {
                queue
                    .waiting
                    .entry(device)
                    .or_default()
                    .entry(number)
                    .or_default()
                    .push(index);
                return Ok(false);
            }
            queue.next[index] += 1;
        }
        Ok(true)
    }

    /// Whether this device refuses every transaction of `device`, which reused write ids.
    pub(super) fn sender_refused(
        &self,
        refused: &mut HashMap<DeviceId, bool>,
        device: DeviceId,
    ) -> Result<bool> {
        if let Some(known) = refused.get(&device) {
            return Ok(*known);
        }
        let flag: bool = self
            .conn
            .prepare_cached("SELECT refused FROM cairn_devices WHERE id = ?1")?
            .query_row([device.to_vec()], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some_and(|f| f != 0);
        refused.insert(device, flag);
        Ok(flag)
    }

    /// This device's `held` for `device`: the highest of its write numbers held, or 0.
    pub(super) fn held_number(
        &self,
        held: &mut HashMap<DeviceId, i64>,
        device: DeviceId,
    ) -> Result<i64> {
        if let Some(number) = held.get(&device) {
            return Ok(*number);
        }
        let number: i64 = self
            .conn
            .prepare_cached("SELECT held FROM cairn_devices WHERE id = ?1")?
            .query_row([device.to_vec()], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        held.insert(device, number);
        Ok(number)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::database::{Database, Location};
    use crate::merge::exchange::Entry;
    use crate::schema::Schema;
    use crate::test_platform::TestPlatform;
    use crate::value::Value;

    fn open(letter: u8) -> Database {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"items": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}}}}}"#,
        )
        .expect("schema");
        let platform = TestPlatform::new(1000, u64::from(letter)).with_device_byte(letter);
        Database::open(Location::Memory, "test", &[schema], Box::new(platform)).expect("opens")
    }

    #[test]
    fn a_database_opened_with_durability_normal_takes_nothing_in() {
        use crate::database::{Durability, OpenOptions};
        use crate::error::ErrorKind;

        let mut sender = open(1);
        let mut values = BTreeMap::new();
        values.insert("id".to_owned(), Value::String("a".to_owned()));
        sender.insert("items", &values).expect("inserts");
        let entries = sender.entries_since(&BTreeMap::new()).expect("entries");

        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"items": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}}}}}"#,
        )
        .expect("schema");
        let platform = TestPlatform::new(1000, 2).with_device_byte(2);
        let mut receiver = Database::open_with(
            Location::Memory,
            "test",
            &[schema],
            Box::new(platform),
            OpenOptions::default().with_durability(Durability::Normal),
        )
        .expect("opens");
        let error = receiver.apply(&entries).expect_err("refused");
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
        assert!(receiver.get("items", "a").expect("reads").is_none());
    }

    #[test]
    fn a_chain_of_devices_sent_backwards_is_taken_in_with_one_try_per_entry() {
        // Each device takes in everything before it, then writes: each entry saw all the
        // devices before it, and the last saw them all. Their ids fall as the chain grows, so
        // that neither the list's order nor the ids' order is the order they need.
        const DEVICES: u8 = 12;
        let mut entries: Vec<Entry> = Vec::new();
        let mut previous: Option<Database> = None;
        for letter in 0..DEVICES {
            let mut device = open(b'z' - letter);
            if let Some(before) = &previous {
                let held = before.entries_since(&BTreeMap::new()).expect("entries");
                device.apply(&held).expect("applies");
            }
            let id = format!("r{letter}");
            device
                .insert(
                    "items",
                    &BTreeMap::from([("id".to_owned(), Value::from(id))]),
                )
                .expect("insert");
            entries = device.entries_since(&BTreeMap::new()).expect("entries");
            previous = Some(device);
        }
        assert_eq!(entries.len(), usize::from(DEVICES));
        entries.reverse();
        let mut receiver = open(b'a');
        let report = receiver.apply(&entries).expect("applies");
        assert_eq!(report.applied, usize::from(DEVICES), "{report:?}");
        assert_eq!(receiver.apply_tries.get(), usize::from(DEVICES));
        // Without the entry they all follow from, none is tried.
        let mut other = open(b'b');
        let report = other.apply(&entries[..entries.len() - 1]).expect("applies");
        assert_eq!(report.held_back, usize::from(DEVICES) - 1, "{report:?}");
        assert_eq!(other.apply_tries.get(), 0);
    }

    #[test]
    fn a_lane_whose_walls_go_down_is_taken_in_with_one_try_per_entry() {
        const WRITES: u8 = 20;
        let mut sender = open(b'A');
        for n in 0..WRITES {
            let id = format!("r{n}");
            sender
                .insert(
                    "items",
                    &BTreeMap::from([("id".to_owned(), Value::from(id))]),
                )
                .expect("insert");
        }
        // Write n of the lane is read at (1000, n); give it wall 2000 - n instead, so that
        // the lane's walls go down as its write numbers go up.
        let mut entries: Vec<Entry> = sender
            .entries_since(&BTreeMap::new())
            .expect("entries")
            .into_iter()
            .zip(0..WRITES)
            .map(|(entry, n)| {
                let mut bytes = entry.into_bytes();
                let from = [0x19, 0x03, 0xe8, n, 0x01];
                let wall = (2000 - u16::from(n)).to_be_bytes();
                let to = [0x19, wall[0], wall[1], 0x00, 0x01];
                let at = bytes
                    .windows(from.len())
                    .position(|w| w == from)
                    .expect("the reading is in the entry");
                bytes[at..at + from.len()].copy_from_slice(&to);
                Entry::from_bytes(bytes)
            })
            .collect();
        entries.reverse();
        let mut receiver = open(b'B');
        let report = receiver.apply(&entries).expect("applies");
        assert_eq!(report.applied, usize::from(WRITES), "{report:?}");
        assert_eq!(receiver.apply_tries.get(), usize::from(WRITES));
    }
}
