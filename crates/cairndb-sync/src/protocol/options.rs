//! The options of sync (`spec/sync.md` section 16), in one struct with their defaults. Every
//! trade-off is an option; the safety floors (sealing, signing, every check on receipt, the
//! order of sending, the longest retry time a relay may set) are not.

use cairndb_crypto::{DEFAULT_PADDING_MINIMUM, padding_minimum_allowed};

use crate::batch::{GatherOptions, MAX_TRANSACTION_BYTES, MIN_BATCH_BYTES, Packing};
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

/// Where the content of attachments goes (`attachmentStore`, 7.10). Every device of a database
/// gives the same one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttachmentStore {
    /// Where the database syncs (`sync`). The default.
    #[default]
    Sync,
    /// Nowhere (`none`): content stays on the device that put it, and other devices show the
    /// attachment with the content state `noStore`.
    None,
}

/// When the content of attachments is downloaded without the app reading it
/// (`attachmentDownload`, 7.10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttachmentDownload {
    /// Never: a read asks for it. The default.
    #[default]
    OnDemand,
    /// Always, for each attachment a record shows.
    All,
    /// For each attachment a record shows whose content is at most this many bytes.
    UpTo(u64),
}

/// A wait that starts at `first` and doubles after each try, up to `max` (milliseconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    /// The first wait.
    pub first: u64,
    /// The longest wait.
    pub max: u64,
}

