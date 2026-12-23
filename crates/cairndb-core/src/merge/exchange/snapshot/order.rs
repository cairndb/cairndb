//! The order of a snapshot's transactions (`spec/storage.md` section 5.9): each after its
//! device's earlier ones and after those its `saw` names.
//!
//! The order of the local transaction numbers is mostly such an order, and is then used as it
//! is. Two things break it, both after a device made its own transactions again under a new id
//! on top of a snapshot. The originals can come back from another device: they then get numbers
//! above those of transactions that saw them and never left the log. And an earlier version gave
//! the transactions made again no new numbers, though they now saw the snapshot's. This module
//! finds an order for such a log.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, ErrorKind, Result};
use crate::merge::exchange::set_aside::read_map;
use crate::merge::record_log::device_numbers;
use crate::platform::DeviceId;

/// The transactions of the log up to a write number of each device, in causal order: of those
/// that can come next, the one with the lowest local number. It holds a few numbers for each
/// device, however long the log is. Each transaction's last write must be at or after its
/// first, or the walk may not end.
pub(super) struct CausalOrder<'a> {
    conn: &'a Connection,
    devs: HashMap<DeviceId, i64>,
    /// The last write number to give of each device, by its `dev`.
    limits: &'a HashMap<i64, i64>,
    /// The last write number given of each device.
    given: HashMap<i64, i64>,
    /// The next transaction of each device that can come now.
    ready: BinaryHeap<Reverse<Next>>,
    /// By the device waited for: the write number needed, lowest first, and the device whose
    /// next transaction saw it.
    waiting: HashMap<i64, BinaryHeap<Reverse<(i64, i64)>>>,
}

/// A device's next transaction. Ordered by its local number.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Next {
    txn: i64,
    dev: i64,
    last: i64,
}

impl<'a> CausalOrder<'a> {
    pub(super) fn new(conn: &'a Connection, limits: &'a HashMap<i64, i64>) -> Result<Self> {
        let mut order = Self {
            conn,
            devs: device_numbers(conn)?,
            limits,
            given: HashMap::new(),
            ready: BinaryHeap::new(),
            waiting: HashMap::new(),
        };
        for &dev in limits.keys() {
            order.place(dev)?;
        }
        Ok(order)
    }

    /// The local number of the next transaction. `None` when no other can come: all were
    /// given, or the log lacks one that the rest follow.
    pub(super) fn next(&mut self) -> Result<Option<i64>> {
        let Some(Reverse(Next { txn, dev, last })) = self.ready.pop() else {
            return Ok(None);
        };
        self.given.insert(dev, last);
        self.place(dev)?;
        while let Some(waiters) = self.waiting.get_mut(&dev)
            && let Some(&Reverse((needed, waiter))) = waiters.peek()
            && needed <= last
        {
            waiters.pop();
            self.place(waiter)?;
        }
        Ok(Some(txn))
    }

    /// Puts the next transaction of `dev`, if it has one, among those that can come, or with
    /// those that wait for the first device it saw more of than was given.
    fn place(&mut self, dev: i64) -> Result<()> {
        let given = self.given_of(dev);
        if self.limits.get(&dev).is_none_or(|limit| given >= *limit) {
            return Ok(());
        }
        let row: Option<(i64, i64, Vec<u8>)> = self
            .conn
            .prepare_cached(
                "SELECT txn, last, saw FROM cairn_transactions WHERE dev = ?1 AND first = ?2",
            )?
            .query_row(params![dev, given + 1], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((txn, last, saw)) = row else {
            return Ok(());
        };
        for (id, needed) in read_map(&saw, "a transaction's `saw`")? {
            let seen = self.devs.get(&id).copied();
            let needed = i64::try_from(needed).unwrap_or(i64::MAX);
            let seen = seen.ok_or_else(|| Error::new(ErrorKind::Storage, "an unknown device"))?;
            if self.given_of(seen) < needed {
                self.waiting
                    .entry(seen)
                    .or_default()
                    .push(Reverse((needed, dev)));
                return Ok(());
            }
        }
        self.ready.push(Reverse(Next { txn, dev, last }));
        Ok(())
    }

    fn given_of(&self, dev: i64) -> i64 {
        self.given.get(&dev).copied().unwrap_or(0)
    }
}
