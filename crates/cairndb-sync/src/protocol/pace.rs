//! How much a device moves at once, and how long it waits for it, on a slow link
//! (`spec/sync.md` section 4.2, "Slow links"). A device sees whole messages only, so a message
//! that takes longer than its timers looks like a dead connection: it asks for less, and where
//! a message cannot be smaller it waits longer.

use super::message::{MAX_FETCH_BYTES, MAX_MESSAGE_BYTES};

/// The fewest bytes of batches a device asks for or sends at once: 256 KiB, 30 seconds at
/// about 9 KB/s. One batch may still be larger.
pub(super) const LEAST_BYTES: u64 = 256 << 10;

/// The longest a device waits for one message: the largest (6 MiB) at 16 KiB/s, the slowest
/// the reference relay writes at.
const LONGEST_WAIT: u64 = MAX_MESSAGE_BYTES as u64 * 1_000 / (16 << 10);

/// The bytes of batches asked for or sent at once on a link not known yet: 1 MiB, which
/// arrives within 60 seconds at 18 KB/s. A fast link costs two more round trips.
const FIRST_BYTES: u64 = 1 << 20;

/// The slowest link a device waits longer for, in bytes a second: a message that would arrive
/// in time at this rate did not fail for its size.
const SLOWEST: u64 = 4 << 10;

/// Which way a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Way {
    /// To the relay.
    Up,
    /// From the relay.
    Down,
}

/// Whether a message of `length` bytes may take longer than `timer` on a slow link.
pub(super) fn may_take_longer(length: u64, timer: u64) -> bool {
    length.saturating_mul(1_000) > timer.saturating_mul(SLOWEST)
}

/// The bytes of batches one database moves at once, one way.
#[derive(Clone, Copy, Debug)]
pub(super) struct Pace {
    bytes: u64,
}

impl Default for Pace {
    fn default() -> Self {
        Self { bytes: FIRST_BYTES }
    }
}

impl Pace {
    /// The most bytes to move at once.
    pub(super) fn bytes(self) -> u64 {
        self.bytes
    }

    /// Whether it cannot go lower.
    pub(super) fn is_least(self) -> bool {
        self.bytes == LEAST_BYTES
    }

    /// A message was cut off or refused: half as much next time.
    pub(super) fn slower(&mut self) {
        self.bytes = (self.bytes / 2).max(LEAST_BYTES);
    }

    /// A message of `length` bytes arrived within a quarter of the time allowed: twice as much
    /// next time, unless the message was too small to tell.
    pub(super) fn faster(&mut self, length: u64) {
        if length >= self.bytes / 2 {
            self.bytes = (self.bytes * 2).min(MAX_FETCH_BYTES);
        }
    }
}

/// How long a connection waits for a large message beyond its timers, one way: many links are
/// fast one way only.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Patience {
    /// 0 until a message that cannot be smaller ran out of time.
    wait: u64,
}

impl Patience {
    /// The timer `option` while a large message may be on its way.
    pub(super) fn stretch(self, option: u64) -> u64 {
        option.max(self.wait)
    }

    /// A message that cannot be smaller did not come within `timer`: twice as long next time.
    pub(super) fn longer(&mut self, timer: u64) {
        self.wait = self.stretch(timer).saturating_mul(2).min(LONGEST_WAIT);
    }

    /// `length` bytes took `elapsed` milliseconds: when the largest message would come within
    /// `timer` at that rate, no longer wait is needed. Short messages say nothing: they may
    /// have waited in a buffer.
    pub(super) fn moved(&mut self, length: u64, elapsed: u64, timer: u64) {
        let largest = MAX_MESSAGE_BYTES as u64;
        if length >= LEAST_BYTES / 4
            && length.saturating_mul(timer) >= largest.saturating_mul(elapsed)
        {
            self.wait = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    use super::*;

    #[test]
    fn a_pace_stays_within_its_bounds() {
        let mut pace = Pace::default();
        assert_eq!(pace.bytes(), 1 << 20);
        for expected in [2 << 20, 4 << 20, 4 << 20] {
            pace.faster(pace.bytes());
            assert_eq!(pace.bytes(), expected);
        }
        for expected in [2 << 20, 1 << 20, 512 << 10, 256 << 10, 256 << 10] {
            pace.slower();
            assert_eq!(pace.bytes(), expected);
        }
        assert!(pace.is_least());
        pace.faster((128 << 10) - 1);
        assert!(pace.is_least(), "a small message says nothing of the link");
        pace.faster(128 << 10);
        assert_eq!(pace.bytes(), 512 << 10);
    }

    #[test]
    fn patience_grows_to_its_longest_and_ends_on_a_fast_link() {
        let mut patience = Patience::default();
        assert_eq!(patience.stretch(60_000), 60_000);
        for expected in [120_000, 240_000, 384_000, 384_000] {
            patience.longer(60_000);
            assert_eq!(patience.stretch(60_000), expected);
        }
        assert_eq!(
            patience.stretch(600_000),
            600_000,
            "never less than the option"
        );
        patience.moved(1 << 20, 35_000, 60_000);
        patience.moved(1_000, 0, 60_000);
        assert_eq!(patience.stretch(60_000), 384_000);
        patience.moved(1 << 20, 10_000, 60_000);
        assert_eq!(patience.stretch(60_000), 60_000);
    }
}
