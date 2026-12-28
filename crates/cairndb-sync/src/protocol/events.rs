//! What the caller gives the state machine ([`Event`]) and what it gets back ([`Action`]).
//! The machine does no input or output: the caller moves the bytes, keeps the time, stores
//! what it is told to, and hands transactions to the core.

use super::change::AskedChange;
use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{Key, check_values_match};

use crate::batch::{Link, OwnChain};
use crate::device_list::{DeviceId, Fingerprint, Hash, SyncId};
use crate::protocol::codes::ErrorCode;
use crate::protocol::database::AdmissionValue;
use crate::protocol::pairing::{PairingError, PairingId, PairingUpdate};
use crate::protocol::recovery::RecoveryUpdate;
use crate::protocol::state::{RelayFaults, RemovedWork};
use crate::protocol::status::Notice;
use crate::snapshot::{ContentForm, SnapshotId};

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
    /// The app's answer to [`Action::AdmissionNeeded`]. One that comes when none is waited for,
    /// or after the connection closed, changes nothing: the machine asks again when it needs one.
    Admission {
        /// The database.
        sync_id: SyncId,
        /// The admission value, or `None` when the app has none to give now: the machine asks
        /// again after `retryLater`.
        admission: Option<AdmissionValue>,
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
    /// What the core holds that this device's reports tell the others (`spec/sync.md` section
    /// 8.1). The caller gives it after opening and whenever one of them changes; until then
    /// reports say 0 and none.
    CoreState {
        /// The database.
        sync_id: SyncId,
        /// The core's version vector: every write it holds, this device's own included, and none
        /// it set aside.
        version_vector: BTreeMap<DeviceId, u64>,
        /// The newest schema version the database holds.
        schema: u64,
        /// How many transactions it has quarantined, for any reason.
        quarantined: u64,
        /// The device ids whose transactions the core refuses with `writeIdReused`.
        refused: Vec<DeviceId>,
        /// For each device id with transactions quarantined for a cut-off or as
        /// dependent on one, the lowest write number among them: the machine sets aside what
        /// depends on them (`spec/sync.md` section 6.6).
        set_aside: BTreeMap<DeviceId, u64>,
        /// The earlier ids of this device that another copy of the database's files may use too
        /// (`spec/storage.md` section 4.5): what was never sent under them is not this device's
        /// to move under a new id. Each with how many transactions the core holds that no batch
        /// it knows has: only the files hold them, until that copy sends them.
        copied: Vec<(DeviceId, u64)>,
        /// For each own id, the last write that others are known to hold though this device may
        /// not have the batch that carried it.
        brought: BTreeMap<DeviceId, u64>,
    },
    /// The caller made the content of the snapshot [`Action::MakeSnapshot`] asked for, encrypted
    /// it and uploaded it as a blob (`spec/sync.md` section 8.4): the machine signs the header
    /// and puts it.
    SnapshotMade {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id, as the action gave it.
        snapshot_id: SnapshotId,
        /// The blob's address: the SHA-256 of the encrypted content.
        address: [u8; 32],
        /// The blob's size in bytes.
        size: u64,
        /// Whether the content is compressed in the blob's stream, and its size.
        content: ContentForm,
    },
    /// The caller could not make or upload the content [`Action::MakeSnapshot`] asked for. The
    /// machine tries again later: at the next exchange when it must make one, otherwise once
    /// as much more is stable as made it try. It waits for that too when the content was too
    /// large.
    SnapshotNotMade {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id, as the action gave it.
        snapshot_id: SnapshotId,
        /// Whether the content, before compression, or its blob is larger than
        /// [`SyncOptions::max_snapshot_bytes`](super::SyncOptions::max_snapshot_bytes): nothing
        /// was uploaded.
        too_large: bool,
    },
    /// The caller downloaded, opened and took in the content of the snapshot
    /// [`Action::LoadSnapshot`] named, as the database's starting log (8.4, "Using one"). It
    /// kept the id and the frontier in
    /// [`SyncState::started_from`](super::SyncState::started_from), in one transaction with the
    /// content.
    SnapshotLoaded {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id.
        snapshot_id: SnapshotId,
        /// The content's frontier: the last write number of each device id it covers.
        frontier: BTreeMap<DeviceId, u64>,
        /// The core's version vector after taking the content in: above the frontier where it
        /// held more.
        version_vector: BTreeMap<DeviceId, u64>,
    },
    /// The caller could not download, open or take in the snapshot [`Action::LoadSnapshot`]
    /// named: the machine asks the relay again later.
    SnapshotNotLoaded {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id.
        snapshot_id: SnapshotId,
        /// Why.
        reason: NotLoaded,
    },
    /// The answer to [`Action::LoadSnapshot`] with ids to compare: the content passed its checks,
    /// and what it holds of them is compared. Give [`Event::CoreState`] before it.
    SnapshotCompared {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id.
        snapshot_id: SnapshotId,
        /// For each id compared, the last write of the content, and whether the core holds all its
        /// transactions of that id.
        compared: BTreeMap<DeviceId, (u64, bool)>,
    },
    /// The answer to [`Action::CompareOwn`].
    OwnCompared {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The batch's number.
        number: u64,
        /// Whether this device claimed that number and did not drop its batch.
        made_here: bool,
        /// Whether the core holds all its transactions as they are: this device made them before
        /// the machine was copied.
        holds_all: bool,
    },
    /// The answer to [`Action::ReadOwnBatches`].
    OwnBatchesRead {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The batches, from the number asked for on, with no hole.
        batches: Vec<LoggedBatch>,
    },
    /// The core writes under a device id this device's keys do not own: the database was
    /// copied or restored, or a cut-off set this device's own writes aside
    /// (`spec/sync.md` section 7.9). The machine asks for new keys, and seals and reports
    /// nothing until they are given; the caller hands it no transaction of that id.
    IdNotOwned {
        /// The database.
        sync_id: SyncId,
    },
    /// A cut-off of another device's id made the core set aside transactions that it had taken in,
    /// which may be this device's own. The app is told
    /// ([`Notice::Quarantined`](super::Notice::Quarantined)).
    SetAside {
        /// The database.
        sync_id: SyncId,
        /// How many.
        transactions: usize,
    },
    /// The writes of an id left to another copy that no batch holds stay under it, though this
    /// device removed its keys ([`DatabaseSync::left_to_decide`](super::DatabaseSync::left_to_decide)):
    /// another copy may hold them under another id. The app is told
    /// ([`Notice::BatchesLeftOut`](super::Notice::BatchesLeftOut)).
    LeftStays {
        /// The database.
        sync_id: SyncId,
        /// The id.
        device_id: DeviceId,
    },
    /// Whether files that this device put, and a record shows, wait to be uploaded: a leave
    /// waits for them (`spec/sync.md` section 7.7). The caller gives it before a leave is asked
    /// for, and while one is pending before [`Event::Start`] and whenever it changes; until then
    /// none waits.
    Uploads {
        /// The database.
        sync_id: SyncId,
        /// Whether any waits.
        wait: bool,
    },
}

