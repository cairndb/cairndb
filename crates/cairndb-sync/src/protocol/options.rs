//! The options of sync (`spec/sync.md` section 16), in one struct with their defaults. Every
//! trade-off is an option; the safety floors (sealing, signing, every check on receipt, the
//! order of sending) are not.

use cairndb_crypto::DEFAULT_PADDING_MINIMUM;

use crate::batch::{GatherOptions, MAX_TRANSACTION_BYTES, MIN_BATCH_BYTES};
use crate::error::Error;

/// When a device fetches from the relay (`when`). In every mode the connection stays open
/// while sync runs (with its keepalive), the device's own batches go as soon as they are
/// sealed, and `syncNow` starts an exchange; the modes differ in what else starts one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum When {
    /// Every `heads` push the relay sends starts an exchange. The default.
    Live,
    /// Every `interval` milliseconds; pushed `heads` only count for the status.
    Interval,
    /// Only `syncNow`; pushed `heads` only count for the status.
    Manual,
}

/// The options of sync for one relay connection, with the defaults of section 16. Whether sync
/// is on for a database, the relay's origin and local-only collections are given elsewhere:
/// sync is on for the databases added to a [`Connection`](super::Connection) while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyncOptions {
    /// `when`: default [`When::Live`].
    pub when: When,
    /// `interval`: milliseconds between exchanges in [`When::Interval`] mode, and between
    /// `getHeads` requests when the relay cannot push. Default 30,000; at least 1,000.
    pub interval: u64,
    /// `batchWindow`: milliseconds that transactions wait after one is sent, to go together.
    /// 0 sends each transaction as its own batch. Default 2,000.
    pub batch_window: u64,
    /// `maxBatchBytes`: the most bytes of canonical encodings in one batch, from 64 KiB to
    /// 4 MiB. Default 1 MiB.
    pub max_batch_bytes: usize,
    /// `catchUpMemory`: the most bytes of fetched batches held while they wait (7.6), all
    /// waiting batches of a database together; at least 8 MiB. Default 64 MiB.
    pub catch_up_memory: usize,
    /// `reportInterval`: the fewest milliseconds between two reports; at least 10,000.
    /// Default 60,000.
    pub report_interval: u64,
    /// `paddingMinimum` (`spec/encryption.md` section 11): the smallest padded length of a
    /// sealed batch or report, a power of two from 4,096 to 1,048,576. Default 4,096.
    pub padding_minimum: u64,
    /// `waitingBatchAge`: milliseconds a fetched batch waits for its epoch's key or its
    /// device's entry before it is dropped and fetched again (7.6); at least 1,000. Default
    /// 600,000 (10 minutes).
    pub waiting_batch_age: u64,
    /// `compaction`: whether the machine tells the caller how far the core may compact its log
    /// ([`Action::CompactTo`](super::Action::CompactTo), `spec/sync.md` section 8.3). Default
    /// off until the core can compact; the spec's default, on, comes with that.
    pub compaction: bool,
    /// `snapshotTransactions`: a device makes a snapshot once the transactions of the batches
    /// that became stable since the current snapshot's frontier are more than this many (8.4,
    /// "When"); at least 1. Default 10,000. A batch whose size this run did not see counts as
    /// the number of writes it holds, and 0 bytes.
    pub snapshot_transactions: u64,
    /// `snapshotBytes`: or once those batches' sealed bytes are more than this many; at least 1.
    /// Default 64 MiB.
    pub snapshot_bytes: u64,
}

/// The smallest `catchUpMemory`: 8 MiB.
pub const MIN_CATCH_UP_MEMORY: usize = 8 << 20;

/// The smallest `reportInterval`: 10 seconds.
pub const MIN_REPORT_INTERVAL: u64 = 10_000;

/// The smallest `interval`: 1 second.
pub const MIN_INTERVAL: u64 = 1_000;

/// The smallest `waitingBatchAge`: 1 second.
pub const MIN_WAITING_BATCH_AGE: u64 = 1_000;

/// The default `snapshotTransactions`: 10,000.
const DEFAULT_SNAPSHOT_TRANSACTIONS: u64 = 10_000;

/// The default `snapshotBytes`: 64 MiB.
const DEFAULT_SNAPSHOT_BYTES: u64 = 64 << 20;

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            when: When::Live,
            interval: 30_000,
            batch_window: 2_000,
            max_batch_bytes: 1 << 20,
            catch_up_memory: 64 << 20,
            report_interval: 60_000,
            padding_minimum: DEFAULT_PADDING_MINIMUM,
            waiting_batch_age: 600_000,
            compaction: false,
            snapshot_transactions: DEFAULT_SNAPSHOT_TRANSACTIONS,
            snapshot_bytes: DEFAULT_SNAPSHOT_BYTES,
        }
    }
}

impl SyncOptions {
    /// Checks every option against its allowed values.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when one is outside them.
    pub fn check(&self) -> Result<(), Error> {
        let valid = self.interval >= MIN_INTERVAL
            && (MIN_BATCH_BYTES..=MAX_TRANSACTION_BYTES).contains(&self.max_batch_bytes)
            && self.catch_up_memory >= MIN_CATCH_UP_MEMORY
            && self.report_interval >= MIN_REPORT_INTERVAL
            && self.padding_minimum.is_power_of_two()
            && (4_096..=1_048_576).contains(&self.padding_minimum)
            && self.waiting_batch_age >= MIN_WAITING_BATCH_AGE
            && self.snapshot_transactions >= 1
            && self.snapshot_bytes >= 1;
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidValue)
        }
    }

    /// The options of the batching window, for a [`Gatherer`](crate::batch::Gatherer).
    #[must_use]
    pub fn gather(&self) -> GatherOptions {
        GatherOptions {
            batch_window: self.batch_window,
            max_batch_bytes: self.max_batch_bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn defaults_are_valid_and_limits_are_checked() {
        assert_eq!(SyncOptions::default().check(), Ok(()));
        let with = |change: fn(&mut SyncOptions)| {
            let mut options = SyncOptions::default();
            change(&mut options);
            options.check()
        };
        assert_eq!(with(|o| o.batch_window = 0), Ok(()));
        assert_eq!(with(|o| o.max_batch_bytes = 4 << 20), Ok(()));
        assert_eq!(with(|o| o.snapshot_transactions = 1), Ok(()));
        assert_eq!(with(|o| o.compaction = true), Ok(()));
        for change in [
            (|o: &mut SyncOptions| o.max_batch_bytes = (64 << 10) - 1) as fn(&mut SyncOptions),
            |o| o.max_batch_bytes = (4 << 20) + 1,
            |o| o.catch_up_memory = (8 << 20) - 1,
            |o| o.report_interval = 9_999,
            |o| o.interval = 999,
            |o| o.padding_minimum = 5_000,
            |o| o.padding_minimum = 2_048,
            |o| o.padding_minimum = 2 << 20,
            |o| o.waiting_batch_age = 999,
            |o| o.snapshot_transactions = 0,
            |o| o.snapshot_bytes = 0,
        ] {
            assert_eq!(with(change), Err(Error::InvalidValue));
        }
    }
}
