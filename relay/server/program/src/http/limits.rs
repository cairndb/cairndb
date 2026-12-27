//! The program's own limits per client address, before anything reaches the relay's thread:
//! connections open at once ([`Addresses`], 32 by default) and requests a second ([`Rates`]). An address
//! counts as in the relay's own limits: an IPv6 address by its /64 ([`address_key`]).

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cairndb_relay::address_key;
use cairndb_sync::protocol::ErrorCode;

use crate::network::address_block;

/// How long a client whose address holds all its connections waits to try again, when it can
/// be told (a WebSocket through a proxy).
pub(super) const ADDRESS_FULL_WAIT: u64 = 60_000;
/// Blob uploads and downloads one session token may have in flight at once: each may hold
/// 4 MiB of the memory for transfers, an upload's part for about 10 seconds, a download until
/// it is written, which may take a few minutes when the client is slow.
pub(super) const TRANSFERS_PER_TOKEN: usize = 2;
/// How long a client with as many transfers in flight as it may waits to try another.
pub(super) const TRANSFERS_FULL_WAIT: u64 = 1_000;
/// Requests one address may make a second, on average.
const REQUESTS_PER_SECOND: u64 = 20;
/// Requests one address may make at once after a quiet time.
const REQUEST_BURST: u64 = 200;
/// How often the counts of quiet addresses are forgotten.
const PRUNE_EVERY: Duration = Duration::from_secs(10);
/// A thousandth of a request: a bucket's unit.
const ONE: u64 = 1_000;

/// The connections (or blob transfers) each address, or each key, holds open, at most `most`
/// each.
pub(super) struct Addresses<K = IpAddr> {
    open: Mutex<HashMap<K, usize>>,
    most: usize,
    /// Whether an address has reached `most`: told once, as behind a proxy whose header is not
    /// read every client is the proxy's address. Already true for counts that are not of
    /// connections.
    warned: AtomicBool,
    /// The bits of an IPv6 address that count: 64 for connections, 56 for transfers.
    prefix: u32,
}

/// One connection's (or transfer's) place in its key's count, given back when dropped.
pub(super) struct AddressSlot<K: Eq + Hash + Copy = IpAddr> {
    addresses: Arc<Addresses<K>>,
    key: K,
}

impl<K: Eq + Hash + Copy> Addresses<K> {
    fn with(most: usize, warned: bool, prefix: u32) -> Self {
        Self {
            open: Mutex::new(HashMap::new()),
            most,
            warned: AtomicBool::new(warned),
            prefix,
        }
    }

    /// At most `most` at once per key, reaching it not warned of: blob transfers per token.
    pub(super) fn keys(most: usize) -> Self {
        Self::with(most, true, 0)
    }

    /// A place for one more under `key`; `None` when it holds as many as it may.
    pub(super) fn take_key(self: &Arc<Self>, key: K) -> Option<AddressSlot<K>> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let count = open.entry(key).or_default();
        if *count >= self.most {
            return None;
        }
        *count += 1;
        Some(AddressSlot {
            addresses: self.clone(),
            key,
        })
    }
}

impl Addresses {
    /// Connections, an IPv6 address counting by its /64 as in the relay's own limits.
    pub(super) fn new(most: usize) -> Self {
        Self::with(most, false, 64)
    }

    /// Blob transfers in flight, an IPv6 address counting by its /56 (a site's usual block),
    /// reaching it not warned of.
    pub(super) fn transfers(most: usize) -> Self {
        Self::with(most, true, 56)
    }

    /// A place for one more connection (or transfer) from `address`; `None` when it holds as
    /// many as it may.
    pub(super) fn take(self: &Arc<Self>, address: IpAddr) -> Option<AddressSlot> {
        let slot = self.take_key(address_block(address, self.prefix));
        if slot.is_none() && !self.warned.swap(true, Ordering::Relaxed) {
            // No address is written to the logs (spec/sync.md 10.1).
            eprintln!(
                "cairndb-relay: warning: an address holds {} connections, as many as one \
                 address may; further ones are refused. Behind a proxy, set \
                 CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER (told once)",
                self.most
            );
        }
        slot
    }
}

impl<K: Eq + Hash + Copy> Drop for AddressSlot<K> {
    fn drop(&mut self) {
        let mut open = self
            .addresses
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = open.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.key);
            }
        }
    }
}

/// The blob transfers in flight, by client address and by session token.
pub(super) struct Transfers {
    addresses: Arc<Addresses>,
    tokens: Arc<Addresses<[u8; 32]>>,
}

/// A blob transfer's places among its address's and its token's transfers in flight.
pub(super) type Transfer = (AddressSlot, AddressSlot<[u8; 32]>);

