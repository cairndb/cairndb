//! Sync status for the app (`spec/sync.md` section 15), as data. CairnDB decides nothing the
//! person sees: the app reads this and chooses what, if anything, to show.

use crate::device_list::{DeviceId, Fingerprint, Hash};
use crate::snapshot::SnapshotId;

use super::change::PendingChange;
use super::codes::ErrorCode;
use super::events::QuarantineReason;

/// The sync status of one database.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// Where sync of the database is.
    pub state: State,
    /// This device's own transactions not yet acknowledged by the relay: gathered, sealed or
    /// sent.
    pub pending_up: usize,
    /// Batches the relay announced that this device does not hold yet.
    pub pending_down: u64,
    /// Transactions held back until others arrive (7.6), and the device ids they come from.
    pub waiting_for: WaitingFor,
    /// The time of the last exchange that succeeded.
    pub last_exchange: Option<u64>,
    /// The last error, and when the device will try again, if it will.
    pub error: Option<StatusError>,
    /// Notices, each until the app clears it.
    pub notices: Vec<Notice>,
    /// The devices of the list.
    pub devices: Vec<DeviceStatus>,
    /// Device list entries not yet stored by the relay: this device's (removals, a leave, a
    /// reset, new keys, entries from pairing) and those it passes on because the relay lacks
    /// them.
    pub pending_entries: usize,
    /// The change of devices the app asked for that the relay has not taken yet, and what it
    /// waits for (7.7, 7.8). Until it is made, the devices it removes are current.
    pub change: Option<PendingChange>,
    /// Whether a recovery (7.3) waits for the recovery words again, after a restart.
    pub needs_words: bool,
    /// The relay's current snapshot, as its heads last named it (8.4).
    pub snapshot: Option<SnapshotId>,
    /// Attachment content this device must still upload (7.10). The sync machine knows
    /// nothing of attachments and gives none; the host that runs it against the database
    /// fills it in.
    pub pending_attachments: PendingAttachments,
}

/// Attachment content this device must still upload (`spec/sync.md` section 15).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PendingAttachments {
    /// How many streams.
    pub streams: u64,
    /// Their bytes, as stored encrypted.
    pub bytes: u64,
}

impl PendingAttachments {
    /// `streams` streams of `bytes` bytes in all.
    #[must_use]
    pub fn new(streams: u64, bytes: u64) -> Self {
        Self { streams, bytes }
    }
}

/// An attachment a record shows, as a notice or an update names it: its collection, the
/// record's key and the attachment id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct AttachmentRef {
    /// The collection.
    pub collection: String,
    /// The record's key.
    pub key: String,
    /// The attachment id.
    pub id: String,
}

impl AttachmentRef {
    /// The attachment `id` of record `key` in `collection`.
    #[must_use]
    pub fn new(
        collection: impl Into<String>,
        key: impl Into<String>,
        id: impl Into<String>,
    ) -> Self {
        Self {
            collection: collection.into(),
            key: key.into(),
            id: id.into(),
        }
    }
}

/// Where sync of a database is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
    /// Sync is off or paused.
    Off,
    /// Joining: catching up before the database opens for writing (7.3).
    Joining,
    /// Connecting or logging in.
    Connecting,
    /// Exchanging with the relay.
    Syncing,
    /// Nothing is due.
    UpToDate,
    /// Waiting before connecting again (backoff, or no network); or for the key of the current
    /// epoch, which another device gives (6.5): until it comes, this device's writes are not
    /// sent; or for a batch that no key held opens, or one that counts and was refused or
    /// that transactions held back saw; or for a snapshot, when the relay deleted batches this
    /// device lacks, or when another device waits for one that this device cannot make (8.4); or
    /// for the relay to take this device's batches, or entries or a login that it refuses since
    /// it lost data (7.5); or a change of devices is pending ([`Status::change`]).
    Waiting,
    /// Stopped until the app changes something; [`Status::error`] says why.
    Stopped,
}

/// Transactions held back, with the device ids that made them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitingFor {
    /// How many transactions.
    pub transactions: usize,
    /// The device ids of those transactions, sorted.
    pub device_ids: Vec<DeviceId>,
}

