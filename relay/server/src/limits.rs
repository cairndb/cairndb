//! The rate limits of `spec/sync.md` section 14 that the relay keeps in memory: logins and
//! mailbox requests a minute per address, and batches a second per device; and the relay's
//! own limit of databases created a day per address. Addresses are kept
//! in memory only, never stored (10.1). An IPv6 address counts by its /64, the block one
//! network is usually given, so that a client cannot pass the limit by changing the address's
//! last 64 bits. [`Limits::prune`], run from the relay's tick, forgets what no longer counts.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};

use cairndb_sync::device_list::Fingerprint;

use crate::settings::{DAY, MINUTE, Settings};

/// The relay's counters.
#[derive(Debug, Default)]
pub(crate) struct Limits {
    logins: HashMap<IpAddr, VecDeque<u64>>,
    mailbox: HashMap<IpAddr, VecDeque<u64>>,
    batches: HashMap<Fingerprint, Bucket>,
    /// When each address created its databases in the last day.
    created: HashMap<IpAddr, VecDeque<u64>>,
}

/// A token bucket: `tokens` left at `at`, in thousandths of a batch.
#[derive(Debug)]
struct Bucket {
    tokens: u64,
    at: u64,
}

impl Limits {
    /// Counts a login from `address`; `Err` with the milliseconds to wait when it is over
    /// `per_minute`.
    pub(crate) fn login(&mut self, address: IpAddr, per_minute: u32, now: u64) -> Result<(), u64> {
        count(&mut self.logins, address_key(address), per_minute, now)
    }

    /// Counts a mailbox request from `address`, as [`Limits::login`] does.
    pub(crate) fn mailbox(
        &mut self,
        address: IpAddr,
        per_minute: u32,
        now: u64,
    ) -> Result<(), u64> {
        count(&mut self.mailbox, address_key(address), per_minute, now)
    }

    /// Whether `address` may create another database: `Err` with the milliseconds to wait
    /// when it created `per_day` in the day up to `now`. Only a database created counts
    /// ([`Limits::created`]).
    pub(crate) fn may_create(&self, address: IpAddr, per_day: u32, now: u64) -> Result<(), u64> {
        let Some(times) = self.created.get(&address_key(address)) else {
            return Ok(());
        };
        let recent = || times.iter().filter(|at| *at + DAY > now);
        if recent().count() < per_day as usize {
            return Ok(());
        }
        let first = recent().min().copied().unwrap_or(now);
        Err((first + DAY).saturating_sub(now).max(1))
    }

    /// Counts a database that `address` created at `now`.
    pub(crate) fn created(&mut self, address: IpAddr, now: u64) {
        let times = self.created.entry(address_key(address)).or_default();
        while times.front().is_some_and(|first| first + DAY <= now) {
            times.pop_front();
        }
        times.push_back(now);
    }

    /// Takes one batch from `device`'s bucket of `burst`, refilled at `per_second`; `Err` with
    /// the milliseconds until one is there.
    pub(crate) fn batch(
        &mut self,
        device: Fingerprint,
        per_second: u32,
        burst: u32,
        now: u64,
    ) -> Result<(), u64> {
        let full = u64::from(burst) * ONE;
        let bucket = self.batches.entry(device).or_insert(Bucket {
            tokens: full,
            at: now,
        });
        // Per millisecond, `per_second` thousandths of a batch come back.
        let refill = now.saturating_sub(bucket.at) * u64::from(per_second);
        bucket.tokens = (bucket.tokens + refill).min(full);
        bucket.at = now;
        if bucket.tokens >= ONE {
            bucket.tokens -= ONE;
            Ok(())
        } else {
            let rate = u64::from(per_second.max(1));
            Err((ONE - bucket.tokens).div_ceil(rate))
        }
    }

    /// When what counts now may be forgotten every `quiet` milliseconds without letting anyone past
    /// a limit; `None` when nothing counts that much. An address may have used the part of its
    /// limit a minute that falls on `quiet`, and a device's bucket may lack what comes back in it.
    pub(crate) fn awake_until(&self, settings: &Settings, quiet: u64, now: u64) -> Option<u64> {
        let windows = [
            (&self.logins, settings.logins_per_minute),
            (&self.mailbox, settings.mailbox_requests_per_minute),
        ];
        let addresses = windows.into_iter().flat_map(|(windows, per_minute)| {
            let harmless = u64::from(per_minute) * quiet / MINUTE;
            windows.values().filter_map(move |times| {
                let recent = times.iter().filter(|at| *at + MINUTE > now).count() as u64;
                (recent > harmless).then(|| times.back().map(|last| last + MINUTE))?
            })
        });
        let full = u64::from(settings.batch_burst) * ONE;
        let rate = u64::from(settings.batches_per_second.max(1));
        let buckets = self.batches.values().filter_map(|bucket| {
            let lacking = (full - bucket.tokens).saturating_sub(rate * quiet);
            (lacking > 0).then(|| bucket.at + lacking.div_ceil(rate))
        });
        addresses.chain(buckets).max().filter(|until| *until > now)
    }