/// The options of sync for one relay connection, with the defaults of section 16. They are
/// given once, to [`Connection::new`](super::Connection::new), and every database added to the
/// connection uses them; a database that needs other values syncs on a connection of its own.
/// Whether sync is on for a database, the relay's origin and local-only collections are given
/// elsewhere: sync is on for the databases added to a [`Connection`](super::Connection) while
/// it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyncOptions {
    /// `when`: default [`When::Live`].
    pub when: When,
    /// `interval`: milliseconds between exchanges in [`When::Interval`] mode, and between
    /// `getHeads` requests when the relay cannot push. Default 30,000; at least 1,000.
    pub interval: u64,
    /// `batchWindow`: milliseconds that transactions wait after a batch, to go together. 0
    /// makes none wait. Default 2,000.
    pub batch_window: u64,
    /// `steadyBatchWindow`: the same after the first 5 batches of a run, so that steady editing
    /// costs fewer signatures; one below `batch_window` counts as that, and with a
    /// `batch_window` of 0 it does nothing. The first transaction this long after the last batch
    /// goes at once. Default 10,000.
    pub steady_batch_window: u64,
    /// `maxBatchBytes`: the most bytes of canonical encodings in one batch, from 64 KiB to
    /// 4 MiB. Default 1 MiB.
    pub max_batch_bytes: usize,
    /// `catchUpMemory`: the most bytes of fetched batches held while they wait (7.6), all
    /// waiting batches of a database together; at least 8 MiB. Default 64 MiB. Each database
    /// on the connection may hold this much.
    pub catch_up_memory: usize,
    /// `reportInterval`: the fewest milliseconds between two reports that only say which batches
    /// this device holds; at least 10,000. One that another device waits for goes after a minute
    /// at the latest (8.1). Default 3,600,000 (an hour): each report costs every device of the
    /// database about 4 KB.
    pub report_interval: u64,
    /// `paddingMinimum` (`spec/encryption.md` section 11): the smallest padded length of a
    /// sealed batch or report, a power of two from 4,096 to 1,048,576. Default 4,096.
    pub padding_minimum: u64,
    /// `compressBeforeEncryption` (`spec/encryption.md` section 4.6): whether this device
    /// compresses the batches and snapshots it makes, before it encrypts them. Default true: a
    /// large transfer of real text takes about a third to a half fewer bytes, a single small
    /// edit the same. Off, on every device, for an app whose synced records hold both secrets
    /// and text that someone else can choose: the size of a compressed batch can then tell the
    /// relay a little about the secret (`spec/threat-model.md` section 5.15). Received data is
    /// read in both forms, whatever this says.
    pub compress_before_encryption: bool,
    /// `waitingBatchAge`: milliseconds a fetched batch waits for its epoch's key or its
    /// device's entry before it is dropped and fetched again (7.6); at least 1,000. Default
    /// 600,000 (10 minutes).
    pub waiting_batch_age: u64,
    /// `snapshotTransactions`: a device makes a snapshot once the transactions of the batches
    /// that became stable since the current snapshot's frontier are more than this many (8.4,
    /// "When"); at least 1. Default 10,000. A batch whose size this run did not see counts as
    /// the number of writes it holds, and 0 bytes.
    pub snapshot_transactions: u64,
    /// `snapshotBytes`: or once those batches' sealed bytes are more than this many; at least 1.
    /// Default 64 MiB.
    pub snapshot_bytes: u64,
    /// `maxSnapshotBytes`: the largest snapshot that a joining device takes, by the size of its
    /// blob and by that of its content before compression, as its header gives both (8.4,
    /// "Using one"); one larger is not taken, with the notice
    /// [`SnapshotNotTaken`](super::Notice::SnapshotNotTaken) `tooLarge`. This device makes none
    /// larger either (8.4, "When"). At least 1 MiB. Default 1 GiB.
    pub max_snapshot_bytes: u64,
    /// `keepAlive`: milliseconds without sending after which the device sends `ping` (4.2), from
    /// 5,000 to 60,000 (the relay closes a connection silent for 90 seconds). Default 25,000.
    pub keep_alive: u64,
    /// `deadAfter`: milliseconds without any message from the relay after which the connection
    /// is dead and opened again (4.2), longer (up to 384 seconds) while a large message that did
    /// not come in time before is waited for; from twice `keepAlive` (so that a quiet, healthy
    /// connection is not closed) to 600,000. Default 60,000.
    pub dead_after: u64,
    /// `replyTimeout`: milliseconds a request waits for its reply, once those before it are
    /// answered, before the connection is closed and opened again, as the relay may have lost
    /// it (longer for a large message, as `deadAfter`); from 10,000 to 600,000. Default
    /// 60,000. A connection gets as long to open, and 30,000 if this is less.
    pub reply_timeout: u64,
    /// `reconnect`: the backoff before connecting again after a close or a failure (4.2). The
    /// device waits a random time up to the backoff (always: it stops every client of a relay
    /// connecting again at once), and the backoff starts again from `first` once a connection
    /// lasted a minute. `first` at least 1,000; `max` at least `first` and 10,000 (so the random
    /// waits spread), and at most 24 hours. Default 1,000 and 60,000.
    pub reconnect: Backoff,
    /// `joinRetry`: the backoff of a joining database that is not added yet before it logs in
    /// again (9.3). `first` at least 5,000; `max` at least `first` and 10,000 (within the
    /// relay's 10 logins a minute per address, section 14), and at most 24 hours. Default
    /// 5,000 and 60,000.
    pub join_retry: Backoff,
    /// `retryLater`: milliseconds a database waits before it tries again a request the relay
    /// refused with an error to fix or to report for one item, or with a retry error that gave
    /// no time (section 13), and the first wait before it sends again what the relay had no room
    /// for (7.5). From 1,000 to 24 hours. Default 60,000.
    pub retry_later: u64,
    /// `pairingLifetime`: milliseconds a pairing lasts on each side from its start (9.3), from
    /// 60,000 to 600,000. The upper bound is a floor: the relay deletes a mailbox 10 minutes
    /// after its first put (9.4), and its slots can then be written again; the cap bounds each
    /// side to a mailbox life it starts or that starts after it (an onlooker's early first put
    /// is the case left, 9.3). A shorter pairing leaves a shown code usable for less time. A joined
    /// device that is not added has 10 minutes after the pairing's end, whatever this option,
    /// so that a partner with a longer lifetime still has time to add it. Default 600,000.
    pub pairing_lifetime: u64,
    /// `transferTimeout`: milliseconds a request of an attachment's transfer (a part of 1 MiB
    /// at most) waits for its answer before it is forgotten and tried again after
    /// `retryLater` (7.10). From 10,000 to 24 hours; a slow link needs more than the default
    /// (1 MiB in five minutes is about 3.5 KB/s). Default 300,000.
    pub transfer_timeout: u64,
    /// `attachmentRetryMax`: the most milliseconds before content that `attachmentDownload`
    /// wants, and the relay does not have, is asked for again without a read (7.10). The first
    /// wait is `retryLater`, and each is twice the last up to this; one shorter than
    /// `retryLater` counts as that. After bytes that came were thrown away, the first wait is
    /// this, and each is twice the last with no longest. From 1,000 to 24 hours. Default
    /// 3,600,000 (an hour).
    pub attachment_retry_max: u64,
    /// `attachmentStore`: default [`AttachmentStore::Sync`].
    pub attachment_store: AttachmentStore,
    /// `attachmentDownload`: default [`AttachmentDownload::OnDemand`]. It takes what current
    /// devices put, up to 4 GiB each whatever the collection's `maxSize`.
    pub attachment_download: AttachmentDownload,
    /// Whether the app gives an admission value when asked, by
    /// [`Action::AdmissionNeeded`](super::Action::AdmissionNeeded), each time a new database is
    /// about to be created on the relay (7.2 step 3). It then replaces a fixed value in
    /// [`NewDatabase::admission`](super::NewDatabase::admission). Default false.
    pub ask_admission: bool,
    /// What a device sets aside above one cut-off, and above all of them, in bytes (6.6). Fixed
    /// for apps: a test sets less, to pass it with little work.
    #[doc(hidden)]
    pub removed_work: (u64, u64),
}