/// An error, with the name of `spec/sync.md` section 13 or `spec/encryption.md` section 12.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusError {
    /// The error's name.
    pub name: &'static str,
    /// The relay's code, when the relay gave the error.
    pub code: Option<ErrorCode>,
    /// When the device will try again, if it will.
    pub retry_at: Option<u64>,
}

/// A notice for the app (section 15), until the app clears it. [`Notice::ResetAdvised`] and
/// [`Notice::OnlyInThisCopy`] stay as long as their cause does.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Notice {
    /// This device was removed; sync for the database stops.
    DeviceRemoved,
    /// No device is current; only the recovery words can go on (7.8).
    NeedsReset,
    /// Devices removed each other, or a device signed two histories (6.4 step 9), or only
    /// removed devices held the key of a batch that counts (7.8), or a removal cut off less than
    /// the snapshot this device started from covers (8.4).
    ResetAdvised,
    /// Entries that came later show that this device, removed only with the one that added it,
    /// is current after all (6.4); sync goes on.
    Reinstated,
    /// The reset the app asked for was not made, and nothing was signed (7.8 step 4): the
    /// list the relay holds names a device the person was not shown (`listChanged`), this device
    /// was removed meanwhile (`deviceRemoved`), or the error's name. The status shows the list as it is
    /// now, for the person to choose again.
    ResetNotMade {
        /// `listChanged`, `deviceRemoved`, or the error's name.
        reason: &'static str,
    },
    /// A removal or a reset made here left out batches of `device` that the relay held when it was
    /// asked for, since this device did not get them or could not prove them (7.7, 7.8). Or a
    /// cut-off excludes batches of this device's earlier keys, or writes that only another copy of
    /// its files could send, and they do not move (7.5).
    BatchesLeftOut {
        /// The device that wrote them.
        device: Fingerprint,
        /// How many.
        batches: u64,
    },
    /// Only this device's files hold changes made with its earlier keys, before the files were
    /// copied or put back from a backup, or as such a copy: they were never sent, and whether
    /// another copy sends them is not known (7.9). It stays, though the app clears it, until
    /// they come, move, or a cut-off excludes them.
    OnlyInThisCopy {
        /// The earlier keys, as the device list names them.
        device: Fingerprint,
        /// How many transactions.
        changes: u64,
    },
    /// A reset made here undid the removal of `device` by `by`, which it did not keep: what `device`
    /// had sent, and that removal set aside, counts again (7.8). It is a thief's removal, or an
    /// honest one of a device that is gone too.
    RemovalUndone {
        /// The device that was removed. It stays removed.
        device: Fingerprint,
        /// The device that signed the removal.
        by: Fingerprint,
    },
    /// This device was recovered with the recovery words and started from a snapshot whose signer
    /// was removed, since the relay had no other (8.4). Nothing shows whether it was made before
    /// the removal: a stolen device's software, with the relay's help, can make one later.
    SnapshotOfRemovedDevice {
        /// The device that signed it.
        device: Fingerprint,
    },
    /// The relay holds other bytes under this device's batch number (7.5).
    BatchConflict {
        /// The device id.
        device_id: DeviceId,
        /// The batch number.
        number: u64,
    },
    /// A device's keys signed two different batches under one number (6.6).
    Equivocation {
        /// The device id.
        device_id: DeviceId,
        /// The batch number.
        number: u64,
    },
    /// The relay seems to show this device another history than it showed the report's
    /// device (8.1).
    ForkSuspected {
        /// The report's device.
        device: Fingerprint,
    },
    /// This device was recovered with the recovery words, and the identity's grant of this epoch
    /// did not hold its key (7.3): what was sealed under it is not shown. A stolen device may have
    /// started the epoch; removing the devices the person does not hold settles it.
    KeyNotRecovered {
        /// The epoch.
        epoch: u32,
    },
    /// The relay answered `conflict` for an own batch with bytes no holder of the epoch's key
    /// made for that number (7.5): this device keeps its keys and tries again later.
    RelayFault {
        /// The device id.
        device_id: DeviceId,
        /// The batch number.
        number: u64,
    },
    /// A received batch failed its checks; the error's name says how.
    BatchRefused {
        /// The device id the batch's header names.
        device_id: DeviceId,
        /// Its number.
        number: u64,
        /// The error's name.
        error: &'static str,
    },
    /// Transactions were set aside, as `spec/storage.md` section 5.7 says.
    Quarantined {
        /// How many.
        transactions: usize,
        /// Why.
        reason: QuarantineReason,
    },
    /// A device list entry failed its checks.
    InvalidEntry {
        /// The entry's hash, if it could be read.
        hash: Option<Hash>,
        /// The error's name.
        error: &'static str,
    },
    /// Another device uses a newer protocol, entry kind or suite; this app needs updating.
    UnsupportedVersion,
    /// A snapshot the relay named is not taken (`spec/sync.md` section 8.4), and batches the
    /// relay deleted stay out of reach. It is not asked for again after `refused`, since the
    /// core refused its content (its signer is at fault, or this app is too old for it), and
    /// `tooLarge`, since its content is larger than `maxSnapshotBytes`. After `addressMismatch`,
    /// since the relay gave other bytes, it is, less and less often: the status's error says
    /// when.
    SnapshotNotTaken {
        /// The snapshot's id.
        snapshot_id: SnapshotId,
        /// `refused`, `tooLarge` or `addressMismatch`.
        reason: &'static str,
    },
    /// The remote store refused this device's attachment content (7.10): `tooLarge` or
    /// `quotaExceeded`, or, when another device's blob of other bytes at its address could not
    /// be replaced, `addressMismatch` or the error the relay refused the delete with
    /// (`conflict` when it only marked it). Or this device could not send it: `tampered`, its
    /// bytes are damaged, or `storage`, it could not be read several times in a row. The content
    /// stays on the device and is tried again. Given by the host that runs the machine against
    /// the database.
    AttachmentNotUploaded {
        /// The attachments that show the content.
        attachments: Vec<AttachmentRef>,
        /// The error's name.
        reason: &'static str,
    },
    /// Downloaded attachment content was not the attachment's (7.10): `addressMismatch`, the
    /// store's bytes were wrong (tried again later), or `tampered`, the device that put it
    /// made it so (never tried again; raised once per opening of the database). Given by the
    /// host that runs the machine against the database.
    AttachmentNotDownloaded {
        /// The attachments that show the content.
        attachments: Vec<AttachmentRef>,
        /// `addressMismatch` or `tampered`.
        reason: &'static str,
    },
}