    /// Forgets addresses with nothing in the last minute, and buckets full again (a fresh
    /// bucket starts full), so that the maps hold only what still counts.
    pub(crate) fn prune(&mut self, per_second: u32, burst: u32, now: u64) {
        let recent =
            |times: &mut VecDeque<u64>| times.back().is_some_and(|last| last + MINUTE > now);
        self.logins.retain(|_, times| recent(times));
        self.mailbox.retain(|_, times| recent(times));
        self.created
            .retain(|_, times| times.back().is_some_and(|last| last + DAY > now));
        let full = u64::from(burst) * ONE;
        self.batches.retain(|_, bucket| {
            let refill = now
                .saturating_sub(bucket.at)
                .saturating_mul(u64::from(per_second));
            bucket.tokens.saturating_add(refill) < full
        });
    }
}

/// A thousandth of a batch is a bucket's unit.
const ONE: u64 = 1_000;

/// The key an address counts under in every limit per address (section 14): an IPv6 address
/// by its /64, an IPv4 address (also one written as IPv6) whole.
#[must_use]
pub fn address_key(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or_else(
            || IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
            IpAddr::V4,
        ),
    }
}

/// Counts one request of `address` in the minute up to `now`.
fn count(
    windows: &mut HashMap<IpAddr, VecDeque<u64>>,
    address: IpAddr,
    per_minute: u32,
    now: u64,
) -> Result<(), u64> {
    let times = windows.entry(address).or_default();
    while times.front().is_some_and(|first| first + MINUTE <= now) {
        times.pop_front();
    }
    if times.len() >= per_minute as usize {
        let first = times.front().copied().unwrap_or(now);
        return Err((first + MINUTE).saturating_sub(now).max(1));
    }
    times.push_back(now);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    #[test]
    fn ten_logins_a_minute_per_address() {
        let mut limits = Limits::default();
        for _ in 0..10 {
            limits.login(HOME, 10, 1_000).unwrap();
        }
        assert_eq!(limits.login(HOME, 10, 1_500), Err(59_500));
        let other = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
        limits.login(other, 10, 1_500).unwrap();
        limits.login(HOME, 10, 61_000).unwrap();
    }

    #[test]
    fn databases_a_day_per_address() {
        let mut limits = Limits::default();
        for at in 0..3 {
            limits.may_create(HOME, 3, at).unwrap();
            limits.created(HOME, at);
        }
        assert_eq!(limits.may_create(HOME, 3, 10), Err(DAY - 10));
        let other = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
        limits.may_create(other, 3, 10).unwrap();
        limits.may_create(HOME, 3, DAY).unwrap();
        limits.prune(50, 500, DAY + 2);
        assert!(limits.created.is_empty());
    }

    #[test]
    fn batches_have_a_burst_and_a_rate() {
        let mut limits = Limits::default();
        let device = [1; 32];
        for _ in 0..500 {
            limits.batch(device, 50, 500, 0).unwrap();
        }
        assert_eq!(limits.batch(device, 50, 500, 0), Err(20));
        limits.batch(device, 50, 500, 20).unwrap();
    }

    #[test]
    fn an_ipv6_address_counts_by_its_64_block() {
        let mut limits = Limits::default();
        let first: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same_block: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let other_block: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        limits.login(first, 1, 0).unwrap();
        assert!(limits.login(same_block, 1, 0).is_err());
        limits.login(other_block, 1, 0).unwrap();
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        let v4: IpAddr = "10.0.0.1".parse().unwrap();
        limits.login(mapped, 1, 0).unwrap();
        assert!(limits.login(v4, 1, 0).is_err());
    }

    #[test]
    fn prune_forgets_what_no_longer_counts() {
        let mut limits = Limits::default();
        limits.login(HOME, 10, 0).unwrap();
        limits.mailbox(HOME, 10, 0).unwrap();
        limits.batch([1; 32], 50, 500, 0).unwrap();
        limits.prune(50, 500, 59_999);
        assert_eq!(
            (
                limits.logins.len(),
                limits.mailbox.len(),
                limits.batches.len()
            ),
            (1, 1, 0),
            "the bucket refilled in 20 ms"
        );
        limits.batch([1; 32], 50, 500, 59_999).unwrap();
        limits.prune(50, 500, 60_000);
        assert_eq!(
            (
                limits.logins.len(),
                limits.mailbox.len(),
                limits.batches.len()
            ),
            (0, 0, 1)
        );
    }
}