/// The smallest `transferTimeout`: 10 seconds.
const MIN_TRANSFER_TIMEOUT: u64 = 10_000;

/// The smallest `catchUpMemory`: 8 MiB.
pub const MIN_CATCH_UP_MEMORY: usize = 8 << 20;

/// The smallest `reportInterval`: 10 seconds.
pub const MIN_REPORT_INTERVAL: u64 = 10_000;

/// The smallest `interval`: 1 second.
pub const MIN_INTERVAL: u64 = 1_000;

/// The smallest `waitingBatchAge`: 1 second.
pub const MIN_WAITING_BATCH_AGE: u64 = 1_000;

/// The longest wait a relay's retry time may set: 24 hours (section 14). A floor, not an option:
/// a hostile relay cannot stop sync for longer. It is also the longest `reconnect.max`,
/// `joinRetry.max`, `retryLater` and `attachmentRetryMax`.
pub(crate) const MAX_RETRY_WAIT: u64 = 24 * 60 * 60 * 1000;

/// The smallest `keepAlive`: 5 seconds.
const MIN_KEEP_ALIVE: u64 = 5_000;

/// The largest `keepAlive`: 60 seconds, under the 90 seconds of silence after which the relay
/// closes a connection (4.2).
const MAX_KEEP_ALIVE: u64 = 60_000;

/// The longest `deadAfter` and `replyTimeout`: 10 minutes.
const MAX_TIMEOUT: u64 = 600_000;

/// The shortest `replyTimeout`: 10 seconds.
const MIN_REPLY_TIMEOUT: u64 = 10_000;

/// The smallest `reconnect.first`: 1 second, over which the devices of a restarted relay
/// spread their first reconnects.
const MIN_RECONNECT: u64 = 1_000;

/// The smallest `reconnect.max` and `joinRetry.max`: 10 seconds, so that random waits spread
/// and a joining database logs in at most about 6 times a minute. Random reconnect waits
/// average half the backoff, so reconnects alone may pass section 14's 10 logins a minute;
/// the relay's `rateLimited` then sets the wait.
const MIN_BACKOFF_MAX: u64 = 10_000;

/// The smallest `joinRetry.first`: 5 seconds.
const MIN_JOIN_RETRY: u64 = 5_000;

/// The smallest `retryLater` and `attachmentRetryMax`: 1 second.
pub(crate) const MIN_RETRY: u64 = 1_000;

