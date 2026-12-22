//! [`ReplyMemory`]: the memory for large WebSocket replies from when the relay has made them
//! until they are written. It is apart from the memory that incoming messages wait for, and one
//! client address may hold only a part of it. So clients that read slowly never hold up other
//! clients' messages on the relay, and it takes several addresses to use up the memory for
//! replies: four with 24 MiB of it or more, fewer with less, one with the least (6 MiB).
//!
//! Nothing waits for this memory: a reply gets its share at once or is refused.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use cairndb_sync::protocol::MAX_MESSAGE_BYTES;

use crate::network::address_block;

/// One client address may hold this part of the memory, though always the largest message.
const PER_ADDRESS: usize = 4;
/// With at least this much memory, the last [`MAX_MESSAGE_BYTES`] of it are for addresses that hold
/// none: those that read what they ask for find room beside a few that do not.
const KEEPS_ROOM: usize = PER_ADDRESS * MAX_MESSAGE_BYTES;
/// An IPv6 address counts by its /56, as in the limit of blob transfers: a site's usual block.
const PREFIX: u32 = 56;

/// The memory for replies, in bytes: how much there is, and who holds it.
pub(crate) struct ReplyMemory {
    most: usize,
    most_per_address: usize,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    all: usize,
    by_address: HashMap<IpAddr, usize>,
}

/// One reply's share of [`ReplyMemory`], given back when dropped.
pub(crate) struct ReplyShare {
    memory: Arc<ReplyMemory>,
    address: IpAddr,
    bytes: usize,
}

impl ReplyMemory {
    pub(crate) fn new(most: usize) -> Self {
        Self {
            most,
            most_per_address: (most / PER_ADDRESS).max(MAX_MESSAGE_BYTES).min(most),
            held: Mutex::default(),
        }
    }

    /// A share of `bytes` for a reply to a client at `address`; `None` when that would pass
    /// what there is, or what the address may hold.
    pub(crate) fn take(self: &Arc<Self>, address: IpAddr, bytes: usize) -> Option<ReplyShare> {
        let address = address_block(address, PREFIX);
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let theirs = held.by_address.get(&address).copied().unwrap_or(0);
        let kept = if theirs > 0 && self.most >= KEEPS_ROOM {
            MAX_MESSAGE_BYTES
        } else {
            0
        };
        if held.all + bytes + kept > self.most || bytes > self.most_per_address - theirs {
            return None;
        }
        held.all += bytes;
        held.by_address.insert(address, theirs + bytes);
        Some(ReplyShare {
            memory: self.clone(),
            address,
            bytes,
        })
    }

    /// The bytes held now.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.held.lock().unwrap().all
    }
}

impl Drop for ReplyShare {
    fn drop(&mut self) {
        let mut held = self
            .memory
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.all -= self.bytes;
        if let Some(theirs) = held.by_address.get_mut(&self.address) {
            *theirs -= self.bytes;
            if *theirs == 0 {
                held.by_address.remove(&self.address);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    /// One address holds a quarter at most, over any number of replies; another still gets its
    /// own, until all of it is held; what is dropped comes back, to the address and overall.
    #[test]
    fn an_address_holds_a_quarter_and_gives_it_back() {
        let memory = Arc::new(ReplyMemory::new(64 * MIB));
        let mut held: Vec<ReplyShare> = (0..4)
            .map(|_| memory.take(ip("192.0.2.1"), 4 * MIB).expect("a quarter"))
            .collect();
        assert!(memory.take(ip("192.0.2.1"), 1).is_none(), "past a quarter");
        for last in 2..=4 {
            let address = ip(&format!("192.0.2.{last}"));
            held.push(memory.take(address, 16 * MIB).expect("its own quarter"));
        }
        assert!(memory.take(ip("192.0.2.5"), 1).is_none(), "all is held");
        drop(held.remove(0));
        assert!(memory.take(ip("192.0.2.5"), 4 * MIB).is_some());
        drop(held);
        assert_eq!(memory.held(), 0);
        assert!(memory.held.lock().unwrap().by_address.is_empty());
    }

    /// Four addresses that take all they may leave room for the largest reply to a fifth, unless
    /// there is less than 24 MiB in all.
    #[test]
    fn the_last_of_it_is_for_addresses_that_hold_none() {
        for (most, left) in [(64 * MIB, true), (24 * MIB, false), (12 * MIB, false)] {
            let memory = Arc::new(ReplyMemory::new(most));
            let mut held = Vec::new();
            for last in 1..=4 {
                let address = ip(&format!("192.0.2.{last}"));
                while let Some(share) = memory.take(address, MIB) {
                    held.push(share);
                }
            }
            let fifth = memory.take(ip("192.0.2.5"), MAX_MESSAGE_BYTES);
            assert_eq!(fifth.is_some(), left, "of {most}");
        }
        // Three at 24 MiB leave room for a fourth.
        let memory = Arc::new(ReplyMemory::new(24 * MIB));
        let mut held = Vec::new();
        for last in 1..=3 {
            let address = ip(&format!("192.0.2.{last}"));
            while let Some(share) = memory.take(address, MIB) {
                held.push(share);
            }
        }
        assert!(memory.take(ip("192.0.2.4"), MAX_MESSAGE_BYTES).is_some());
    }

    /// IPv6 addresses of one /56 share a quarter, and IPv4 written as IPv6 is IPv4.
    #[test]
    fn a_block_of_addresses_counts_as_one() {
        let memory = Arc::new(ReplyMemory::new(64 * MIB));
        let _held = memory.take(ip("2001:db8:0:1::1"), 16 * MIB).unwrap();
        assert!(memory.take(ip("2001:db8:0:ff::2"), 1).is_none());
        assert!(memory.take(ip("2001:db8:0:100::1"), 1).is_some());
        let _held = memory.take(ip("192.0.2.1"), 16 * MIB).unwrap();
        assert!(memory.take(ip("::ffff:192.0.2.1"), 1).is_none());
    }

    /// With the least memory, the largest message still has room.
    #[test]
    fn the_largest_reply_always_fits() {
        let memory = Arc::new(ReplyMemory::new(MAX_MESSAGE_BYTES));
        assert!(memory.take(ip("192.0.2.1"), MAX_MESSAGE_BYTES).is_some());
        assert!(
            memory
                .take(ip("192.0.2.1"), MAX_MESSAGE_BYTES + 1)
                .is_none()
        );
    }
}