/// A device of the list, as the app sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::struct_excessive_bools)]
pub struct DeviceStatus {
    /// Its fingerprint.
    pub fingerprint: Fingerprint,
    /// Its device ids.
    pub device_ids: Vec<DeviceId>,
    /// Whether it is this device.
    pub this_device: bool,
    /// Whether it is current (else removed).
    pub current: bool,
    /// For a removed device, the devices it added in entries that a removal saw, which stay
    /// current: the app decides whether to offer removing them too (7.7 step 4).
    pub added: Vec<Fingerprint>,
    /// For a removed device, the removal's time as its remover's report gave it: the time of
    /// the first report read from the remover that holds the removal (after a restart, of the
    /// latest kept). None for a removal by a reset, or before such a report.
    pub removed_at: Option<u64>,
    /// The time of its latest report read, if any (8.1).
    pub report_time: Option<u64>,
    /// The schema version its latest report read names, if any.
    pub report_schema: Option<u64>,
    /// Whether these are this device's earlier keys, replaced after the database was copied
    /// or restored (7.9), and no other copy reports under them since: they report no more and
    /// hold snapshots back, so the app may offer removing them. Another copy that is away
    /// may still use them, so CairnDB does not remove them by itself.
    pub earlier_keys_of_this_device: bool,
    /// It is current and has no settled report (8.2): nothing more becomes stable, so no
    /// snapshot is made, and the relay keeps every batch, until it reports or is removed.
    pub holds_back_snapshots: bool,
}