/// The shortest `pairingLifetime`: 1 minute.
const MIN_PAIRING_LIFETIME: u64 = 60_000;

/// The longest `pairingLifetime`, and the time after a pairing's end for a joined device to
/// be added: 10 minutes, the relay's mailbox life (9.4). A floor: it bounds a pairing to a
/// mailbox life its own side starts, or one that starts after it (an onlooker who saw the code
/// can still make the first put early, 9.3); and a not-added window of the longest lifetime
/// covers a partner whose lifetime is longer than this device's.
pub(crate) const MAX_PAIRING_LIFETIME: u64 = 10 * 60 * 1000;

/// The most a device sets aside of one device id above one cut-off, as `cost` in
/// `database/removed_work.rs` counts it; the last batch may pass it. That is some 60,000 small
/// edits: far more than honest work done before a device learns that it was removed, and little on
/// a phone's disk.
pub(super) const MAX_REMOVED_WORK: u64 = 16 << 20;

/// The most a device sets aside of all device ids of a database, each above its cut-off as it is
/// now; the last batch may pass it. A device removed with others it added has several ids.
pub(super) const MAX_REMOVED_WORK_OF_ALL: u64 = 64 << 20;

/// The default `snapshotTransactions`: 10,000.
const DEFAULT_SNAPSHOT_TRANSACTIONS: u64 = 10_000;

/// The default `snapshotBytes`: 64 MiB.
const DEFAULT_SNAPSHOT_BYTES: u64 = 64 << 20;

/// The default `maxSnapshotBytes`: 1 GiB.
const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 1 << 30;

/// The smallest `maxSnapshotBytes`: 1 MiB.
const MIN_MAX_SNAPSHOT_BYTES: u64 = 1 << 20;

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            when: When::Live,
            interval: 30_000,
            batch_window: 2_000,
            steady_batch_window: 10_000,
            max_batch_bytes: 1 << 20,
            catch_up_memory: 64 << 20,
            report_interval: 3_600_000,
            padding_minimum: DEFAULT_PADDING_MINIMUM,
            compress_before_encryption: true,
            waiting_batch_age: 600_000,
            snapshot_transactions: DEFAULT_SNAPSHOT_TRANSACTIONS,
            snapshot_bytes: DEFAULT_SNAPSHOT_BYTES,
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            keep_alive: 25_000,
            dead_after: 60_000,
            reply_timeout: 60_000,
            reconnect: Backoff {
                first: 1_000,
                max: 60_000,
            },
            join_retry: Backoff {
                first: 5_000,
                max: 60_000,
            },
            retry_later: 60_000,
            pairing_lifetime: 10 * 60 * 1000,
            transfer_timeout: 300_000,
            attachment_retry_max: 60 * 60 * 1000,
            attachment_store: AttachmentStore::Sync,
            attachment_download: AttachmentDownload::OnDemand,
            ask_admission: false,
            removed_work: (MAX_REMOVED_WORK, MAX_REMOVED_WORK_OF_ALL),
        }
    }
}

impl SyncOptions {
    /// How this device packs its transactions into batches.
    pub(crate) fn packing(&self) -> Packing {
        Packing {
            compress: self.compress_before_encryption,
            padding_minimum: self.padding_minimum,
        }
    }

    /// Checks every option against its allowed values.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when one is outside them; [`SyncOptions::invalid_option`] names
    /// it.
    pub fn check(&self) -> Result<(), Error> {
        match self.invalid_option() {
            None => Ok(()),
            Some(_) => Err(Error::InvalidValue),
        }
    }

