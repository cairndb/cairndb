//! Gathering a device's own transactions into batches (`spec/sync.md` section 7.5,
//! "Batching"): the first transaction after a quiet time goes at once and starts a window; the
//! transactions made during the window wait, and go together when it ends, which starts the
//! next window. The caller gives the time; the gatherer reads no clock.

use std::collections::VecDeque;

use super::format::MAX_TRANSACTION_BYTES;
use super::transaction::span;
use crate::error::Error;

/// How a device gathers its transactions into batches: options of sync (`spec/sync.md` section
/// 16), with their defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GatherOptions {
    /// `batchWindow`: how long, in milliseconds, transactions wait after one is sent, to go
    /// together. 0 sends every transaction as its own batch. Default 2,000.
    pub batch_window: u64,
    /// `maxBatchBytes`: the most bytes of canonical encodings in one batch, from 64 KiB to
    /// 4 MiB. A transaction larger than this is a batch on its own. Default 1 MiB.
    pub max_batch_bytes: usize,
}

/// The smallest `maxBatchBytes`: 64 KiB.
pub const MIN_BATCH_BYTES: usize = 64 << 10;

impl Default for GatherOptions {
    fn default() -> Self {
        Self {
            batch_window: 2_000,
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

/// A device's own transactions waiting to be sealed into batches. Each group it returns is the
/// transactions of one batch, in order. Waiting loses nothing: the transactions are in the log
/// already, and the next start of sync gathers them again.
#[derive(Clone, Debug)]
pub struct Gatherer {
    options: GatherOptions,
    waiting: VecDeque<Vec<u8>>,
    /// When the current window ends; `None` in a quiet time.
    window_ends: Option<u64>,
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
            window_ends: None,
        })
    }

    /// Adds a transaction the device made at `now` (milliseconds), in its canonical encoding.
    /// Returns the batches to seal and send now: those of a window that has ended, and this
    /// transaction alone if it comes after a quiet time.
    pub fn add(&mut self, transaction: Vec<u8>, now: u64) -> Vec<Vec<Vec<u8>>> {
        let mut ready = self.poll(now);
        if self.window_ends.is_none() {
            ready.push(vec![transaction]);
            self.window_ends = Some(now.saturating_add(self.options.batch_window));
        } else {
            self.waiting.push_back(transaction);
        }
        ready
    }

    /// The batches to seal and send at `now`: if the window has ended, the transactions that
    /// waited, which start the next window; if none waited, a quiet time begins.
    pub fn poll(&mut self, now: u64) -> Vec<Vec<Vec<u8>>> {
        match self.window_ends {
            Some(ends) if now >= ends => {
                if self.waiting.is_empty() {
                    self.window_ends = None;
                    Vec::new()
                } else {
                    self.flush(now)
                }
            }
            _ => Vec::new(),
        }
    }

    /// Ends the window now (`flushSync`, `spec/sync.md` section 15): the transactions that
    /// waited, as batches to seal and send, which start the next window. Each batch holds the
    /// transactions of one device id, in order.
    pub fn flush(&mut self, now: u64) -> Vec<Vec<Vec<u8>>> {
        if self.waiting.is_empty() {
            return Vec::new();
        }
        self.window_ends = Some(now.saturating_add(self.options.batch_window));
        let mut batches = Vec::new();
        let mut batch: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0;
        let mut device_id = None;
        for transaction in self.waiting.drain(..) {
            // One device id per batch: the core may take a new one (storage.md 4.5).
            let id = span(&transaction).map(|span| span.device_id);
            if !batch.is_empty()
                && (bytes + transaction.len() > self.options.max_batch_bytes || id != device_id)
            {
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

    /// When the current window ends, for the caller's timer; `None` in a quiet time.
    #[must_use]
    pub fn wakes_at(&self) -> Option<u64> {
        self.window_ends
    }

    /// How many transactions wait.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.waiting.len()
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

    #[test]
    fn a_batch_holds_one_device_ids_transactions() {
        use crate::batch::transaction::tests::transaction;
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        let (a, c) = ([0xa1; 16], [0xcc; 16]);
        g.add(transaction(a, 1, 1), 0);
        g.add(transaction(a, 2, 1), 10);
        g.add(transaction(c, 1, 1), 20);
        g.add(transaction(c, 2, 1), 30);
        g.add(transaction(a, 3, 1), 40);
        let groups: Vec<usize> = g.poll(2_000).iter().map(Vec::len).collect();
        assert_eq!(groups, [1, 2, 1]);
    }

    #[test]
    fn the_first_goes_at_once_and_the_rest_wait_for_the_window() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        assert_eq!(sizes(&g.add(vec![0; 1], 1_000)), [[1]]);
        assert_eq!(g.wakes_at(), Some(3_000));
        assert_eq!(sizes(&g.add(vec![0; 2], 1_500)), Vec::<Vec<usize>>::new());
        assert_eq!(sizes(&g.add(vec![0; 3], 2_999)), Vec::<Vec<usize>>::new());
        assert_eq!(sizes(&g.poll(2_999)), Vec::<Vec<usize>>::new());
        assert_eq!(sizes(&g.poll(3_000)), [[2, 3]]);
        // The next window started at 3,000; nothing waits, so at its end a quiet time begins.
        assert_eq!(g.wakes_at(), Some(5_000));
        assert_eq!(sizes(&g.poll(5_000)), Vec::<Vec<usize>>::new());
        assert_eq!(g.wakes_at(), None);
        assert_eq!(sizes(&g.add(vec![0; 4], 9_000)), [[4]]);
    }

    #[test]
    fn a_late_poll_sends_what_waited_before_the_new_one_waits() {
        let mut g = gatherer(2_000, MIN_BATCH_BYTES);
        g.add(vec![0; 1], 0);
        g.add(vec![0; 2], 10);
        // No poll until well after the window: what waited goes, and the new one waits.
        assert_eq!(sizes(&g.add(vec![0; 3], 10_000)), [[2]]);
        assert_eq!(g.waiting(), 1);
        assert_eq!(sizes(&g.poll(12_000)), [[3]]);
    }

    #[test]
    fn a_window_of_zero_sends_each_alone() {
        let mut g = gatherer(0, MIN_BATCH_BYTES);
        for i in 1..5 {
            assert_eq!(sizes(&g.add(vec![0; i], 7)), [[i]]);
        }
    }

    #[test]
    fn batches_stay_under_the_size_limit_and_large_ones_go_alone() {
        let max = MIN_BATCH_BYTES;
        let mut g = gatherer(1_000, max);
        g.add(vec![0; 1], 0);
        for size in [max / 2, max / 2, 1, max + 5, 3, 4] {
            g.add(vec![0; size], 1);
        }
        assert_eq!(
            sizes(&g.flush(2)),
            [vec![max / 2, max / 2], vec![1], vec![max + 5], vec![3, 4]]
        );
        assert_eq!(g.wakes_at(), Some(1_002), "a flush starts the next window");
    }

    #[test]
    fn the_size_limit_is_checked() {
        for bad in [MIN_BATCH_BYTES - 1, MAX_TRANSACTION_BYTES + 1] {
            let options = GatherOptions {
                batch_window: 0,
                max_batch_bytes: bad,
            };
            assert_eq!(Gatherer::new(options).unwrap_err(), Error::InvalidValue);
        }
        GatherOptions::default().check().unwrap();
    }
}
