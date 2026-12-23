//! Gathering a device's own transactions into batches (`spec/sync.md` section 7.5,
//! "Batching"): the first transaction after a quiet time may go at once; those made in the
//! window after a batch wait, and go together when it ends. After several batches in a row the
//! window is longer, so that steady editing costs fewer signatures. What may go waits until the
//! caller can send it, and grows meanwhile. The caller gives the time; the gatherer reads no
//! clock.

use std::collections::VecDeque;

use super::format::MAX_TRANSACTION_BYTES;
use super::transaction::span;
use crate::error::Error;

/// How a device gathers its transactions into batches: options of sync (`spec/sync.md` section
/// 16), with their defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GatherOptions {
    /// `batchWindow`: how long, in milliseconds, transactions wait after a batch, to go
    /// together. 0: none waits, however many batches went before. Default 2,000.
    pub batch_window: u64,
    /// `steadyBatchWindow`: the window after the first [`BURST_BATCHES`] batches of a run; one
    /// below `batch_window` counts as that. A transaction made this long after the last batch
    /// starts a new run, and goes at once. Default 10,000.
    pub steady_batch_window: u64,
    /// `maxBatchBytes`: the most bytes of canonical encodings in one batch, from 64 KiB to
    /// 4 MiB. A transaction larger than this is a batch on its own. Default 1 MiB.
    pub max_batch_bytes: usize,
}

/// The smallest `maxBatchBytes`: 64 KiB.
pub const MIN_BATCH_BYTES: usize = 64 << 10;

/// The batches of a run after which `batchWindow` is the wait; after more, `steadyBatchWindow`.
pub const BURST_BATCHES: u32 = 5;

impl Default for GatherOptions {
    fn default() -> Self {
        Self {
            batch_window: 2_000,
            steady_batch_window: 10_000,
            max_batch_bytes: 1 << 20,
        }
    }
}

impl GatherOptions {
    /// Checks the options against their allowed values.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when `max_batch_bytes` is below 64 KiB or above 4 MiB.
    pub fn check(&self) -> Result<(), Error> {
        if (MIN_BATCH_BYTES..=MAX_TRANSACTION_BYTES).contains(&self.max_batch_bytes) {
            Ok(())
        } else {
            Err(Error::InvalidValue)
        }
    }
}

/// A device's own transactions waiting to be sealed into batches. Waiting loses nothing: the
/// transactions are in the log already, and the next start of sync gathers them again.
#[derive(Clone, Debug)]
pub struct Gatherer {
    options: GatherOptions,
    waiting: VecDeque<Vec<u8>>,
    /// When the last batch was taken.
    last: Option<u64>,
    /// The batches taken in this run, each less than the steady window after the one before or
    /// made of transactions that waited for it.
    run: u32,
    /// What waits goes without waiting for the window.
    flushed: bool,
}

impl Gatherer {
    /// A gatherer with checked `options`, in a quiet time.
    ///
    /// # Errors
    ///
    /// As [`GatherOptions::check`].
    pub fn new(options: GatherOptions) -> Result<Self, Error> {
        options.check()?;
        Ok(Self {
            options,
            waiting: VecDeque::new(),
            last: None,
            run: 0,
            flushed: false,
        })
    }

    /// Adds a transaction the device made at `now` (milliseconds), in its canonical encoding.
    pub fn add(&mut self, transaction: Vec<u8>, now: u64) {
        // A clock set back must not make a transaction wait until it catches up.
        self.last = self.last.map(|last| last.min(now));
        let steady = self.steady_window();
        if self.waiting.is_empty()
            && self
                .last
                .is_none_or(|last| now >= last.saturating_add(steady))
        {
            self.run = 0;
        }
        self.waiting.push_back(transaction);
    }

    /// Ends the window for what waits now (`flushSync`, `spec/sync.md` section 15).
    pub fn flush(&mut self) {
        self.flushed = !self.waiting.is_empty();
    }

