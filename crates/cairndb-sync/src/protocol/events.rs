//! What the caller gives the state machine ([`Event`]) and what it gets back ([`Action`]).
//! The machine does no input or output: the caller moves the bytes, keeps the time, stores
//! what it is told to, and hands transactions to the core.

use std::collections::BTreeMap;

use crate::batch::{Link, OwnChain};
use crate::device_list::{DeviceId, SyncId};

/// Something that happened, for [`Connection::handle`](super::Connection::handle).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event<'a> {
    /// The app starts sync: the machine connects.
    Start,
    /// The app stops sync: the machine closes the connection and stays off.
    Stop,
    /// The connection the machine asked for is open.
    Connected,
    /// The connection closed or failed, or could not be opened.
    Closed,
    /// A message came from the relay.
    Received(&'a [u8]),
    /// The time [`Connection::wakes_at`](super::Connection::wakes_at) gave came.
    Timer,
    /// The core made transactions on this device (its own entries, in order, as canonical
    /// encodings).
    Transactions {
        /// The database.
        sync_id: SyncId,
        /// The transactions.
        transactions: Vec<Vec<u8>>,
    },
    /// The core took the transactions of the last [`Action::Apply`] for this database.
    Applied {
        /// The database.
        sync_id: SyncId,
        /// The core's version vector after it.
        version_vector: BTreeMap<DeviceId, u64>,
        /// The places, in that `Apply`, of the transactions the core refused.
        refused: Vec<usize>,
    },
    /// The app ends the batching window now (`flushSync`).
    Flush {
        /// The database.
        sync_id: SyncId,
    },
    /// The app asks for an exchange now (`syncNow`).
    SyncNow,
    /// The app read the notices of a database.
    ClearNotices {
        /// The database.
        sync_id: SyncId,
    },
    /// Device list entries made on this device and their grants (from pairing), to send.
    AppendEntries {
        /// The database.
        sync_id: SyncId,
        /// The entries, parents first.
        entries: Vec<Vec<u8>>,
        /// The grants.
        grants: Vec<Vec<u8>>,
    },
}

/// Something the caller does, in the order given: a store or a record comes before the
/// message that depends on it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Open the connection to the relay; then give [`Event::Connected`] or [`Event::Closed`].
    Connect,
    /// Close the connection; no [`Event::Closed`] is needed.
    Close,
    /// Send this message.
    Send(Vec<u8>),
    /// Hand these transactions to the core (`apply`), then give [`Event::Applied`].
    Apply {
        /// The database.
        sync_id: SyncId,
        /// The transactions, as canonical encodings.
        transactions: Vec<Vec<u8>>,
    },
    /// Quarantine these transactions (`spec/storage.md` section 5.7).
    Quarantine {
        /// The database.
        sync_id: SyncId,
        /// The transactions.
        transactions: Vec<Vec<u8>>,
        /// Why.
        reason: QuarantineReason,
    },
    /// Keep this device list entry.
    StoreEntry {
        /// The database.
        sync_id: SyncId,
        /// The entry.
        entry: Vec<u8>,
    },
    /// Keep this grant to this device.
    StoreGrant {
        /// The database.
        sync_id: SyncId,
        /// The grant.
        grant: Vec<u8>,
    },
    /// Keep this received batch and its link.
    StoreBatch {
        /// The database.
        sync_id: SyncId,
        /// Its device id.
        device_id: DeviceId,
        /// Its number.
        number: u64,
        /// The sealed batch.
        object: Vec<u8>,
        /// What the batches next to it are checked against.
        link: Link,
    },
    /// Record this device's own new batch and the end of its chain, in the database and in the
    /// record outside the file, before it is sent (7.5, "Sealing").
    RecordOwnBatch {
        /// The database.
        sync_id: SyncId,
        /// The chain, moved past the batch.
        chain: OwnChain,
        /// The sealed batch, sent as these same bytes every time.
        object: Vec<u8>,
        /// How many transactions it holds, for the status after a restart.
        transactions: usize,
    },
    /// Keep these as the device list entries and grants still to send, in place of the ones
    /// kept before (none when both are empty).
    Outbox {
        /// The database.
        sync_id: SyncId,
        /// The entries, parents first.
        entries: Vec<Vec<u8>>,
        /// The grants.
        grants: Vec<Vec<u8>>,
    },
    /// The relay stored the new database (`createDatabase`): a restart logs in rather than
    /// creating it again.
    Created {
        /// The database.
        sync_id: SyncId,
    },
    /// The relay holds this own batch: its sealed bytes need not be kept for sending.
    Acknowledged {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The batch number.
        number: u64,
    },
}

/// One of the device's own sealed batches the relay has not acknowledged, as
/// [`Action::RecordOwnBatch`] gave it: kept until [`Action::Acknowledged`], and given back to
/// [`DatabaseSync::resume`](super::DatabaseSync::resume) after a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unacknowledged {
    /// The sealed batch.
    pub object: Vec<u8>,
    /// How many transactions it holds.
    pub transactions: usize,
}

/// The random source failed while [`Connection::handle`](super::Connection::handle) took an
/// event in. The machine's state is whole: what it did before the failure is in `actions`,
/// which the caller carries out as usual, and the step that needed random bytes is tried again
/// at the next event.
#[derive(Debug)]
pub struct Failed<E> {
    /// The actions of the event up to the failure, in order.
    pub actions: Vec<Action>,
    /// The random source's error.
    pub error: E,
}

/// Why transactions are quarantined (`spec/storage.md` section 5.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QuarantineReason {
    /// Their device was removed, and they come after its cut-off.
    Removed,
}