/// Why a database needs new device keys (`spec/sync.md` section 7.9). The caller makes them,
/// keeps them, and gives them with
/// [`Connection::replace_keys`](super::Connection::replace_keys).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NewKeysReason {
    /// Another device's report refuses this device's id (`writeIdReused`): another copy of it
    /// used those write numbers.
    Refused,
    /// The relay holds another holder's bytes under one of this device's batch numbers.
    BatchConflict,
    /// This device's keys signed a batch that this device did not make: another copy of the
    /// machine uses them.
    Equivocation,
    /// The relay refused for good the entry adding the keys given with
    /// [`Connection::replace_keys`](super::Connection::replace_keys): the database's keys are
    /// the old ones again (give the old keys as `device` when resuming, and forget the refused
    /// ones); make others.
    KeysRefused,
    /// The core writes under a device id the keys do not own ([`Event::IdNotOwned`]).
    IdNotOwned,
}

/// Why a snapshot's content was not taken in ([`Event::SnapshotNotLoaded`]), which says when it
/// is asked for again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotLoaded {
    /// No byte of the content came: the network failed, or the relay refused. Asked for again
    /// after `retryLater`.
    Unreached,
    /// Some of the content came, and then the connection broke or the relay refused the rest.
    ///
    /// After this and the reasons below but the last, each try costs a download: the snapshot is
    /// asked for again after `retryLater`, then after twice as long each time, up to an hour. An
    /// exchange the app asks for ends the wait.
    BrokenOff,
    /// The device's storage failed for the content, a full disk say.
    Storage,
    /// No key opens the content. On a forked list the other branch's key may come later, which
    /// ends the wait too.
    NoKey,
    /// Bytes came that are not the content: their size or SHA-256 is wrong. The wait grows up to
    /// 24 hours, only its end ends it, and the app gets a notice.
    WrongBytes,
    /// The core refused the content: never asked for again, and the app gets a notice.
    Refused,
}