impl Transfers {
    /// At most `per_address` for one address, and [`TRANSFERS_PER_TOKEN`] for one token.
    pub(super) fn new(per_address: usize) -> Self {
        Self {
            addresses: Arc::new(Addresses::transfers(per_address)),
            tokens: Arc::new(Addresses::keys(TRANSFERS_PER_TOKEN)),
        }
    }

    /// Places for one more transfer of `address` with `token`: `rateLimited` when either has as
    /// many in flight as it may.
    pub(super) fn take(&self, address: IpAddr, token: [u8; 32]) -> Result<Transfer, ErrorCode> {
        let by_address = self.addresses.take(address).ok_or(ErrorCode::RateLimited)?;
        let by_token = self.tokens.take_key(token).ok_or(ErrorCode::RateLimited)?;
        Ok((by_address, by_token))
    }
}

/// Each address's requests, as a bucket of [`REQUEST_BURST`] that fills at
/// [`REQUESTS_PER_SECOND`].
pub(super) struct Rates {
    buckets: Mutex<Buckets>,
}

struct Buckets {
    /// Per address: the requests it may still make, in thousandths, as of when.
    left: HashMap<IpAddr, (u64, Instant)>,
    pruned: Instant,
}

impl Rates {
    pub(super) fn new() -> Self {
        Self {
            buckets: Mutex::new(Buckets {
                left: HashMap::new(),
                pruned: Instant::now(),
            }),
        }
    }

    /// Counts one request of `address` at `now`; `Err` with the milliseconds to wait when it
    /// has made too many.
    pub(super) fn count(&self, address: IpAddr, now: Instant) -> Result<(), u64> {
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        let most = REQUEST_BURST * ONE;
        let fill = |left: u64, since: Instant| {
            let gained =
                u64::try_from(now.saturating_duration_since(since).as_millis()).unwrap_or(u64::MAX);
            left.saturating_add(gained.saturating_mul(REQUESTS_PER_SECOND))
                .min(most)
        };
        if now.saturating_duration_since(buckets.pruned) >= PRUNE_EVERY {
            buckets
                .left
                .retain(|_, (left, since)| fill(*left, *since) < most);
            buckets.pruned = now;
        }
        let (left, since) = buckets
            .left
            .entry(address_key(address))
            .or_insert((most, now));
        let have = fill(*left, *since);
        *since = now;
        if have >= ONE {
            *left = have - ONE;
            Ok(())
        } else {
            *left = have;
            Err((ONE - have).div_ceil(REQUESTS_PER_SECOND))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_holds_32_connections_and_ipv6_counts_by_its_64() {
        let addresses = Arc::new(Addresses::new(32));
        let one: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same_block: IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        let mut held: Vec<_> = (0..31).map(|_| addresses.take(one).unwrap()).collect();
        held.push(addresses.take(same_block).unwrap());
        assert!(addresses.take(one).is_none());
        assert!(addresses.take(other).is_some());
        held.pop();
        assert!(
            addresses.take(one).is_some(),
            "a closed connection frees its place"
        );
        held.clear();
        assert!(
            addresses.open.lock().unwrap().is_empty(),
            "nothing kept for none"
        );

        // Transfers count an IPv6 address by its /56; tokens by themselves.
        let transfers = Arc::new(Addresses::transfers(1));
        let _held = transfers.take(one).unwrap();
        assert!(transfers.take(other).is_none(), "the same /56");
        assert!(
            transfers
                .take("2001:db8:1:100::1".parse().unwrap())
                .is_some()
        );
        let tokens = Arc::new(Addresses::keys(1));
        let _token = tokens.take_key([1; 32]).unwrap();
        assert!(tokens.take_key([1; 32]).is_none());
        assert!(tokens.take_key([2; 32]).is_some());
    }

    #[test]
    fn requests_have_a_burst_then_a_rate() {
        let rates = Rates::new();
        let start = Instant::now();
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        for _ in 0..REQUEST_BURST {
            assert_eq!(rates.count(address, start), Ok(()));
        }
        assert_eq!(rates.count(address, start), Err(50));
        assert_eq!(rates.count("192.0.2.2".parse().unwrap(), start), Ok(()));
        let later = start + Duration::from_millis(50);
        assert_eq!(rates.count(address, later), Ok(()));
        assert!(rates.count(address, later).is_err());
        // Addresses whose buckets are full again are forgotten.
        let much_later = start + PRUNE_EVERY + Duration::from_secs(1);
        rates
            .count("192.0.2.3".parse().unwrap(), much_later)
            .unwrap();
        assert_eq!(rates.buckets.lock().unwrap().left.len(), 1);
    }
}