    /// When what waits may go, for the caller's timer; `None` when nothing waits. It may be
    /// past: the caller takes it once it can send it.
    #[must_use]
    pub fn due_at(&self) -> Option<u64> {
        if self.waiting.is_empty() {
            return None;
        }
        let window = if self.run < BURST_BATCHES {
            self.options.batch_window
        } else {
            self.steady_window()
        };
        Some(match self.last {
            Some(last) if !self.flushed => last.saturating_add(window),
            _ => 0,
        })
    }

    /// The batches to seal and send at `now`, if what waits is due: everything that waits, which
    /// starts the next window. Each batch holds the transactions of one device id, in order,
    /// within `maxBatchBytes` and `most` bytes (a slow link takes less at once).
    pub fn take(&mut self, now: u64, most: usize) -> Vec<Vec<Vec<u8>>> {
        // A last batch ahead of the clock: the clock was set back, and does not hold this one.
        let is_set_back = self.last.is_some_and(|last| now < last);
        if self.due_at().is_none_or(|at| now < at && !is_set_back) {
            return Vec::new();
        }
        self.last = Some(now);
        self.run = self.run.saturating_add(1);
        self.flushed = false;
        let most = most.min(self.options.max_batch_bytes);
        let mut batches = Vec::new();
        let mut batch: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0;
        let mut device_id = None;
        for transaction in self.waiting.drain(..) {
            // One device id per batch: the core may take a new one (storage.md 4.5).
            let id = span(&transaction).map(|span| span.device_id);
            if !batch.is_empty() && (bytes + transaction.len() > most || id != device_id) {
                batches.push(std::mem::take(&mut batch));
                bytes = 0;
            }
            device_id = id;
            bytes += transaction.len();
            batch.push(transaction);
        }
        batches.push(batch);
        batches
    }

    /// How many transactions wait.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// The window of steady editing. An app that sets `batchWindow` to 0 asks for no wait.
    fn steady_window(&self) -> u64 {
        if self.options.batch_window == 0 {
            0
        } else {
            self.options
                .steady_batch_window
                .max(self.options.batch_window)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    fn gatherer(window: u64, max_batch_bytes: usize) -> Gatherer {
        Gatherer::new(GatherOptions {
            batch_window: window,
            steady_batch_window: 10_000,
            max_batch_bytes,
        })
        .unwrap()
    }

    fn sizes(batches: &[Vec<Vec<u8>>]) -> Vec<Vec<usize>> {
        batches
            .iter()
            .map(|batch| batch.iter().map(Vec::len).collect())
            .collect()
    }

    /// The times batches go, from the first transaction on, when one is made every `every`
    /// milliseconds until `until`, and the caller takes what is due at once.
    fn times(g: &mut Gatherer, every: u64, until: u64) -> Vec<u64> {
        let mut times = Vec::new();
        for now in 0..=until {
            if now % every == 0 {
                g.add(vec![0; 1], now);
            }
            if !g.take(now, usize::MAX).is_empty() {
                times.push(now);
            }
        }
        times
    }

    #[test]
    fn a_batch_holds_one_device_ids_transactions() {
        use crate::batch::transaction::tests::transaction;
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        let (a, c) = ([0xa1; 16], [0xcc; 16]);
        for (id, first) in [(a, 1), (a, 2), (c, 1), (c, 2), (a, 3)] {
            g.add(transaction(id, first, 1), 0);
        }
        let groups: Vec<usize> = g.take(0, usize::MAX).iter().map(Vec::len).collect();
        assert_eq!(groups, [2, 2, 1]);
    }

    #[test]
    fn the_first_goes_at_once_and_the_rest_wait_for_the_window() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        g.add(vec![0; 1], 1_000);
        assert_eq!(sizes(&g.take(1_000, usize::MAX)), [[1]]);
        assert_eq!(g.due_at(), None);
        g.add(vec![0; 2], 1_500);
        g.add(vec![0; 3], 2_999);
        assert_eq!(g.due_at(), Some(3_000));
        assert_eq!(sizes(&g.take(2_999, usize::MAX)), Vec::<Vec<usize>>::new());
        assert_eq!(sizes(&g.take(3_000, usize::MAX)), [[2, 3]]);
        g.add(vec![0; 4], 9_000);
        assert_eq!(sizes(&g.take(9_000, usize::MAX)), [[4]]);
    }

    #[test]
    fn steady_editing_goes_in_fewer_batches() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        assert_eq!(
            times(&mut g, 3_000, 45_000),
            [0, 3_000, 6_000, 9_000, 12_000, 22_000, 32_000, 42_000]
        );
        // The next one after a pause goes at once, and so does a new burst after it.
        g.take(60_000, usize::MAX);
        g.add(vec![0; 1], 70_000);
        assert_eq!(sizes(&g.take(70_000, usize::MAX)), [[1]]);
        g.add(vec![0; 1], 70_001);
        assert_eq!(g.due_at(), Some(72_000));
    }