/// Something the caller does, in the order given: a store or a record comes before the
/// message that depends on it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Open the connection to the relay; then give [`Event::Connected`] or [`Event::Closed`].
    /// With neither, the machine gives it up after `replyTimeout`, with [`Action::Close`].
    Connect,
    /// Close the connection, open or not yet; no [`Event::Closed`] is needed, and nothing more
    /// that this connection says may be given.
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
    /// The relay has this batch under an id of this device's keys, validly signed with them, and
    /// the machine does not know it: give [`Event::OwnCompared`]. Another copy of the files uses
    /// the same keys, or this device forgot the batch to start again from a snapshot.
    CompareOwn {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The batch's number.
        number: u64,
        /// Whether it is the first one of that id that the machine asks about.
        is_first: bool,
        /// Whether it comes right after the last batch known. If not, no other device takes it in:
        /// compare nothing, and say that the core does not hold all of it.
        follows: bool,
        /// Its transactions. Those that the core holds as they are, up to the first that differs,
        /// are sent: they MUST NOT move with new keys.
        transactions: Vec<Vec<u8>>,
    },
    /// The relay lost batches that this device made (`spec/sync.md` section 7.5, "A relay that
    /// lost data"): read them from the log, and give [`Event::OwnBatchesRead`].
    ReadOwnBatches {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The first and the last number asked for.
        numbers: (u64, u64),
        /// The most bytes of transactions to give at once, but one batch at least.
        max_bytes: usize,
    },
    /// Quarantine these transactions (`spec/storage.md` section 5.7). One of them may come
    /// again in an [`Action::Apply`], once the batch after its own is accepted (6.6): the core
    /// then takes it in as a received transaction.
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
    /// Keep the link of this received batch, by its device id and number. The same batch may
    /// come again: after memory ran short before the core took it in, it is fetched and stored
    /// again, and a change of its cut-off may accept one that was quarantined. Write it as an
    /// upsert (`spec/storage.md` section 15.1): the later action's link replaces the row.
    StoreBatch {
        /// The database.
        sync_id: SyncId,
        /// Its device id.
        device_id: DeviceId,
        /// Its number.
        number: u64,
        /// What the batches next to it are checked against.
        link: Link,
    },
    /// Record this device's own new batch and the end of its chain, in the database and in the
    /// record outside the file, before it is sent (7.5, "Sealing"): the record's value, the
    /// id's write number plus the batches claimed, moves by one with a compare-and-set
    /// (`spec/storage.md` section 15.1). When that fails, the file is a copy or a restore: the
    /// caller forgets the batch, sends nothing this machine asked for after it, and makes the
    /// machine again from the file.
    RecordOwnBatch {
        /// The database.
        sync_id: SyncId,
        /// The chain, moved past the batch.
        chain: OwnChain,
        /// The sealed batch, sent as these same bytes every time.
        object: Vec<u8>,
        /// How many transactions it holds, for the status after a restart.
        transactions: usize,
        /// Whether it goes to the relay in this step, as [`Action::OwnBatchesSent`] says for one
        /// recorded before.
        sent: bool,
    },
    /// Keep this with own batches recorded before, for [`Unacknowledged::sent`]: they go to the
    /// relay now, which may hold them from then on, or its answer said that it took none of
    /// them.
    OwnBatchesSent {
        /// The database.
        sync_id: SyncId,
        /// Each batch's device id and number.
        batches: Vec<(DeviceId, u64)>,
        /// Whether the relay may hold them.
        sent: bool,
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
        /// The hashes of the paired devices' `addDevice` entries among `entries` (kept as
        /// [`SyncState::paired_adds`](super::SyncState::paired_adds)): after a restart the app hears
        /// which device was added.
        paired_adds: Vec<Hash>,
    },
    /// The new database is about to be created on the relay, and
    /// [`SyncOptions::ask_admission`](super::SyncOptions::ask_admission) is set: ask the app for
    /// the relay's admission value, and give it with [`Event::Admission`] within 30 seconds.
    AdmissionNeeded {
        /// The database.
        sync_id: SyncId,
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
    /// Keep this as the sequence of the device's last report, in the record outside the
    /// database file and with the database (8.1), before the report is sent; give back the
    /// larger of the two in
    /// [`Stored::report_sequence`](super::Stored::report_sequence).
    ReportSequence {
        /// The database.
        sync_id: SyncId,
        /// The sequence.
        sequence: u64,
    },
    /// Keep this report, of another device or this device's own once the relay has it, in place
    /// of the one kept before from the same device (the fingerprint in its header); give them back in
    /// [`Stored::reports`](super::Stored::reports).
    StoreReport {
        /// The database.
        sync_id: SyncId,
        /// The sealed report.
        report: Vec<u8>,
    },
    /// Keep this batch as possible proof (`spec/storage.md` `cairn_batch_proofs`): it
    /// disagrees with a batch held, or sent, under the same device id at or next to its number.
    /// After `equivocation` or a broken chain it is validly signed, so the keys of that device
    /// id signed two histories; after `batchConflict` it opened under the epoch's key but its
    /// signature is not that id's, so another holder of the epoch's key wrote under it (6.6,
    /// 7.5).
    StoreProof {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The batch number.
        number: u64,
        /// The sealed batch.
        object: Vec<u8>,
    },
    /// The database needs new device keys (7.9): make them, keep them, and give them with
    /// [`Connection::replace_keys`](super::Connection::replace_keys). Until then this device
    /// sends no more batches under the id at fault.
    NewKeysNeeded {
        /// The database.
        sync_id: SyncId,
        /// Why.
        reason: NewKeysReason,
    },
    /// The change of devices the app asked for, as it stands now, or none once it is made or
    /// given up (7.7, 7.8): keep it in [`SyncState::change`](super::SyncState::change), in one
    /// transaction with the entries and the outbox of the same step, so that a crash never
    /// leaves a change made and still asked for.
    Change {
        /// The database.
        sync_id: SyncId,
        /// The change, or none.
        change: Option<AskedChange>,
    },
    /// The notices of what the app's changes of devices did, those that it did not clear yet: keep
    /// them in [`SyncState::notices`](super::SyncState::notices), replacing what was kept, in one
    /// transaction with the [`Action::Change`] of the same step, so that the app learns it also
    /// after a crash.
    KeepNotices {
        /// The database.
        sync_id: SyncId,
        /// The notices; empty once the app cleared them.
        notices: Vec<Notice>,
    },
    /// Sealing is held, or no longer held, because the relay refused for good an entry of this
    /// device that starts an epoch (7.9). Keep `held` in
    /// [`SyncState::sealing_held`](super::SyncState::sealing_held), replacing what was kept, so the
    /// hold survives a restart: the refused entry has left the list by then.
    SealingHeld {
        /// The database.
        sync_id: SyncId,
        /// The refusal, or none once the hold ended.
        held: Option<SealingHeld>,
    },
    /// A batch after the frontier of the snapshot this device started from did not chain to it
    /// (`forkSuspected`, 8.4): set [`SyncState::started_broken`](super::SyncState::started_broken),
    /// so that after a restart the frontier still counts as held by no one, and no removal,
    /// reset or cut-off names it.
    StartedBroken {
        /// The database.
        sync_id: SyncId,
    },
    /// A joining device starts to download the snapshot it chose while the relay may still have
    /// every batch (8.4, "Using one"): set
    /// [`SyncState::snapshot_tried`](super::SyncState::snapshot_tried), so that after a restart,
    /// which loses what came of the download, it fetches the batches, each of which is kept.
    SnapshotTried {
        /// The database.
        sync_id: SyncId,
    },
    /// Work of a removed device is about to be set aside (6.6): keep how much there is of
    /// `device_id` in [`SyncState::removed_work`](super::SyncState::removed_work), before the
    /// [`Action::Quarantine`] that follows, so that a restart does not start the count again.
    RemovedWork {
        /// The database.
        sync_id: SyncId,
        /// The removed device's id.
        device_id: DeviceId,
        /// How much is set aside, with what follows.
        work: RemovedWork,
    },
    /// The relay stored the entry that adds this device's new keys (7.9): the old keys, kept
    /// for logging in until now, are no longer needed and may be forgotten.
    ForgetPreviousKeys {
        /// The database.
        sync_id: SyncId,
        /// The old keys' fingerprint: keep it with the report `sequence` in
        /// [`SyncState::earlier_keys`](super::SyncState::earlier_keys), so the status can name the
        /// old keys as this device's (7.9).
        fingerprint: Fingerprint,
        /// The report sequence when they were replaced: a later report under them is another
        /// copy's.
        sequence: u64,
    },
    /// Entries of this device the relay refused for good, and those built on them: they are
    /// out of the device list (the others never hold them); forget them in the stored entries.
    ForgetEntries {
        /// The database.
        sync_id: SyncId,
        /// Their hashes.
        hashes: Vec<Hash>,
    },
    /// The relay answered an own batch with bytes that nobody can have made (7.5), or took it
    /// after all (none): keep it in
    /// [`SyncState::relay_faults`](super::SyncState::relay_faults), in place of what was kept
    /// for the id.
    RelayFaults {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The batch number, and how often.
        faults: Option<RelayFaults>,
    },
    /// This device gave a batch number up (7.5): keep when it did, the last times, in
    /// [`SyncState::gave_up_at`](super::SyncState::gave_up_at).
    GaveUpAt {
        /// The database.
        sync_id: SyncId,
        /// The times, on this device's clock, in milliseconds.
        times: Vec<u64>,
    },
    /// Own batches the relay will never take (7.5): it holds another batch under `device_id`
    /// at `from` (`batchConflict`, `equivocation`), or the id's cut-off is below. Forget the unacknowledged batches of
    /// `device_id` from `from` on, and keep `chain` as its chain: the last batch the relay
    /// holds. Their transactions do not reach the other devices; nothing is sealed under
    /// `device_id` again.
    OwnBatchesDropped {
        /// The database.
        sync_id: SyncId,
        /// The device id.
        device_id: DeviceId,
        /// The first batch dropped.
        from: u64,
        /// The id's chain after the drop.
        chain: OwnChain,
    },
    /// The cut-off of another device's id appeared or changed (`spec/sync.md` section 6.6):
    /// entries that arrived later lowered it, or a reset restated it; or the last write it
    /// accepts changed, because batches held proved more of the id's chain (the cut-off's
    /// batch arrived, or a quarantined batch below it was taken in). The core quarantines,
    /// with reason `removed`, every transaction of `device_id` whose write number is above
    /// `last_write`, with the transactions that depend on them, and takes back in, as received
    /// transactions, those of `device_id` it quarantined for reason `removed` at or below it,
    /// with those quarantined as dependent on them. `None`: the id has no cut-off any more (a
    /// reset kept its device), and every such transaction is taken back in. The same action may
    /// come again, after a restart too; carrying it out twice changes nothing. The core's
    /// `Database::cutoff` carries it out for the transactions the core holds. If its report
    /// says one of this device's own transactions was quarantined, new keys are needed (6.6,
    /// 7.9): this machine has no event for that yet.
    Cutoff {
        /// The database.
        sync_id: SyncId,
        /// The other device's id.
        device_id: DeviceId,
        /// The last write number accepted: `Some(0)` accepts nothing yet; `None` means the id
        /// has no cut-off any more, and everything is taken back in.
        last_write: Option<u64>,
    },
    /// Make the content of a snapshot (`spec/sync.md` section 8.4, "Content"): the database's
    /// log at `frontier`, in the form of `spec/storage.md` section 5.9,
    /// encrypted as an attachment's stream (`spec/encryption.md` section 10) under `key`, and
    /// uploaded as a blob (`PUT /v1/blobs/{syncId}/{address}?snapshot=1`). Then give
    /// [`Event::SnapshotMade`] with the blob's address and size, or [`Event::SnapshotNotMade`],
    /// as when the content or its blob is larger than `maxSnapshotBytes`: devices with the same
    /// option would refuse it.
    /// One is asked for at a time.
    MakeSnapshot {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id, random.
        snapshot_id: SnapshotId,
        /// For each device id, the last write number the content covers; an id not named
        /// counts as 0. Every write up to these is held by the core.
        frontier: BTreeMap<DeviceId, u64>,
        /// The key of the content.
        key: ContentKey,
    },
    /// Download the blob at `address` (`GET /v1/blobs/{syncId}/{address}`), check that it has
    /// `size` bytes and that its SHA-256 is `address`, open it with the first of `keys` that
    /// opens it, and take its content in as the database's starting log (8.4, "Using one"),
    /// with the core's `load_snapshot` given `ids` and `restart`. Then give
    /// [`Event::SnapshotLoaded`], or [`Event::SnapshotNotLoaded`] with the reason. Batches are
    /// not fetched meanwhile. `size` comes from a header the relay served: read the blob as a stream, and
    /// do not set aside memory for `size` before the bytes come.
    LoadSnapshot {
        /// The database.
        sync_id: SyncId,
        /// The snapshot's id.
        snapshot_id: SnapshotId,
        /// The blob's address.
        address: [u8; 32],
        /// The blob's size in bytes.
        size: u64,
        /// The content's form in the blob's stream, which this version knows: read it with
        /// [`ContentReader`](crate::snapshot::ContentReader).
        content: ContentForm,
        /// The keys the content may be under: one per key this device holds of the header's
        /// epoch, more than one only when a forked device list started that epoch twice
        /// (`spec/sync.md` section 6.5). Never empty.
        keys: Vec<ContentKey>,
        /// The device ids the signed header's frontier names: give them to the core
        /// (`SnapshotLoad::ids`), which refuses a content whose frontier names others.
        ids: BTreeSet<DeviceId>,
        /// Whether this device holds a log and starts again from the content
        /// (`SnapshotLoad::restart`; so it does whenever it holds transactions, whatever this
        /// says), keeping its own writes above the frontier as they are: it is not joining.
        /// What the machine was handed of them and has not sealed, it seals: do not hand it again.
        restart: bool,
        /// If not empty: do not take the content in. Ids of this device's keys, under which the
        /// snapshot holds more than this device made: check the content, compare what it holds of
        /// them with the core (`compare_snapshot`), and give [`Event::SnapshotCompared`].
        compare: BTreeSet<DeviceId>,
    },
    /// Delete the blob at `address` (`DELETE /v1/blobs/{syncId}/{address}`): the content of a
    /// snapshot this device made that will not be put, because the relay refused its header or
    /// it was made under an epoch that changed. The relay deletes only a blob this device
    /// uploaded and no header names (`spec/sync.md` section 4.1). With the developer's storage,
    /// delete it only once the stored headers are listed and none names it (11.3), and only after
    /// this device's own put of a header naming it has definitely failed: a put that timed out
    /// may still land. A failure
    /// changes nothing for sync: the blob then only takes room.
    DropBlob {
        /// The database.
        sync_id: SyncId,
        /// The blob's address.
        address: [u8; 32],
    },
    /// Keep these snapshot headers, in place of the ones kept before; give them back in
    /// [`Stored::snapshots`](super::Stored::snapshots).
    Snapshots {
        /// The database.
        sync_id: SyncId,
        /// The headers' encodings.
        headers: Vec<Vec<u8>>,
    },
    /// The stable batches moved (`spec/sync.md` section 8.2), or whether a current device's
    /// latest settled report shows transactions quarantined changed: attachment content that
    /// left use may now be dropped (7.10, "Deleting content"). `writes` gives, for each device
    /// id with a stable batch, the last write number of its highest stable batch: a write of
    /// that id at or below it is in a stable batch. Given only to a current device, after a
    /// restart again once stability is known.
    Stable {
        /// The database.
        sync_id: SyncId,
        /// The last write number of each device id's highest stable batch.
        writes: BTreeMap<DeviceId, u64>,
        /// A current device's latest settled report shows transactions quarantined: nothing
        /// is dropped while one does.
        quarantined: bool,
    },
    /// A reset or a recovery waits but the identity's keys are gone, because the caller restarted
    /// the machine before the relay took it (7.3, 7.8): give them again with
    /// [`Connection::send_reset`](super::Connection::send_reset), from the recovery words. Until
    /// then nothing is sealed; a recovering database does not log in, nor one whose reset is
    /// signed.
    IdentityNeeded {
        /// The database.
        sync_id: SyncId,
    },
    /// What a recovering device is to load (7.3): keep it as
    /// [`SyncState::target`](super::SyncState::target), and clear
    /// [`SyncState::recovering`](super::SyncState::recovering).
    JoinTarget {
        /// The database.
        sync_id: SyncId,
        /// The relay's batch heads.
        target: BTreeMap<DeviceId, u64>,
    },
    /// Something about a recovery for the app to show or decide (7.3), from
    /// [`Connection::find_database`](super::Connection::find_database).
    Recovery(RecoveryUpdate),
    /// A database that joined after a pairing was not added in time (`spec/sync.md` section
    /// 9): the error `pairingFailed`, reason `notAdded`. The connection no longer syncs it;
    /// the app drops its keys and the joining database (what it stored for it), and may pair
    /// again.
    JoinFailed {
        /// The database.
        sync_id: SyncId,
        /// Why: [`PairingError::NotAdded`].
        error: PairingError,
    },
    /// Something about a pairing for the app to show or decide (`spec/sync.md` section 9).
    Pairing {
        /// The pairing, as [`Connection::start_pairing`](super::Connection::start_pairing) or
        /// [`Connection::pair_with_code`](super::Connection::pair_with_code) named it.
        pairing: PairingId,
        /// What happened.
        update: PairingUpdate,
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
    /// The batch before it, as the caller kept it: its hash and last write (the batch's
    /// `previous` and first write minus one), when known. Used when the batch does not open
    /// after a restart (its epoch's key not held yet), so that a drop still takes the chain
    /// back.
    pub before: Option<(Hash, u64)>,
    /// Whether the relay may hold it: what [`Action::RecordOwnBatch`] or, after it,
    /// [`Action::OwnBatchesSent`] said last. `true` where that is not known.
    pub sent: bool,
}

/// An own batch as the database still has it, for [`Event::OwnBatchesRead`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedBatch {
    /// Its number.
    pub number: u64,
    /// Its hash, the hash before it, and its first and last write, as the caller kept them.
    pub link: Link,
    /// The transactions of the log within its writes, in order, as canonical encodings.
    pub transactions: Vec<Vec<u8>>,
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

/// The key of a snapshot's content (`spec/sync.md` section 8.4, "Content"). Its `Debug` shows
/// no key bytes.
#[derive(Clone)]
pub struct ContentKey(pub Key);

impl PartialEq for ContentKey {
    fn eq(&self, other: &Self) -> bool {
        check_values_match(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Eq for ContentKey {}

impl std::fmt::Debug for ContentKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContentKey(..)")
    }
}

/// Entries of this device that start an epoch, refused for good by the relay (7.9): nothing
/// is sealed until none of `devices` is current in the list and, after a refused rotation,
/// an entry of this device that starts an epoch is stored; or until the relay serves every
/// refused entry after all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealingHeld {
    /// The refused entries' hashes.
    pub entries: Vec<Hash>,
    /// The devices they removed, current again in this device's list.
    pub devices: Vec<Fingerprint>,
    /// Whether a refused rotation (which removes no one) waits for an own epoch entry stored.
    pub rotation: bool,
    /// The relay's error, for the status.
    pub error: ErrorCode,
}
