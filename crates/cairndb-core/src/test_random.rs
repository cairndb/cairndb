//! The seeded random source of the property tests, and their settings.
//!
//! Each property test reads its settings from environment variables named
//! `CAIRNDB_<TEST>_<SETTING>`: `CASES` (how many cases), `SEED` (the seed the cases start
//! from) and `CASE` (run only the case with this seed), where the test supports them.
//!
//! A test with many cases is split into parts ([`part_of_cases`]), each a test of its own, so
//! that a test runner uses every processor for it.
//!
//! It lives in the crate, compiled only for tests, so that the property tests inside the
//! crate and those in `tests/` (which include this file by its path) share one source.

#![allow(dead_code, reason = "each property test uses part of this module")]

/// splitmix64: a small, seeded random source, so a case can be run again from its seed. Not
/// secure, and not meant to be.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number from 0 to `n` − 1.
    pub fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("small")
    }

    /// True `percent` times in 100.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

/// The setting `CAIRNDB_<TEST>_<SETTING>`, or `default` when it is not set.
pub fn setting(test: &str, name: &str, default: u64) -> u64 {
    optional_setting(test, name).unwrap_or(default)
}

/// The setting `CAIRNDB_<TEST>_<SETTING>`, if it is set to a number.
pub fn optional_setting(test: &str, name: &str) -> Option<u64> {
    std::env::var(format!("CAIRNDB_{test}_{name}"))
        .ok()
        .and_then(|v| v.parse().ok())
}

/// The seeds of the cases that part `part` of `parts` runs, of the `cases` that start from
/// `seed`. The parts together run every case once.
pub fn part_of_cases(seed: u64, cases: u64, part: u64, parts: u64) -> impl Iterator<Item = u64> {
    assert!(part < parts, "part {part} of {parts}");
    let mut seeds = Random(seed);
    (0..cases)
        .map(move |case| (case, seeds.next()))
        .filter(move |(case, _)| case % parts == part)
        .map(|(_, seed)| seed)
}