    /// The name in `spec/sync.md` section 16 (`keepAlive`, not `keep_alive`: the names are the
    /// same in every language) of the first option outside its allowed values, for the message
    /// of `invalidValue`; `None` when every one is valid.
    #[must_use]
    pub fn invalid_option(&self) -> Option<&'static str> {
        let keep_alive = self.keep_alive;
        let checks = [
            ("interval", self.interval >= MIN_INTERVAL),
            (
                "maxBatchBytes",
                (MIN_BATCH_BYTES..=MAX_TRANSACTION_BYTES).contains(&self.max_batch_bytes),
            ),
            ("catchUpMemory", self.catch_up_memory >= MIN_CATCH_UP_MEMORY),
            (
                "reportInterval",
                self.report_interval >= MIN_REPORT_INTERVAL,
            ),
            (
                "paddingMinimum",
                padding_minimum_allowed(self.padding_minimum),
            ),
            (
                "waitingBatchAge",
                self.waiting_batch_age >= MIN_WAITING_BATCH_AGE,
            ),
            ("snapshotTransactions", self.snapshot_transactions >= 1),
            ("snapshotBytes", self.snapshot_bytes >= 1),
            (
                "maxSnapshotBytes",
                self.max_snapshot_bytes >= MIN_MAX_SNAPSHOT_BYTES,
            ),
            (
                "keepAlive",
                (MIN_KEEP_ALIVE..=MAX_KEEP_ALIVE).contains(&keep_alive),
            ),
            (
                "deadAfter",
                (keep_alive.saturating_mul(2)..=MAX_TIMEOUT).contains(&self.dead_after),
            ),
            (
                "replyTimeout",
                (MIN_REPLY_TIMEOUT..=MAX_TIMEOUT).contains(&self.reply_timeout),
            ),
            ("reconnect", backoff_valid(self.reconnect, MIN_RECONNECT)),
            (
                "retryLater",
                (MIN_RETRY..=MAX_RETRY_WAIT).contains(&self.retry_later),
            ),
            ("joinRetry", backoff_valid(self.join_retry, MIN_JOIN_RETRY)),
            (
                "pairingLifetime",
                (MIN_PAIRING_LIFETIME..=MAX_PAIRING_LIFETIME).contains(&self.pairing_lifetime),
            ),
            (
                "transferTimeout",
                (MIN_TRANSFER_TIMEOUT..=MAX_RETRY_WAIT).contains(&self.transfer_timeout),
            ),
            (
                "attachmentRetryMax",
                (MIN_RETRY..=MAX_RETRY_WAIT).contains(&self.attachment_retry_max),
            ),
        ];
        checks
            .into_iter()
            .find_map(|(name, valid)| (!valid).then_some(name))
    }

    /// The options of the batching window, for a [`Gatherer`](crate::batch::Gatherer).
    #[must_use]
    pub fn gather(&self) -> GatherOptions {
        GatherOptions {
            batch_window: self.batch_window,
            steady_batch_window: self.steady_batch_window,
            max_batch_bytes: self.max_batch_bytes,
        }
    }
}

