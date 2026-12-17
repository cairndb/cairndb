//! The rate limits of `spec/sync.md` section 14 that the relay keeps in memory: logins and
//! mailbox requests a minute per address, and batches a second per device. Addresses are kept
//! in memory only, never stored (10.1).

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;

use cairndb_sync::device_list::Fingerprint;

use crate::settings::MINUTE;

/// The relay's counters.
#[derive(Debug, Default)]
pub(crate) struct Limits {
    logins: HashMap<IpAddr, VecDeque<u64>>,
    mailbox: HashMap<IpAddr, VecDeque<u64>>,
    batches: HashMap<Fingerprint, Bucket>,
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
        count(&mut self.logins, address, per_minute, now)
    }

    /// Counts a mailbox request from `address`, as [`Limits::login`] does.
    pub(crate) fn mailbox(
        &mut self,
        address: IpAddr,
        per_minute: u32,
        now: u64,
    ) -> Result<(), u64> {
        count(&mut self.mailbox, address, per_minute, now)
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
        const ONE: u64 = 1_000;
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
}

/// Counts one request of `address` in the minute up to `now`.
fn count(
    windows: &mut HashMap<IpAddr, VecDeque<u64>>,
    address: IpAddr,
    per_minute: u32,
    now: u64,
) -> Result<(), u64> {
    // Forget addresses with nothing in the last minute, so the map does not grow for good.
    windows.retain(|_, times| times.back().is_some_and(|last| last + MINUTE > now));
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
    fn batches_have_a_burst_and_a_rate() {
        let mut limits = Limits::default();
        let device = [1; 32];
        for _ in 0..500 {
            limits.batch(device, 50, 500, 0).unwrap();
        }
        assert_eq!(limits.batch(device, 50, 500, 0), Err(20));
        limits.batch(device, 50, 500, 20).unwrap();
    }
}