    #[test]
    fn edits_a_steady_window_apart_never_wait() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        let expected: Vec<u64> = (0..=20).map(|n| n * 10_000).collect();
        assert_eq!(times(&mut g, 10_000, 200_000), expected);
    }

    #[test]
    fn what_cannot_be_sent_yet_goes_together_later() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        for i in 1..=4 {
            g.add(vec![0; i], 60_000 * i as u64);
        }
        assert_eq!(g.due_at(), Some(0), "due, and not taken");
        assert_eq!(sizes(&g.take(300_000, usize::MAX)), [[1, 2, 3, 4]]);
    }

    #[test]
    fn a_window_of_zero_makes_none_wait() {
        let mut g = gatherer(0, MIN_BATCH_BYTES);
        for i in 1..20 {
            g.add(vec![0; i], 7);
            assert_eq!(sizes(&g.take(7, usize::MAX)), [[i]]);
        }
    }

    #[test]
    fn a_clock_set_back_makes_none_wait_longer() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        g.add(vec![0; 1], 1_000_000);
        g.take(1_000_000, usize::MAX);
        g.add(vec![0; 1], 5);
        assert_eq!(g.due_at(), Some(2_005));
        // Set back while it waits: it goes at the next look.
        assert_eq!(sizes(&g.take(4, usize::MAX)), [[1]]);
    }

    #[test]
    fn batches_stay_under_the_size_limit_and_large_ones_go_alone() {
        let max = MIN_BATCH_BYTES;
        let mut g = gatherer(1_000, max);
        g.add(vec![0; 1], 0);
        g.take(0, usize::MAX);
        for size in [max / 2, max / 2, 1, max + 5, 3, 4] {
            g.add(vec![0; size], 1);
        }
        g.flush();
        assert_eq!(
            sizes(&g.take(2, usize::MAX)),
            [vec![max / 2, max / 2], vec![1], vec![max + 5], vec![3, 4]]
        );
        g.add(vec![0; 1], 3);
        assert_eq!(g.due_at(), Some(1_002), "a flush starts the next window");
    }

    #[test]
    fn a_slow_link_gets_smaller_batches() {
        let mut g = gatherer(2_000, 1 << 20);
        for _ in 0..4 {
            g.add(vec![0; 100], 0);
        }
        assert_eq!(sizes(&g.take(0, 250)), [[100, 100], [100, 100]]);
    }

    #[test]
    fn the_size_limit_is_checked() {
        for bad in [MIN_BATCH_BYTES - 1, MAX_TRANSACTION_BYTES + 1] {
            let options = GatherOptions {
                max_batch_bytes: bad,
                ..GatherOptions::default()
            };
            assert_eq!(Gatherer::new(options).unwrap_err(), Error::InvalidValue);
        }
        GatherOptions::default().check().unwrap();
    }
}