/// Whether a backoff's `first` is at least `min_first`, and its `max` at least `first` and
/// 10 seconds and at most 24 hours.
fn backoff_valid(backoff: Backoff, min_first: u64) -> bool {
    backoff.first >= min_first
        && backoff.max >= backoff.first.max(MIN_BACKOFF_MAX)
        && backoff.max <= MAX_RETRY_WAIT
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn defaults_are_valid_and_limits_are_checked() {
        type Change<'a> = &'a dyn Fn(&mut SyncOptions);
        assert_eq!(SyncOptions::default().check(), Ok(()));
        assert_eq!(SyncOptions::default().invalid_option(), None);
        let backoff = |first, max| Backoff { first, max };
        let with = |change: Change<'_>| {
            let mut options = SyncOptions::default();
            change(&mut options);
            options
        };
        let valid: [Change<'_>; 24] = [
            &|o| o.batch_window = 0,
            &|o| o.max_batch_bytes = 4 << 20,
            &|o| o.snapshot_transactions = 1,
            &|o| o.keep_alive = 5_000,
            &|o| {
                o.keep_alive = 60_000;
                o.dead_after = 120_000;
            },
            &|o| o.dead_after = 50_000,
            &|o| o.dead_after = 600_000,
            &|o| o.reply_timeout = 10_000,
            &|o| o.reply_timeout = 600_000,
            &|o| o.reconnect = backoff(1_000, 10_000),
            &|o| o.reconnect = backoff(20_000, 20_000),
            &|o| o.reconnect.max = MAX_RETRY_WAIT,
            &|o| o.join_retry = backoff(5_000, 10_000),
            &|o| o.join_retry = backoff(20_000, 20_000),
            &|o| o.join_retry.max = MAX_RETRY_WAIT,
            &|o| o.retry_later = 1_000,
            &|o| o.retry_later = MAX_RETRY_WAIT,
            &|o| o.pairing_lifetime = 60_000,
            &|o| o.pairing_lifetime = 600_000,
            &|o| o.interval = 1_000,
            &|o| o.transfer_timeout = 10_000,
            &|o| o.transfer_timeout = MAX_RETRY_WAIT,
            &|o| o.attachment_retry_max = 1_000,
            &|o| o.attachment_retry_max = MAX_RETRY_WAIT,
        ];
        for change in valid {
            assert_eq!(with(change).invalid_option(), None);
        }
        let invalid: [(Change<'_>, &str); 35] = [
            (&|o| o.max_batch_bytes = (64 << 10) - 1, "maxBatchBytes"),
            (&|o| o.max_batch_bytes = (4 << 20) + 1, "maxBatchBytes"),
            (&|o| o.catch_up_memory = (8 << 20) - 1, "catchUpMemory"),
            (&|o| o.report_interval = 9_999, "reportInterval"),
            (&|o| o.interval = 999, "interval"),
            (&|o| o.padding_minimum = 5_000, "paddingMinimum"),
            (&|o| o.padding_minimum = 2_048, "paddingMinimum"),
            (&|o| o.padding_minimum = 2 << 20, "paddingMinimum"),
            (&|o| o.waiting_batch_age = 999, "waitingBatchAge"),
            (&|o| o.snapshot_transactions = 0, "snapshotTransactions"),
            (&|o| o.snapshot_bytes = 0, "snapshotBytes"),
            (&|o| o.keep_alive = 4_999, "keepAlive"),
            (&|o| o.keep_alive = 60_001, "keepAlive"),
            (&|o| o.dead_after = 49_999, "deadAfter"),
            (&|o| o.dead_after = 600_001, "deadAfter"),
            (&|o| o.keep_alive = 40_000, "deadAfter"),
            (&|o| o.reply_timeout = 9_999, "replyTimeout"),
            (&|o| o.reply_timeout = 600_001, "replyTimeout"),
            (&|o| o.reconnect.first = 999, "reconnect"),
            (&|o| o.reconnect.max = 9_999, "reconnect"),
            (&|o| o.reconnect = backoff(20_000, 19_999), "reconnect"),
            (&|o| o.reconnect.max = MAX_RETRY_WAIT + 1, "reconnect"),
            (&|o| o.join_retry.first = 4_999, "joinRetry"),
            (&|o| o.join_retry.max = 9_999, "joinRetry"),
            (&|o| o.join_retry = backoff(20_000, 19_999), "joinRetry"),
            (&|o| o.join_retry.max = MAX_RETRY_WAIT + 1, "joinRetry"),
            (&|o| o.retry_later = 999, "retryLater"),
            (&|o| o.retry_later = MAX_RETRY_WAIT + 1, "retryLater"),
            (&|o| o.pairing_lifetime = 59_999, "pairingLifetime"),
            (&|o| o.pairing_lifetime = 600_001, "pairingLifetime"),
            (&|o| o.max_batch_bytes = 0, "maxBatchBytes"),
            (&|o| o.transfer_timeout = 9_999, "transferTimeout"),
            (&|o| o.attachment_retry_max = 999, "attachmentRetryMax"),
            (
                &|o| o.attachment_retry_max = MAX_RETRY_WAIT + 1,
                "attachmentRetryMax",
            ),
            (
                &|o| o.transfer_timeout = MAX_RETRY_WAIT + 1,
                "transferTimeout",
            ),
        ];
        for (change, name) in invalid {
            let options = with(change);
            assert_eq!(options.invalid_option(), Some(name));
            assert_eq!(options.check(), Err(Error::InvalidValue));
        }
    }
}
