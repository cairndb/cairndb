//! One database's sync on a connection (`spec/sync.md` sections 7.2 to 7.6): what it holds of
//! the device list, keys and batches, and the exchange with the relay, one request at a time.
//!
//! - `admission`: creating the database on the relay, and the admission value the app is asked
//!   for (7.2).
//! - this file: the state, joining and resuming, the next request of an exchange,
//!   heads and status.
//! - `receive`: entries, grants and batches from the relay, and taking transactions in (7.4,
//!   7.6).
//! - `send`: the device's own transactions, gathered, sealed and sent (7.5).
//! - `report`: this device's reports and the other devices' (8.1).
//! - `batches_again`: own batches that the relay lost, made again from the log (7.5).
//! - `change`: removing devices, leaving and a reset, from the app's request until the relay
//!   has it (7.7, 7.8);
//! - `lifecycle`: their entries, new keys and rotations (6.5, 7.7 to
//!   7.9).
//! - `left_ids`: what becomes of the writes of an id left to another copy of the files (7.9).
//! - `recovery`: a device that adds itself with the recovery words (7.3).
//! - `refused_batches`: own batches the relay has no room for, sent again later (7.5).
//! - `refused_grants`: grants the relay has no room for, sent again later (7.5).
//! - `lacking_entries`: the entries that the relay lacks, in an order it takes them (7.5).
//! - `relay_losses`: what the relay had and no longer has (7.5).
//! - `reset_cutoffs`: the cut-offs a reset names, and how it proves them (7.8 step 4).
//! - `room_wait`: the wait before what the relay had no room for goes again (7.5).
//! - `snapshot`: snapshots, and joining or starting again from one
//!   (8.2 to 8.4).
//! - `unreadable`: batches that fail their checks while this device joins (7.3).

mod admission;
mod batches_again;
mod change;
mod lacking_entries;
mod left_ids;
mod lifecycle;
mod own_in_snapshot;
mod receive;
mod recovery;
mod refused_batches;
mod refused_grants;
mod relay_losses;
mod removed_work;
mod report;
mod reset_cutoffs;
mod room_wait;
mod send;
mod snapshot;
mod strays;
#[cfg(test)]
mod tests;
mod unreadable;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cairndb_crypto::{GrantHeader, Key, PrivateKeys, RandomSource, database_key_check, make_grant};

use super::codes::{ErrorCode, Handling};
use super::events::{Action, Unacknowledged};
use super::message::{
    Body, DatabaseHeads, MAX_APPEND_ENTRIES, MAX_APPEND_GRANTS, MAX_FETCH_HASHES, Outcome, Value,
};
use super::options::{MAX_RETRY_WAIT, SyncOptions};
use super::pace::Pace;
use super::state::{RelayFaults, RemovedWork, SyncState};
use super::status::{
    DeviceStatus, Notice, PendingAttachments, State, Status, StatusError, WaitingFor,
};
use crate::batch::{Gatherer, Header, Link, OwnChain};
use crate::device_list::{
    Body as EntryBody, DeviceId, DeviceList, Entry, Fingerprint, Hash, KeyBytes, Kind, LastBatch,
    MAX_FIRST_DEVICE_IDS, SyncId, device_id,
};
use crate::error::Error;
use crate::keys::EpochKeys;

pub use admission::AdmissionValue;
use admission::{Admission, AskPace};
use batches_again::BatchesAgain;
use change::Change;
use lacking_entries::LackingEntries;
pub use left_ids::LeftId;
use lifecycle::Lifecycle;
use receive::{Pending, WaitingBatch};
use recovery::Recovery;
use refused_batches::RefusedBatches;
use refused_grants::RefusedGrants;
use relay_losses::{RELAY_LOST_DATA, RELAY_LOST_REMOVAL, RelayLosses};
use report::Reports;
use send::{Look, OwnBatch};
use snapshot::Snapshots;
use unreadable::Unreadable;

/// The most notices kept for the app. When they are all taken, a notice about one entry,
/// batch or set of transactions gives way to one about the database; later ones of the same
/// kind are dropped until the app clears them. Those that a restart does not lose are not counted:
/// there are only as many as this device changed, or had cut off.
const MAX_NOTICES: usize = 64;

/// The status error of a device that cannot apply a cut-off, since the snapshot it started from
/// covers later batches (8.4). Only starting over, as a new device, helps it.
const CUTOFF_BELOW_SNAPSHOT: &str = "cutoffBelowSnapshot";

/// The status error of a device that cannot make the snapshot another device waits for (8.4,
/// "When"): the snapshot would be too large, or this device reported work that was set aside
/// since.
const SNAPSHOT_HELD_BACK: &str = "snapshotHeldBack";

/// What a database needs to be created and synced for the first time (7.2).
#[derive(Debug)]
pub struct NewDatabase<'a> {
    /// A random sync id.
    pub sync_id: SyncId,
    /// The identity's keys, derived from the recovery root. Used here to sign the `create` and
    /// the identity's grant, then forgotten unless the app keeps them.
    pub identity: &'a PrivateKeys,
    /// This device's new keys for this database.
    pub device: PrivateKeys,
    /// The device ids the database's log already uses (the core's), listed in the `create`
    /// (6.1): at least one, in increasing order.
    pub device_ids: Vec<DeviceId>,
    /// A random key for epoch 1.
    pub epoch_key: Key,
    /// The app's admission value for the relay's policy.
    pub admission: Option<Vec<u8>>,
}

/// What a device needs to join a database that already syncs (7.3), once a current device has
/// added it and granted it the epochs' keys (pairing, section 9).
#[derive(Debug)]
pub struct Joining {
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The identity's fingerprint, as the pairing partner gave it.
    pub identity: Fingerprint,
    /// This device's keys for this database, which the partner's `addDevice` names.
    pub device: PrivateKeys,
    /// The partner's batch vector: the device is joining until it has processed every batch
    /// up to it.
    pub target: BTreeMap<DeviceId, u64>,
    /// The hash of the partner's `addDevice` of this device, when the partner named it (a
    /// scanned code, section 9.1). The device is joining until its list holds that entry, adding
    /// these keys; with none, until the list holds any entry adding them.
    pub added_by: Option<Hash>,
    /// With a pairing: the time (ms) by which the list must add this device, 10 minutes after
    /// the pairing's end (section 9.3). If the relay shows after it that the list does not
    /// add this device, the join fails ([`Action::JoinFailed`](super::Action::JoinFailed)).
    pub added_before: Option<u64>,
}

/// What the device stored of a database that synced before, from the actions it carried out,
/// to go on after the app starts again: where each part is kept is in `spec/storage.md`
/// section 15.1, "What sync keeps across a restart". Own transactions not sealed yet are not here: the
/// caller gives them again with [`Event::Transactions`](super::Event::Transactions), every
/// own transaction of the core after each chain's `last_write`.
#[derive(Debug)]
pub struct Stored {
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The identity's fingerprint.
    pub identity: Fingerprint,
    /// This device's keys for this database.
    pub device: PrivateKeys,
    /// This device's ids in the database (the core's), in increasing order.
    pub device_ids: Vec<DeviceId>,
    /// The device list entries of [`Action::StoreEntry`], in the order stored, or in order of
    /// their numbers (parents first).
    pub entries: Vec<Vec<u8>>,
    /// The grants of [`Action::StoreGrant`].
    pub grants: Vec<Vec<u8>>,
    /// The batches of [`Action::StoreBatch`], as their device id, number and link.
    pub batches: Vec<(DeviceId, u64, Link)>,
    /// The core's version vector now.
    pub version_vector: BTreeMap<DeviceId, u64>,
    /// The chains of [`Action::RecordOwnBatch`]: every one kept, as `spec/storage.md`
    /// `cairn_batches` keeps them (at the least, the last of each device id and every earlier
    /// one at or above the lowest number a kept snapshot header names for that id; all of them
    /// for an id no kept header names). The last of each device id is its chain. They let the
    /// device know the hash and last write of its own batches a frontier names (8.4). After
    /// [`Action::OwnBatchesDropped`], forget those from its `from` on.
    pub chains: Vec<OwnChain>,
    /// The own batches recorded and not acknowledged, in any order.
    pub unacknowledged: Vec<Unacknowledged>,
    /// The small parts with no table of their own (`spec/storage.md` section 15.1): kept as
    /// one row, [`SyncState::encode`].
    pub state: SyncState,
    /// The sequence of the last [`Action::ReportSequence`]; 0 before the first report.
    pub report_sequence: u64,
    /// The reports of [`Action::StoreReport`], the latest of each device.
    pub reports: Vec<Vec<u8>>,
    /// This device's old keys while a change of keys waits (7.9): from
    /// [`Connection::replace_keys`](super::Connection::replace_keys), when `device` became the
    /// new keys, until [`Action::ForgetPreviousKeys`].
    pub previous_device: Option<PrivateKeys>,
    /// The ids of other devices that the core has a cut-off of, or holds transactions of set
    /// aside: it is told again of those that have a cut-off no more, which a crash may have kept
    /// from it.
    pub excluded: BTreeSet<DeviceId>,
    /// The snapshot headers of the last [`Action::Snapshots`].
    pub snapshots: Vec<Vec<u8>>,
}

/// A paired device's `addDevice`, waiting for the relay's answer or for the app to hear it.
#[derive(Debug)]
struct PairedAdd {
    /// The paired device's fingerprint.
    fingerprint: Fingerprint,
    /// The relay's answer, once it came.
    answer: Option<AddAnswer>,
    /// Made before a restart: no pairing waits for it.
    restored: bool,
}

/// The relay's answer to a [`PairedAdd`].
#[derive(Clone, Debug)]
pub(crate) enum AddAnswer {
    Stored,
    Refused,
    /// The list has too many heads: the entry adding these keys is made again on the newest.
    Outdated(KeyBytes),
}

/// What a request was, to read its reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Requested {
    Create,
    Login,
    Heads,
    Append {
        entries: usize,
        grants: usize,
    },
    Entries,
    Grants,
    Batches,
    Put(Vec<(DeviceId, u64)>),
    /// The relay's bytes under an own batch's number, after `conflict` (7.5).
    Conflict(DeviceId, u64),
    /// `putBatches` with own batches that the relay lost (7.5).
    PutAgain(Vec<(DeviceId, u64)>),
    /// The relay's bytes under the number of an own batch that it had before.
    LookAgain(DeviceId, u64),
    /// `fetchReports`.
    Reports,
    /// `putReport`.
    Report,
    /// `fetchSnapshot`.
    Snapshot,
    /// `putSnapshot`.
    PutSnapshot,
}

/// How a database fetches and sends batches on a slow link, and what a refusal holds back.
#[derive(Debug, Default)]
struct Transfers {
    /// How much is asked for at once.
    fetch: Pace,
    /// How many times their size the batches of the last reply decompressed to, rounded up; 0
    /// until one was taken in.
    expansion: usize,
    /// How much is sent at once.
    put: Pace,
    /// Not before this time are batches asked for again (a refusal); 0 when free. Everything
    /// else goes on.
    fetch_after: u64,
}

/// Where the database's session with the relay is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Session {
    /// Not logged in.
    Closed,
    /// Logged in: requests may go.
    Open,
    /// Stopped until the app asks again (`syncNow`).
    Stopped,
}

/// One database's sync on a connection: its device list, keys, the batches it holds and
/// processed, the transactions waiting for the core, and its own batches waiting for the relay.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // each flag is one independent step of the exchange
pub struct DatabaseSync {
    sync_id: SyncId,
    device: PrivateKeys,
    fingerprint: Fingerprint,
    own_ids: Vec<DeviceId>,
    list: DeviceList,
    keys: EpochKeys,
    /// The SHA-256 of the grants to this device read (opened or refused): `have`.
    grants_seen: BTreeSet<Hash>,
    /// Those of them for the key of a void epoch entry that nothing waited for, by epoch: read
    /// again once something does (6.5).
    grants_aside: BTreeSet<(u32, Hash)>,
    /// The batches held, by device id and number.
    held: BTreeMap<(DeviceId, u64), Link>,
    /// Batches stored, then let go of to be fetched again as memory ran short: the hash stored,
    /// and whether another batch at that number was already shown. A batch fetched again with
    /// another hash is a second batch signed at that number, as for one held (6.6).
    refetched: BTreeMap<(DeviceId, u64), (Hash, bool)>,
    /// The fetched vector: stored or kept waiting, every batch up to it.
    fetched: BTreeMap<DeviceId, u64>,
    /// The batch vector: processed, every batch up to it.
    processed: BTreeMap<DeviceId, u64>,
    /// Batches processed above the batch vector.
    done: BTreeSet<(DeviceId, u64)>,
    /// Batches waiting for a key or an entry.
    waiting: Vec<WaitingBatch>,
    /// Batches taken in whose transactions the core has not all taken yet.
    pending: BTreeMap<(DeviceId, u64), Pending>,
    /// Device ids with transactions the core held back at the last `Applied`: they wait for
    /// other device ids' batches, which are fetched first.
    stalled: BTreeSet<DeviceId>,
    /// The own ids under which the relay has batches that this device does not know it made.
    strays: BTreeMap<DeviceId, strays::Stray>,
    /// How often the relay said that it had an own batch and deleted it, for an id whose batch no
    /// snapshot shows. Kept in memory only.
    unproven: BTreeMap<DeviceId, u64>,
    /// The device ids with a batch refused since the relay last gave its heads: asked for again
    /// before that, the relay would give the same one.
    refused: BTreeSet<DeviceId>,
    /// The device ids with a batch dropped since the relay last gave its heads because too much
    /// waits in memory, each with that batch's size: asked for again only once there is room
    /// ([`DatabaseSync::has_room_for`]), else the relay would give the same one without end.
    no_room: BTreeMap<DeviceId, usize>,
    /// What is set aside of removed devices' work above their cut-offs.
    removed_work: BTreeMap<DeviceId, RemovedWork>,
    /// The transactions of the last `Apply`, by place: (device id, batch number, index).
    handed: Vec<(DeviceId, u64, usize)>,
    /// Whether an `Apply` waits for the caller's `Applied`.
    applying: bool,
    /// Whether transactions came while an `Apply` waited.
    apply_again: bool,
    /// The core's version vector, as the caller last gave it, with the own writes handed since.
    core_vector: BTreeMap<DeviceId, u64>,
    /// For each device id, the lowest write the core set aside for a cut-off, a snapshot or as
    /// dependent, as it last said.
    set_aside: BTreeMap<DeviceId, u64>,
    /// The earlier own ids that another copy of the files may use too, each with how many
    /// transactions no batch has, as the core last said.
    copied_ids: BTreeMap<DeviceId, u64>,
    /// For each own id, the last write that others are known to hold, beside what the batches
    /// held here say ([`Event::CoreState`](super::Event::CoreState)).
    brought: BTreeMap<DeviceId, u64>,
    gatherer: Gatherer,
    /// Groups of own transactions not sealed yet (no current key, the list needs a rotation,
    /// or the group could not be signed), in order.
    unsealed: VecDeque<Vec<Vec<u8>>>,
    chains: BTreeMap<DeviceId, OwnChain>,
    /// Own sealed batches the relay has not acknowledged, in the order they were sealed.
    unacked: VecDeque<OwnBatch>,
    /// Own device ids whose batches are not sent until this time (`u64::MAX`: not in this
    /// session).
    blocked: BTreeMap<DeviceId, u64>,
    /// Not before this time is `putBatches` sent again (`rateLimited`); 0 when free.
    put_after: u64,
    transfers: Transfers,
    /// Not before this time is any request sent (an error to fix or retry); 0 when free.
    hold: u64,
    /// Not before this time is the outbox sent again (an item refused for a while).
    append_after: u64,
    /// Own batches the relay answered `conflict` for, whose relay bytes are to be fetched and
    /// judged (7.5).
    conflicts: BTreeSet<(DeviceId, u64)>,
    /// Own batches whose relay bytes after `conflict` wait for their epoch's key, with the
    /// exchanges waited: judged again at the next exchange (7.5 step 1).
    conflict_waits: BTreeMap<(DeviceId, u64), u64>,
    /// Own batches that the relay's heads show and that no answer came for, by device id.
    looks: BTreeMap<DeviceId, Look>,
    /// Earlier ids of this device whose batches wait for nothing it can do: the relay says what
    /// this device's list or chain contradicts. What is written now does not wait for them.
    holds_nothing_back: BTreeSet<DeviceId>,
    /// The cut-offs of the ids of this device's earlier keys whose left out batches were told of.
    own_cut: BTreeMap<DeviceId, u64>,
    /// The own batches above a cut-off that were told of since then, as the relay said that it has
    /// them.
    told_beyond: BTreeSet<(DeviceId, u64)>,
    /// The removed devices, but for this one's own keys, when `own_cut` was last looked at.
    gone: BTreeSet<Fingerprint>,
    /// When this device last gave numbers up ([`SyncState::gave_up_at`]).
    gave_up_at: Vec<u64>,
    /// How often in a row the relay refused a batch of an earlier own id with a `beyondCutoff`
    /// this device's list does not bear out, in this run.
    beyond_unborne: BTreeMap<DeviceId, u64>,
    /// How often the relay showed bytes that are no batch in place of an own one, by device id.
    relay_faults: BTreeMap<DeviceId, RelayFaults>,
    /// The cut-offs of other devices' ids last given to the caller ([`Action::Cutoff`]).
    cutoffs_given: BTreeMap<DeviceId, (crate::device_list::Cutoff, u64)>,
    /// Entries of other devices put in the outbox because the relay lacked them: a refusal of
    /// one does not take it out of this device's list.
    passed_on: BTreeSet<Hash>,
    /// How often in a row the relay answered `unknownParent`, though the entries it lacks went.
    parents_asked: u32,
    losses: RelayLosses,
    lacking: LackingEntries,
    again: BatchesAgain,
    /// The cut-offs whose batch was found held under another hash, already reported (6.6).
    splits_noticed: BTreeSet<(DeviceId, u64)>,
    create: Option<Body>,
    admission: Admission,
    ask_pace: AskPace,
    outbox_entries: VecDeque<Vec<u8>>,
    outbox_grants: VecDeque<Vec<u8>>,
    refused_grants: RefusedGrants,
    refused_batches: RefusedBatches,
    /// Actions made outside an event (at creation), given with the next event's.
    queued: Vec<Action>,
    target: Option<BTreeMap<DeviceId, u64>>,
    /// The entry the partner named as adding this device, while joining.
    added_by: Option<Hash>,
    /// While joining after a pairing: the time by which the list must add this device.
    added_before: Option<u64>,
    /// `addDevice` entries of paired devices, by hash.
    paired_adds: BTreeMap<Hash, PairedAdd>,
    /// While joining after a pairing: the relay showed, after [`Joining::added_before`], that
    /// the list does not add this device.
    join_failed: bool,
    /// While joining and not added yet: how many times it asked again.
    not_added: Option<u32>,
    relay: Option<DatabaseHeads>,
    session: Session,
    in_flight: bool,
    heads_due: bool,
    entries_due: bool,
    grants_due: bool,
    batches_due: bool,
    /// Whether this session fetched the entries the relay's first heads named, if any: nothing
    /// is sealed before, since they may remove a device or start an epoch.
    list_fetched: bool,
    exchanging: bool,
    /// Whether the exchange asked for more than reports, which count no exchange when refused.
    exchanged: bool,
    last_exchange: Option<u64>,
    error: Option<StatusError>,
    notices: Vec<Notice>,
    options: SyncOptions,
    reports: Reports,
    lifecycle: Lifecycle,
    recovery: Recovery,
    unreadable: Unreadable,
    change: Change,
    snapshots: Snapshots,
}

impl DatabaseSync {
    /// A database that starts syncing (7.2): the identity signs a `create` naming this device's
    /// keys and device ids, with the identity's grant of epoch 1, and the device grants itself
    /// epoch 1. The first exchange sends `createDatabase`, then logs in. The first event's
    /// actions store the `create` and the grant.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when the device ids are none or not in increasing order;
    /// [`Error::TooLarge`] when they are more than [`MAX_FIRST_DEVICE_IDS`]; the
    /// random source's error when it has no random bytes to give.
    pub fn create<R: RandomSource + ?Sized>(
        new: NewDatabase<'_>,
        random: &R,
    ) -> Result<Self, crate::SendError<R::Error>> {
        let refused = crate::SendError::Refused;
        let NewDatabase {
            sync_id,
            identity,
            device,
            device_ids,
            epoch_key,
            admission,
        } = new;
        check_device_ids(&device_ids).map_err(refused)?;
        let rand = crate::SendError::Random;
        let identity_grant = make_grant(
            &sync_id,
            1,
            &epoch_key,
            identity.public_keys(),
            identity,
            random,
        )
        .map_err(rand)?;
        let body = EntryBody {
            sync_id,
            number: 1,
            parents: Vec::new(),
            signer: identity.public_keys().fingerprint(),
            kind: Kind::Create {
                suite: 1,
                identity_keys: KeyBytes::of(identity.public_keys()),
                device_keys: KeyBytes::of(device.public_keys()),
                device_ids: device_ids.clone(),
                key_check: database_key_check(&epoch_key, &sync_id, 1),
                identity_grant,
            },
        };
        let entry = Entry::sign(body, identity, random).map_err(rand)?.encode();
        let own_grant = make_grant(
            &sync_id,
            1,
            &epoch_key,
            device.public_keys(),
            &device,
            random,
        )
        .map_err(rand)?;
        let mut list = DeviceList::new(sync_id, identity.public_keys().fingerprint());
        list.receive(&entry).map_err(refused)?;
        let mut keys = EpochKeys::new(sync_id);
        keys.insert(1, epoch_key);
        let mut sync = Self::new(sync_id, device, device_ids, list, keys);
        sync.queued = vec![
            Action::StoreEntry {
                sync_id,
                entry: entry.clone(),
            },
            Action::StoreGrant {
                sync_id,
                grant: own_grant.clone(),
            },
        ];
        sync.create = Some(Body::CreateDatabase {
            sync_id,
            entry,
            grants: vec![own_grant],
            admission,
        });
        Ok(sync)
    }

    /// A database that joins one that already syncs (7.3), with an empty database. It is
    /// [`State::Joining`] until it has processed every batch up to the partner's batch vector.
    #[must_use]
    pub fn join(joining: Joining) -> Self {
        let Joining {
            sync_id,
            identity,
            device,
            target,
            added_by,
            added_before,
        } = joining;
        let id = device_id(&sync_id, &device.public_keys().fingerprint());
        let list = DeviceList::new(sync_id, identity);
        let keys = EpochKeys::new(sync_id);
        let mut sync = Self::new(sync_id, device, vec![id], list, keys);
        sync.target = Some(target);
        sync.added_by = added_by;
        sync.added_before = added_before;
        sync
    }

    /// A database that synced before, from what the device stored (after a restart). Batches
    /// held whose transactions the core does not all hold yet are fetched and taken in again;
    /// own batches not acknowledged are sent again as the same bytes; own chains go on from
    /// where they were.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] when the device ids are not valid, or an own batch is not one of
    /// this device's; an entry's refusal by the list's checks (6.2).
    pub fn resume(stored: Stored) -> Result<Self, Error> {
        let Stored {
            sync_id,
            identity,
            device,
            device_ids,
            entries,
            grants,
            batches,
            version_vector,
            chains,
            unacknowledged,
            report_sequence,
            reports,
            previous_device,
            excluded,
            snapshots,
            state:
                SyncState {
                    created,
                    admission,
                    target,
                    added_by,
                    added_before,
                    paired_adds,
                    outbox_entries,
                    outbox_grants,
                    change,
                    new_keys_needed,
                    earlier_keys,
                    sealing_held,
                    started_from,
                    started_broken,
                    snapshot_tried,
                    removed_work,
                    recovering,
                    notices,
                    relay_faults,
                    gave_up_at,
                    own_removals: _,
                    left_ids: _,
                },
        } = stored;
        check_resumed_ids(&device_ids)?;
        let written = device_ids.clone();
        let mut list = DeviceList::new(sync_id, identity);
        for entry in &entries {
            list.receive(entry)?;
        }
        let keys = EpochKeys::new(sync_id);
        let mut sync = Self::new(sync_id, device, device_ids, list, keys);
        sync.take_grants(&grants, true, &mut Vec::new());
        sync.core_vector = version_vector;
        sync.removed_work = removed_work;
        sync.restore_chains(chains);
        sync.resume_snapshots(&snapshots, started_from, started_broken);
        if snapshot_tried {
            sync.batches_chosen();
        }
        sync.restore_held(batches);
        sync.restore_unacked(unacknowledged, &written)?;
        if !created {
            let entry = entries.first().cloned().ok_or(Error::InvalidValue)?;
            sync.create = Some(Body::CreateDatabase {
                sync_id,
                entry,
                grants,
                admission,
            });
        }
        sync.target = target;
        sync.added_by = added_by;
        sync.added_before = added_before;
        sync.outbox_entries = outbox_entries.into();
        sync.outbox_grants = outbox_grants.into();
        sync.restore_paired_adds(&paired_adds);
        sync.reports.sequence = report_sequence;
        sync.restore_reports(&reports);
        if let Some(previous) = previous_device {
            sync.resume_previous_keys(previous)?;
        }
        sync.resume_lifecycle(new_keys_needed, earlier_keys, sealing_held);
        sync.resume_comparing();
        sync.notices = notices;
        sync.relay_faults = relay_faults;
        sync.gave_up_at = gave_up_at;
        sync.resume_own_cutoffs();
        sync.resume_change(change);
        sync.resume_recovery(recovering);
        sync.removal_after_list_change();
        // Every cut-off again: a crash may have come between storing an entry and the core
        // carrying out the action it led to.
        let mut out = Vec::new();
        sync.accept_held(&mut out);
        sync.lift_cutoffs(&excluded, &mut out);
        sync.give_cutoffs(true, &mut out);
        sync.check_current_snapshot();
        sync.queued.extend(out);
        // Caught up before the restart: nothing fetched or processed would end joining.
        sync.end_joining_when_caught_up();
        Ok(sync)
    }

    /// Restores the own batches the relay had not acknowledged before a restart, each with its
    /// hash and the end of the chain before it when it opens.
    fn restore_unacked(
        &mut self,
        unacknowledged: Vec<Unacknowledged>,
        written: &[DeviceId],
    ) -> Result<(), Error> {
        for batch in unacknowledged {
            let header = Header::read(&batch.object)?;
            // An own batch above its stored chain means the chain was lost: going on would
            // sign a second batch under a number already used.
            let chain = self.chains.get(&header.device_id).map_or(0, |c| c.number);
            if header.sync_id != self.sync_id
                || !written.contains(&header.device_id)
                || header.number > chain
            {
                return Err(Error::InvalidValue);
            }
            // Its hash, to tell it from the relay's bytes after a `conflict` (7.5), and the one
            // before it, the last the relay may hold.
            let (hash, previous) = match crate::batch::open(&batch.object, &self.keys, &self.list) {
                Ok(crate::batch::Received::Ready(opened)) => {
                    let before = crate::batch::check_writes(&opened.batch, None, None)
                        .ok()
                        .map(|(first, _)| (opened.batch.previous(), first - 1));
                    (Some(opened.hash), before)
                }
                _ => (None, batch.before),
            };
            let own = OwnBatch::new(
                header.device_id,
                header.number,
                batch.object,
                batch.transactions,
                hash,
                previous,
            );
            self.unacked.push_back(own.kept(batch.sent));
        }
        self.unacked.make_contiguous().sort_by_key(OwnBatch::number);
        Ok(())
    }

    /// The batches stored: those whose transactions the core holds (or that were quarantined)
    /// with no hole from the first are processed; the others are fetched and taken in again.
    fn restore_held(&mut self, batches: Vec<(DeviceId, u64, Link)>) {
        let links: BTreeMap<(DeviceId, u64), Link> = batches
            .into_iter()
            .map(|(id, number, link)| ((id, number), link))
            .collect();
        let ids: BTreeSet<DeviceId> = links.keys().map(|&(id, _)| id).collect();
        // A device that started from a snapshot holds its frontier's batches as content.
        let started = self.started_numbers();
        for (id, &number) in &started {
            for vector in [&mut self.processed, &mut self.fetched] {
                let at = vector.entry(*id).or_insert(0);
                *at = (*at).max(number);
            }
        }
        for id in ids {
            let held = self.core_vector.get(&id).copied().unwrap_or(0);
            // Under an id of this device, only what another copy made is here: it follows the chain.
            let own = self.chains.get(&id).map_or(0, |chain| chain.number);
            let mut number = started.get(&id).copied().unwrap_or(0).max(own);
            while let Some(link) = links.get(&(id, number.saturating_add(1))) {
                if !link.quarantined && link.last_write > held {
                    break;
                }
                number += 1;
            }
            self.processed.insert(id, number);
            self.fetched.insert(id, number);
        }
        // Batches stored above the batch vector are fetched again; another batch at one of
        // their numbers is a second signing (6.6), as before the restart.
        let (held, above): (BTreeMap<_, _>, BTreeMap<_, _>) = links
            .into_iter()
            .partition(|((id, number), _)| *number <= self.processed.get(id).copied().unwrap_or(0));
        self.held = held;
        self.refetched = above
            .into_iter()
            .map(|(key, link)| (key, (link.hash, false)))
            .collect();
    }

    fn new(
        sync_id: SyncId,
        device: PrivateKeys,
        own_ids: Vec<DeviceId>,
        list: DeviceList,
        keys: EpochKeys,
    ) -> Self {
        let options = SyncOptions::default();
        let fingerprint = device.public_keys().fingerprint();
        Self {
            sync_id,
            fingerprint,
            device,
            own_ids,
            list,
            keys,
            grants_seen: BTreeSet::new(),
            grants_aside: BTreeSet::new(),
            held: BTreeMap::new(),
            refetched: BTreeMap::new(),
            fetched: BTreeMap::new(),
            processed: BTreeMap::new(),
            done: BTreeSet::new(),
            waiting: Vec::new(),
            pending: BTreeMap::new(),
            stalled: BTreeSet::new(),
            strays: BTreeMap::new(),
            unproven: BTreeMap::new(),
            refused: BTreeSet::new(),
            no_room: BTreeMap::new(),
            removed_work: BTreeMap::new(),
            handed: Vec::new(),
            applying: false,
            apply_again: false,
            core_vector: BTreeMap::new(),
            set_aside: BTreeMap::new(),
            copied_ids: BTreeMap::new(),
            brought: BTreeMap::new(),
            gatherer: Gatherer::new(options.gather()).expect("the default options are valid"),
            unsealed: VecDeque::new(),
            chains: BTreeMap::new(),
            unacked: VecDeque::new(),
            blocked: BTreeMap::new(),
            put_after: 0,
            transfers: Transfers::default(),
            hold: 0,
            append_after: 0,
            conflicts: BTreeSet::new(),
            conflict_waits: BTreeMap::new(),
            holds_nothing_back: BTreeSet::new(),
            looks: BTreeMap::new(),
            own_cut: BTreeMap::new(),
            told_beyond: BTreeSet::new(),
            gone: BTreeSet::new(),
            gave_up_at: Vec::new(),
            relay_faults: BTreeMap::new(),
            beyond_unborne: BTreeMap::new(),
            cutoffs_given: BTreeMap::new(),
            passed_on: BTreeSet::new(),
            parents_asked: 0,
            losses: RelayLosses::default(),
            lacking: LackingEntries::default(),
            again: BatchesAgain::default(),
            splits_noticed: BTreeSet::new(),
            create: None,
            admission: Admission::default(),
            ask_pace: AskPace::default(),
            outbox_entries: VecDeque::new(),
            outbox_grants: VecDeque::new(),
            refused_grants: RefusedGrants::default(),
            refused_batches: RefusedBatches::default(),
            queued: Vec::new(),
            target: None,
            added_by: None,
            added_before: None,
            paired_adds: BTreeMap::new(),
            join_failed: false,
            not_added: None,
            relay: None,
            session: Session::Closed,
            in_flight: false,
            heads_due: false,
            entries_due: false,
            grants_due: false,
            batches_due: false,
            list_fetched: false,
            exchanging: false,
            exchanged: false,
            last_exchange: None,
            error: None,
            notices: Vec::new(),
            options,
            reports: Reports::default(),
            change: Change::default(),
            lifecycle: Lifecycle::default(),
            recovery: Recovery::default(),
            unreadable: Unreadable::default(),
            snapshots: Snapshots::default(),
        }
    }

    /// Takes the options of the connection it is added to: the options are given once, to
    /// [`Connection::new`](super::Connection::new), for every database on it. Before any event:
    /// nothing waits in the batching window yet.
    pub(crate) fn use_options(&mut self, options: SyncOptions) {
        debug_assert_eq!(
            self.gatherer.waiting(),
            0,
            "options are taken before any event"
        );
        self.gatherer = Gatherer::new(options.gather()).expect("checked by `Connection::new`");
        self.options = options;
    }

    /// The database's sync id.
    #[must_use]
    pub fn sync_id(&self) -> SyncId {
        self.sync_id
    }

    /// The device list held.
    #[must_use]
    pub fn device_list(&self) -> &DeviceList {
        &self.list
    }

    /// The batch vector: for each device id, every batch up to this number is processed.
    #[must_use]
    pub fn batch_vector(&self) -> &BTreeMap<DeviceId, u64> {
        &self.processed
    }

    /// This device's ids in the database, to keep for [`Stored::device_ids`].
    #[must_use]
    pub fn device_ids(&self) -> &[DeviceId] {
        &self.own_ids
    }

    /// Actions made outside an event, to give with the next event's.
    pub(crate) fn take_queued(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.queued)
    }

    /// The relay stored the database, or already held it (`databaseExists` after a reply that
    /// was lost): log in now.
    pub(crate) fn created(&mut self, out: &mut Vec<Action>) {
        if self.create.take().is_some() {
            out.push(Action::Created {
                sync_id: self.sync_id,
            });
        }
    }

    /// Whether the database should log in on the connection now: not while it is held back
    /// (a joining device the relay does not know yet).
    pub(crate) fn wants_login(&self, now: u64) -> bool {
        self.session == Session::Closed
            && self.create.is_none()
            && !self.is_recovery_without_words()
            && now >= self.hold
    }

    /// The hold has passed and what it held back is on its way: it no longer wakes the caller.
    pub(crate) fn hold_over(&mut self) {
        self.hold = 0;
    }

    /// Whether the database is joining and the relay may not know it yet (`notDevice` is then
    /// retried, `spec/sync.md` section 13).
    pub(crate) fn is_joining(&self) -> bool {
        self.target.is_some()
    }

    /// The session opened: ask for the heads, then exchange.
    pub(crate) fn logged_in(&mut self) {
        self.session = Session::Open;
        self.list_fetched = false;
        self.hold = 0;
        self.heads_due = true;
        self.grants_due = true;
        self.error = None;
        self.batches_go_again();
        if !self.is_joining() {
            self.not_added = None;
        }
        self.lifecycle_logged_in();
    }

    /// The connection closed: requests in flight are lost, and the next connection logs in. A
    /// hold from the session ends with it; one from a refused login or create (a retry time,
    /// a joining device not added yet) still holds the next login back.
    pub(crate) fn connection_closed(&mut self) {
        if self.session == Session::Open {
            self.session = Session::Closed;
            self.hold = 0;
        }
        self.admission_connection_closed();
        self.list_fetched = false;
        self.in_flight = false;
        self.exchanging = false;
        self.exchanged = false;
        self.transfers.fetch_after = 0;
        self.reports_not_fetched(0);
        self.report_lost();
        self.snapshot_connection_closed();
        self.batches_lost();
        self.again_connection_closed();
        self.change.connection_closed();
    }

    /// Stops the database until the app asks again, with the relay's `code`.
    pub(crate) fn stop(&mut self, code: ErrorCode) {
        self.session = Session::Stopped;
        self.in_flight = false;
        self.reports_not_fetched(0);
        self.report_lost();
        self.batches_lost();
        self.set_error(code.name(), Some(code), None);
        if code == ErrorCode::DeviceRemoved {
            self.notice(Notice::DeviceRemoved);
            self.change_over_as_removed();
        }
    }

    /// While joining, the relay (`code`, at login) or the list it serves shows this device is
    /// not added yet (9.1 step 3, 9.2 step 6), or the relay lost the entry that added it (7.5):
    /// the database asks again after `joinRetry.first`,
    /// doubling up to `joinRetry.max`, and its status shows `code` meanwhile. It waits as long
    /// as it takes: the app may remove the database when its partner never adds it.
    pub(crate) fn not_added_yet(&mut self, code: ErrorCode, now: u64) {
        // After the time to be added, the relay's word that it is not ends the join (9.3).
        if code == ErrorCode::NotDevice
            && self.added_before.is_some_and(|at| now >= at)
            && !self.holds_own_add()
        {
            self.join_failed = true;
            return;
        }
        let tries = self.not_added.get_or_insert(0);
        let wait = self
            .options
            .join_retry
            .first
            .saturating_mul(1 << (*tries).min(32))
            .min(self.options.join_retry.max);
        *tries += 1;
        let until = now.saturating_add(wait);
        self.hold_until(until);
        self.set_error(code.name(), Some(code), Some(until));
    }

    /// The relay refused `requested` with `code`: what it asked for waits until `until`. For
    /// batches and reports only the asking waits; any other refusal holds every request back.
    pub(crate) fn refused(&mut self, requested: &Requested, code: ErrorCode, until: u64) {
        match requested {
            Requested::Batches | Requested::Conflict(..) | Requested::LookAgain(..) => {
                if code == ErrorCode::RateLimited {
                    self.transfers.fetch.slower();
                }
                if let Requested::Conflict(id, number) = requested {
                    self.look_failed(id);
                    if code == ErrorCode::SnapshotRequired {
                        // Deleted meanwhile: sent again, the batch is answered with `gap`.
                        self.conflicts.remove(&(*id, *number));
                        self.blocked.remove(id);
                    }
                }
                if matches!(requested, Requested::LookAgain(..)) {
                    // Deleted meanwhile, or refused: another try finds out.
                    self.give_up_pass();
                }
                self.transfers.fetch_after = self.transfers.fetch_after.max(until);
            }
            Requested::Reports => self.reports_not_fetched(until),
            Requested::Snapshot => {
                self.hold_until(until);
                self.snapshot_not_fetched();
            }
            Requested::Report => {
                self.hold_until(until);
                self.report_lost();
            }
            Requested::Put(_) => {
                self.hold_until(until);
                self.batches_lost();
            }
            _ => self.hold_until(until),
        }
    }

    /// The connection closed with `requested` in flight: batches go in smaller parts.
    pub(crate) fn cut_off(&mut self, requested: &Requested) {
        match requested {
            Requested::Batches | Requested::LookAgain(..) => self.transfers.fetch.slower(),
            Requested::Conflict(id, _) => {
                self.transfers.fetch.slower();
                self.look_failed(id);
            }
            Requested::Put(_) | Requested::PutAgain(_) => self.transfers.put.slower(),
            _ => {}
        }
    }

    /// `requested`, a message of `sent` bytes, and its reply of `received` bytes took little of
    /// the time they have: batches may go in larger parts.
    pub(crate) fn moved_quickly(&mut self, requested: &Requested, sent: u64, received: u64) {
        match requested {
            Requested::Batches | Requested::Conflict(..) | Requested::LookAgain(..) => {
                self.transfers.fetch.faster(received);
            }
            Requested::Put(_) | Requested::PutAgain(_) => self.transfers.put.faster(sent),
            _ => {}
        }
    }

    /// Whether batches are asked for in the smallest parts already.
    pub(crate) fn fetches_least(&self) -> bool {
        self.transfers.fetch.is_least()
    }

    /// Whether batches are sent in the smallest parts already.
    pub(crate) fn sends_least(&self) -> bool {
        self.transfers.put.is_least()
    }

    /// Whether nothing of an exchange is on its way, due or waiting after a refusal. A closed
    /// database is quiet: it waits to be let in, or the connection has it in its login queue.
    pub(crate) fn is_quiet(&self) -> bool {
        self.session != Session::Open
            || (!self.in_flight
                && !self.exchanging
                && self.put_after == 0
                && self.append_after == 0
                && self.reports.after == 0
                && self.blocked.values().all(|&until| until == u64::MAX))
    }

    /// The waits after a refusal that have passed end, also while a hold or a request on its way
    /// keeps what they held back: a time that is past would wake the caller without pause.
    pub(crate) fn waits_tick(&mut self, now: u64) {
        for after in [
            &mut self.transfers.fetch_after,
            &mut self.put_after,
            &mut self.append_after,
            &mut self.hold,
        ] {
            if now >= *after {
                *after = 0;
            }
        }
        self.blocked.retain(|_, until| *until > now);
        self.reports_tick(now);
        self.keyless_tick(now);
        self.refused_grants_tick(now);
        self.refused_batches_tick(now);
        self.unreadable_tick(now);
        self.compare_tick(now);
        self.relay_losses_tick(now);
    }

    /// Whether batches this exchange needs wait after a refusal: the exchange is not over.
    fn fetch_waits(&self, now: u64) -> bool {
        now < self.transfers.fetch_after
            && (self.batches_due || !self.conflicts.is_empty() || self.next_look().is_some())
    }

    /// Holds every request back until `until` (an error to fix, or to retry later).
    pub(crate) fn hold_until(&mut self, until: u64) {
        self.hold = self.hold.max(until);
    }

    /// Records the last error for the status.
    pub(crate) fn set_error(
        &mut self,
        name: &'static str,
        code: Option<ErrorCode>,
        retry_at: Option<u64>,
    ) {
        self.error = Some(StatusError {
            name,
            code,
            retry_at,
        });
    }

    /// Adds a notice, unless the same one waits already; two of the same number of batches left out
    /// are two groups of them. When [`MAX_NOTICES`] wait, a notice
    /// about the database takes the place of the oldest about one item; otherwise it is
    /// dropped. What a change of devices did ([`is_kept`]) always finds room, since a relay can
    /// fill the others.
    pub(crate) fn notice(&mut self, notice: Notice) {
        let counts = matches!(notice, Notice::BatchesLeftOut { .. });
        if !counts && self.notices.contains(&notice) {
            return;
        }
        let others = self.notices.iter().filter(|notice| !is_kept(notice));
        if !is_kept(&notice) && others.count() >= MAX_NOTICES {
            let minor = |n: &Notice| {
                matches!(
                    n,
                    Notice::InvalidEntry { .. }
                        | Notice::BatchRefused { .. }
                        | Notice::Quarantined { .. }
                        | Notice::RelayFault { .. }
                )
            };
            if minor(&notice) {
                return;
            }
            let Some(place) = self.notices.iter().position(minor) else {
                return;
            };
            self.notices.remove(place);
        }
        self.notices.push(notice);
    }

    /// The notices for the app. That a reset is advised is shown as long as the list, or what this
    /// device started from, says so, though the app cleared it.
    fn shown_notices(&self) -> Vec<Notice> {
        let mut notices = self.notices.clone();
        if (self.list.state().reset_advised() || self.is_start_cut_off())
            && self.is_current_device()
            && !notices.contains(&Notice::ResetAdvised)
        {
            notices.push(Notice::ResetAdvised);
        }
        notices.extend(self.only_in_this_copy());
        notices
    }

    /// The changes that only this device's files hold, as far as it knows: an earlier id was left
    /// to another copy of the files, which has not sent them (7.9). Nothing is said before
    /// this device has taken in what the relay has, since they may be there.
    fn only_in_this_copy(&self) -> Vec<Notice> {
        if self.copied_ids.values().all(|changes| *changes == 0)
            || self.relay.is_none()
            || self.pending_down() > 0
            || !self.is_current_device()
        {
            return Vec::new();
        }
        let devices = self.list.state().known_device_ids().iter();
        devices
            .filter(|(device, _)| **device != self.fingerprint)
            .filter_map(|(device, ids)| {
                let changes = ids.iter().filter_map(|id| self.copied_ids.get(id)).sum();
                (changes > 0).then_some(Notice::OnlyInThisCopy {
                    device: *device,
                    changes,
                })
            })
            .collect()
    }

    /// How many batches the relay has that this device has not taken in. Those above a removed
    /// device's cut-off do not count: they are set aside, if they open at all.
    fn pending_down(&self) -> u64 {
        let cutoffs = self.list.state().cutoffs();
        self.relay.as_ref().map_or(0, |relay| {
            let heads = relay.batch_heads.iter();
            heads
                .map(|(id, &n)| (id, cutoffs.get(id).map_or(n, |c| n.min(c.number))))
                .map(|(id, n)| n.saturating_sub(self.fetched.get(id).copied().unwrap_or(0)))
                .fold(0, u64::saturating_add)
        })
    }

    /// The app read the notices.
    pub(crate) fn clear_notices(&mut self, out: &mut Vec<Action>) {
        let kept = self.kept_notices();
        self.notices.clear();
        if !kept.is_empty() {
            self.keep_notices(out);
        }
    }

    /// The notices that a restart does not lose: what a change of devices did is told nowhere else.
    fn kept_notices(&self) -> Vec<Notice> {
        let notices = self.notices.iter().filter(|notice| is_kept(notice));
        notices.cloned().collect()
    }

    /// Has the caller keep them as they are now.
    fn keep_notices(&self, out: &mut Vec<Action>) {
        out.push(Action::KeepNotices {
            sync_id: self.sync_id,
            notices: self.kept_notices(),
        });
    }

    /// Asks the relay for news at the next chance (the interval).
    pub(crate) fn ask_for_heads(&mut self) {
        if self.session == Session::Open {
            self.heads_due = true;
        }
    }

    /// The app asks for an exchange now (`syncNow`): a stopped database logs in again, unless
    /// this device left, and one held back after an error tries at once. One that was removed on
    /// the relay's word logs in too: its answer says whether that still holds (7.8).
    pub(crate) fn sync_now(&mut self) {
        if self.session == Session::Stopped && !self.has_left() {
            self.session = Session::Closed;
        }
        self.ask_admission_anew();
        self.hold = 0;
        self.put_after = 0;
        self.transfers.fetch_after = 0;
        self.reports.after = 0;
        self.blocked.clear();
        self.holds_nothing_back.clear();
        self.ask_for_room();
        self.snapshot_sync_now();
        self.losses.sync_now();
        self.again.sync_now();
        self.ask_for_heads();
    }

    /// The relay's heads for this database (7.4). With `act`, what is due follows from them;
    /// without (a push in `interval` or `manual` mode), they only count for the status.
    pub(crate) fn on_heads(&mut self, heads: DatabaseHeads, act: bool) {
        if act {
            self.refused.clear();
            self.no_room.clear();
            let own: BTreeSet<&Hash> = self.list.state().heads().iter().collect();
            let theirs: BTreeSet<&Hash> = heads.entry_heads.iter().collect();
            if own != theirs || !self.list.missing_parents().is_empty() {
                self.entries_due = true;
            }
            self.list_fetched |= !self.entries_due;
            if self.relay_has_more(&heads) {
                self.batches_due = true;
            }
            self.grants_due |= self.waits_for_a_key();
            self.on_report_counter(heads.reports);
            self.recovery_heads(&heads);
            self.snapshot_named(heads.snapshot);
            self.choose_snapshot(heads.snapshot);
            self.change_heads(&heads);
            self.look_for_own_batches(&heads);
        }
        self.note_lost_batches(&heads);
        self.relay = Some(heads);
        self.end_comparing_at_head();
        self.batches_due |= act && !self.to_prove().is_empty();
    }

    /// Whether nothing more of `id` is asked for before the next exchange: the relay would give a
    /// batch again that was refused, or for which there is no room.
    fn is_stopped(&self, id: &DeviceId) -> bool {
        self.refused.contains(id) || self.no_room.contains_key(id)
    }

    fn relay_has_more(&self, heads: &DatabaseHeads) -> bool {
        heads
            .batch_heads
            .iter()
            .filter(|(id, _)| !self.is_stopped(id) && !self.is_rest_left_out(**id))
            .any(|(id, &n)| n > self.fetched.get(id).copied().unwrap_or(0))
    }

    /// Entries and grants made on this device (an `addDevice` and its grants, from pairing),
    /// to take into the list, store, and send with `appendEntries`, parents first.
    ///
    /// # Errors
    ///
    /// The first entry's refusal by the list's checks (6.2); entries after it are not taken.
    pub(crate) fn append(
        &mut self,
        entries: Vec<Vec<u8>>,
        grants: Vec<Vec<u8>>,
        out: &mut Vec<Action>,
    ) -> Result<(), Error> {
        for entry in &entries {
            self.list.receive(entry)?;
            out.push(Action::StoreEntry {
                sync_id: self.sync_id,
                entry: entry.clone(),
            });
        }
        self.outbox_entries.extend(entries);
        self.outbox_grants.extend(grants);
        self.keep_outbox(out);
        self.after_list_change();
        Ok(())
    }

    /// Stores the outbox. Entries passed on because the relay lacked them (7.5) are left out:
    /// after a restart they are sent again only when the relay is found lacking them again, so
    /// a refusal is never taken for the refusal of an entry made here, which would be forgotten.
    pub(super) fn keep_outbox(&self, out: &mut Vec<Action>) {
        out.push(Action::Outbox {
            sync_id: self.sync_id,
            entries: self
                .outbox_entries
                .iter()
                .filter(|bytes| {
                    self.passed_on.is_empty()
                        || Entry::decode(bytes)
                            .is_ok_and(|entry| !self.passed_on.contains(&entry.hash()))
                })
                .cloned()
                .collect(),
            grants: self
                .outbox_grants
                .iter()
                .chain(self.refused_grants.iter())
                .cloned()
                .collect(),
            paired_adds: self
                .paired_adds
                .iter()
                .filter(|(_, add)| add.answer.is_none())
                .map(|(&hash, _)| hash)
                .collect(),
        });
    }

    /// The relay refused the entry `hash` with `code`. Whether that is settled: an own entry of the
    /// change under way or of a recovery is made again, unless the same one can be sent again; one
    /// built on a refused entry went with it.
    fn own_entry_refused(
        &mut self,
        hash: &Hash,
        code: ErrorCode,
        now: u64,
        out: &mut Vec<Action>,
    ) -> bool {
        if self.passed_on.contains(hash) {
            return false;
        }
        let Some(entry) = self.list.entry(hash).cloned() else {
            return true;
        };
        if code.handling() == Handling::Retry {
            return false;
        }
        if self.makes_change(&entry) {
            self.change_refused(&entry, code, now, out);
            true
        } else if self.recovers_this_device(&entry) {
            self.own_add_refused(&entry, code, now, out);
            true
        } else {
            false
        }
    }

    /// The relay's answer `result`, 0 for stored, to the entry `hash` sent to it. `parents_wait`
    /// gets how long the entries wait if the relay lacks a parent of this one. Returns whether
    /// that is all there is to do for the entry.
    fn sent_entry_answered(
        &mut self,
        hash: &Hash,
        result: u64,
        parents_wait: &mut Option<u64>,
        now: u64,
        out: &mut Vec<Action>,
    ) -> bool {
        let code = ErrorCode::from_code(result).unwrap_or(ErrorCode::Internal);
        let handling = (result != 0).then(|| code.handling());
        // One built on an entry refused before it in this answer left the list with that.
        if result == ErrorCode::UnknownParent.code()
            && parents_wait.is_none()
            && self.list.entry(hash).is_some()
        {
            *parents_wait = Some(self.next_parents_wait());
        }
        if result != 0 && self.own_entry_refused(hash, code, now, out) {
            return true;
        }
        if code == ErrorCode::ListChanged {
            // Another entry than a removal is refused so for the number of heads.
            self.own_entry_answered(hash, result, out);
            self.entries_due = true;
            return true;
        }
        if result == 0 && !self.passed_on.contains(hash) {
            self.parents_asked = 0;
        }
        if result == 0 {
            // The relay sends its new heads to the other devices only.
            self.relay_has_entries(&[*hash]);
        }
        if result == 0 || matches!(handling, Some(Handling::Report | Handling::Drop)) {
            self.own_entry_answered(hash, result, out);
        }
        false
    }

    /// The relay's `results` for an `appendEntries` of the first `entries` entries and
    /// `grants` grants of the outbox, entries first. Those stored leave the outbox; those
    /// refused with an error to fix or retry stay, and the database waits before sending them
    /// again; so do the grants to a device whose `addDevice` stays; grants the relay has no room
    /// for are set aside for later; those refused for good leave it with a notice.
    pub(crate) fn appended(
        &mut self,
        entries: usize,
        grants: usize,
        results: &[Outcome],
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let sent_entries: Vec<Vec<u8>> = self
            .outbox_entries
            .drain(..entries.min(self.outbox_entries.len()))
            .collect();
        let sent_grants: Vec<Vec<u8>> = self
            .outbox_grants
            .drain(..grants.min(self.outbox_grants.len()))
            .collect();
        let mut again_entries = Vec::new();
        let mut again_grants = Vec::new();
        let mut no_room = Vec::new();
        // The devices whose `addDevice` stays: worked out at the first grant that needs them, as
        // the results of the entries come first.
        let mut to_add = None;
        let mut stored_grants = 0;
        let mut wait = 0;
        // How long the entries wait, if the relay lacks a parent of one.
        let mut parents_wait = None;
        for (place, outcome) in results.iter().enumerate() {
            if place < entries
                && let Some(hash) = sent_entries
                    .get(place)
                    .and_then(|bytes| Entry::decode(bytes).ok())
                    .map(|entry| entry.hash())
                && self.sent_entry_answered(&hash, outcome.code, &mut parents_wait, now, out)
            {
                continue;
            }
            if outcome.code == 0 {
                stored_grants += usize::from(place >= entries);
                continue;
            }
            let code = ErrorCode::from_code(outcome.code).unwrap_or(ErrorCode::Internal);
            let item = if place < entries {
                sent_entries.get(place)
            } else {
                sent_grants.get(place - entries)
            };
            let Some(item) = item.cloned() else {
                continue;
            };
            match code.handling() {
                Handling::Retry | Handling::Fix | Handling::Login => {
                    let this_wait = match (code.handling(), &outcome.value) {
                        (Handling::Retry, Value::Uint(wait)) => (*wait).clamp(1, MAX_RETRY_WAIT),
                        _ if code == ErrorCode::UnknownParent => parents_wait.unwrap_or(0),
                        _ => self.options.retry_later,
                    };
                    wait = wait.max(this_wait);
                    self.set_error(code.name(), Some(code), Some(now.saturating_add(wait)));
                    if place < entries {
                        again_entries.push(item);
                    } else {
                        again_grants.push(item);
                    }
                }
                Handling::Report if place >= entries && code == ErrorCode::QuotaExceeded => {
                    no_room.push(item);
                }
                // Refused only since the relay did not take the entry before it yet.
                Handling::Report
                    if place >= entries
                        && code == ErrorCode::InvalidEntry
                        && GrantHeader::read(&item).is_ok_and(|header| {
                            to_add
                                .get_or_insert_with(|| self.devices_to_add(&again_entries))
                                .contains(&header.recipient)
                        }) =>
                {
                    again_grants.push(item);
                }
                Handling::Report | Handling::Drop => {
                    if place < entries {
                        let hash = Entry::decode(&item).ok().map(|entry| entry.hash());
                        self.notice(Notice::InvalidEntry {
                            hash,
                            error: code.name(),
                        });
                    } else {
                        self.set_error(code.name(), Some(code), None);
                    }
                }
            }
        }
        for entry in again_entries.into_iter().rev() {
            self.outbox_entries.push_front(entry);
        }
        for grant in again_grants.into_iter().rev() {
            self.outbox_grants.push_front(grant);
        }
        if let Some(parents_wait) = parents_wait {
            self.send_entries_relay_lacks(out);
            wait = wait.max(parents_wait);
        }
        self.keep_refused_grants(no_room, stored_grants, now);
        // Those of an entry that was refused are not sent again.
        self.drop_grants_without_entry();
        if wait > 0 && !(self.outbox_entries.is_empty() && self.outbox_grants.is_empty()) {
            // Only the outbox waits: fetching goes on.
            self.append_after = self.append_after.max(now.saturating_add(wait));
        }
        self.keep_outbox(out);
        self.own_after_list_change(out);
        self.outbox_answered();
    }

    /// The next request of the exchange, if any is due and none is in flight (7.4, 7.5): heads,
    /// then entries and grants to send, entries, grants and batches to fetch, then own batches
    /// to send. `None` when nothing is due: the exchange ends.
    pub(crate) fn next_request(&mut self, now: u64) -> Option<(Body, Requested)> {
        if self.session != Session::Open || self.in_flight {
            return None;
        }
        if now < self.hold {
            return None;
        }
        self.hold = 0;
        let request = self.choose_request(now);
        match &request {
            Some((_, requested)) => {
                self.in_flight = true;
                self.exchanging = true;
                self.exchanged |= !matches!(requested, Requested::Reports);
            }
            None if self.exchanging && !self.fetch_waits(now) => {
                // The exchange ended: entries kept aside and heads named by reports count it
                // (6.2, 6.8). An error the device was to retry is over when nothing waits for
                // its retry; what waits for room on the relay is shown apart (`room_error`).
                // Reports refused again and again end no exchange: nothing else was asked for, so
                // what is waited for could not come.
                self.exchanging = false;
                if std::mem::take(&mut self.exchanged) || self.reports.after == 0 {
                    self.last_exchange = Some(now);
                    self.list.end_exchange();
                    self.end_report_exchange();
                    self.count_keyless_exchange(now);
                    self.count_lost_key_exchange();
                    self.end_recovery_without_keys();
                    self.count_unreadable_exchange(now);
                    self.end_conflict_waits();
                    self.end_compare_waits();
                    self.snapshot_exchange_ended();
                }
                if self.blocked.is_empty()
                    && self.put_after == 0
                    && self.append_after == 0
                    && self.reports.after == 0
                    && !self.snapshot_waits()
                    && self.error.is_some_and(|error| error.retry_at.is_some())
                {
                    self.error = None;
                }
            }
            None => {}
        }
        request
    }

    fn choose_request(&mut self, now: u64) -> Option<(Body, Requested)> {
        let sync_id = self.sync_id;
        // Logged in as the identity, the database fetches what the relay holds, then only sends
        // the reset, or the entry that adds this device (7.1, 7.3, 7.8).
        if self.lifecycle.is_identity_session() {
            if self.entries_due {
                let body = Body::FetchEntries {
                    sync_id,
                    heads: self
                        .heads_without_outbox()
                        .into_iter()
                        .take(MAX_FETCH_HASHES)
                        .collect(),
                    want: Vec::new(),
                };
                return Some((body, Requested::Entries));
            }
            if self.is_identity_entry_due() {
                // Made in `prepare` once the fetch is over.
                return None;
            }
            if self.outbox_entries.is_empty() && self.outbox_grants.is_empty() {
                self.outbox_answered();
                return None;
            }
            return (now >= self.append_after).then(|| self.append_request());
        }
        if self.heads_due {
            self.heads_due = false;
            let body = Body::GetHeads {
                sync_ids: vec![sync_id],
            };
            return Some((body, Requested::Heads));
        }
        if (!self.outbox_entries.is_empty() || !self.outbox_grants.is_empty())
            && now >= self.append_after
        {
            self.append_after = 0;
            self.lost_removals_go_first();
            return Some(self.append_request());
        }
        if self.entries_due {
            let checked = self.wanted_new_keys_entry();
            let heads = self
                .list
                .state()
                .heads()
                .iter()
                .take(MAX_FETCH_HASHES)
                .copied()
                .collect();
            let want = checked
                .into_iter()
                .chain(self.list.missing_parents())
                .chain(self.wanted_heads())
                .take(MAX_FETCH_HASHES)
                .collect();
            let body = Body::FetchEntries {
                sync_id,
                heads,
                want,
            };
            return Some((body, Requested::Entries));
        }
        if self.grants_due && self.lacks_a_key() {
            let have = self.grants_seen.iter().copied().collect();
            return Some((Body::FetchGrants { sync_id, have }, Requested::Grants));
        }
        self.grants_due = false;
        if let Some(request) = self.snapshot_request() {
            return Some(request);
        }
        let may_fetch = now >= self.transfers.fetch_after;
        if self.batches_due
            && may_fetch
            && self.batches_allowed(now)
            && let Some(request) = self.fetch_batches()
        {
            return Some(request);
        }
        if self.reports.due && now >= self.reports.after {
            self.reports_asked();
            return Some((Body::FetchReports { sync_id }, Requested::Reports));
        }
        if may_fetch && let Some(request) = self.look_request() {
            return Some(request);
        }
        // Before newer batches: it says only what the relay has, and a device that writes without
        // pause always has one to send (8.1).
        if let Some(report) = self.take_report() {
            return Some((Body::PutReport { sync_id, report }, Requested::Report));
        }
        if now >= self.put_after {
            self.put_after = 0;
            self.blocked.retain(|_, until| *until > now);
            if let Some(request) = self.put_again_request().or_else(|| self.put_request()) {
                return Some(request);
            }
        }
        self.put_snapshot_request()
    }

    /// The next request for the relay's bytes under an own batch's number, if any is wanted.
    fn look_request(&mut self) -> Option<(Body, Requested)> {
        // Kept until its reply is judged, so a lost reply asks again.
        if let Some(&(device_id, number)) = self.conflicts.first() {
            return Some(self.conflict_request(device_id, number));
        }
        if let Some((device_id, number)) = self.next_look_again() {
            let (body, _) = self.conflict_request(device_id, number);
            return Some((body, Requested::LookAgain(device_id, number)));
        }
        let (device_id, number) = self.next_look()?;
        Some(self.conflict_request(device_id, number))
    }

    /// Whether nothing of an exchange is due: nothing to ask for, fetch, judge or send but a
    /// report.
    fn nothing_due(&self) -> bool {
        // Reports refused for now do not hold this device's own back.
        let reports_due = self.reports.due && self.reports.after == 0;
        !self.in_flight
            && !self.heads_due
            && !self.entries_due
            && !self.batches_due
            && !reports_due
            && !self.applying
            && self.outbox_entries.is_empty()
            && self.outbox_grants.is_empty()
            && self.conflicts.is_empty()
            && self.next_look().is_none()
            && !self.snapshot_busy()
    }

    /// Work done between requests, which may need random bytes: sealing own transactions, a
    /// rotation the list needs, grants owed, and the report.
    ///
    /// # Errors
    ///
    /// The random source's error; what was due stays due.
    pub(crate) fn prepare<R: cairndb_crypto::RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if self.session == Session::Stopped {
            return Ok(());
        }
        self.settle_unreachable(out);
        self.make_change(now, random, out)?;
        self.add_itself(now, random, out)?;
        self.rotate_if_needed(now, random, out)?;
        self.bring_batches_back(now, random, out)?;
        self.seal(now, random, out)?;
        if self.session == Session::Open {
            self.make_reports_and_grants(now, random, out)?;
            self.snapshot_prepare(now, random, out)?;
        }
        Ok(())
    }

    fn append_request(&self) -> (Body, Requested) {
        let entries: Vec<Vec<u8>> = self
            .outbox_entries
            .iter()
            .take(MAX_APPEND_ENTRIES)
            .cloned()
            .collect();
        let grants: Vec<Vec<u8>> = self
            .outbox_grants
            .iter()
            .take(MAX_APPEND_GRANTS)
            .cloned()
            .collect();
        let requested = Requested::Append {
            entries: entries.len(),
            grants: grants.len(),
        };
        let body = Body::AppendEntries {
            sync_id: self.sync_id,
            entries,
            grants,
        };
        (body, requested)
    }

    /// A `fetchBatches` with what is left of `catchUpMemory`. When the memory is taken by
    /// transactions the core held back, the highest of their batches are dropped to make room
    /// (fetched again later); and while other device ids have batches to fetch, the stalled
    /// ones are left out, as their transactions wait for those batches.
    fn fetch_batches(&mut self) -> Option<(Body, Requested)> {
        if self.room() == 0 {
            let memory = self.options.catch_up_memory;
            self.drop_held_back(memory - memory / 4);
        }
        let room = self.room();
        if room == 0 {
            return None;
        }
        let mut since = self.fetched.clone();
        if let Some(relay) = &self.relay {
            let others_due = relay.batch_heads.iter().any(|(id, &n)| {
                !self.stalled.contains(id)
                    && !self.is_stopped(id)
                    && !self.is_rest_left_out(*id)
                    && n > self.fetched.get(id).copied().unwrap_or(0)
            });
            let stalled = self.stalled.iter().filter(|_| others_due);
            let to_prove = self.to_prove();
            for (id, &last) in &to_prove {
                since.insert(*id, last);
            }
            let left_out = relay.batch_heads.keys();
            let left_out =
                left_out.filter(|id| self.is_rest_left_out(**id) && !to_prove.contains_key(*id));
            let stopped = self.refused.iter().chain(self.no_room.keys());
            for id in stopped.chain(stalled).chain(left_out) {
                if let Some(&head) = relay.batch_heads.get(id) {
                    let at = since.entry(*id).or_insert(0);
                    *at = (*at).max(head);
                }
            }
        }
        let body = Body::FetchBatches {
            sync_id: self.sync_id,
            since,
            max_bytes: room,
        };
        self.batches_chosen();
        Some((body, Requested::Batches))
    }

    /// Whether this device lacks a key it needs: of an epoch entry that is not void, or one
    /// that something waits to be opened with.
    fn lacks_a_key(&self) -> bool {
        !self.missing_keys().is_empty()
    }

    /// The bytes of batches to ask for: what decompresses to what is left of `catchUpMemory`,
    /// if it does so as the last reply did, at most 4 MiB, or less on a slow link. 0 only when
    /// nothing is left.
    fn room(&self) -> u64 {
        let used = self.memory_used();
        let left = self.options.catch_up_memory.saturating_sub(used);
        let sealed = left.div_ceil(self.transfers.expansion.max(1));
        u64::try_from(sealed)
            .unwrap_or(u64::MAX)
            .min(self.transfers.fetch.bytes())
    }

    /// The reply to a request came: the next one may go.
    pub(crate) fn reply_came(&mut self) {
        self.in_flight = false;
    }

    /// When the database wants to be woken: the end of the batching window, or, while logged
    /// in, the time requests or `putBatches` may go again. `room` says whether the connection
    /// may send a request: if not, the reply that makes room wakes what only waits to be sent.
    pub(crate) fn wakes_at(&self, connected: bool, room: bool) -> Option<u64> {
        let open = self.session == Session::Open;
        // Held back while logged in, or before logging in (a refused login, joining). A hold
        // kept across a close wakes nothing until the connection is open again: the
        // connection's own retry wakes the caller first, and the login waits for the hold.
        let hold =
            (connected && self.hold > 0 && self.session != Session::Stopped).then_some(self.hold);
        let puts = !self.unacked.is_empty() || self.again.is_under_way();
        let put = (open && self.put_after > 0 && puts).then_some(self.put_after);
        let append = (open && self.append_after > 0).then_some(self.append_after);
        let fetch = (open && self.transfers.fetch_after > 0).then_some(self.transfers.fetch_after);
        let blocked = self
            .blocked
            .values()
            .copied()
            .filter(|&until| open && until < u64::MAX)
            .min()
            // Looked at again only once `putBatches` may go.
            .map(|until| until.max(self.put_after));
        let report = self.report_wakes_at().filter(|_| open && room);
        let snapshot = self.snapshot_wakes_at().filter(|_| open);
        [
            self.gatherer.due_at().filter(|_| room && self.may_seal()),
            hold,
            put,
            append,
            fetch,
            blocked,
            report,
            self.keyless_wakes_at().filter(|_| open),
            self.unreadable_wakes_at().filter(|_| open),
            self.refused_grants_wake_at().filter(|_| open),
            self.refused_batches_wake_at().filter(|_| open),
            self.change_wakes_at().filter(|_| open && room),
            self.recovery_wakes_at().filter(|_| open && room),
            self.waiting_wakes_at(),
            snapshot,
            self.compare_wakes_at().filter(|_| open),
            self.losses.wakes_at().filter(|_| open),
            self.again_wakes_at().filter(|_| open),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The database's status for the app (section 15), given the connection's state.
    pub(crate) fn status(&self, connection: State) -> Status {
        let state = match self.session {
            Session::Stopped => State::Stopped,
            _ if self.target.is_some() && connection != State::Off => State::Joining,
            Session::Open if self.in_flight || self.exchanging => State::Syncing,
            // Own writes that cannot be sealed, or no key to read the others' with: another
            // device's grant, or a rotation, is waited for.
            Session::Open
                if self.lacks_the_current_key() || self.has_unsealed() && !self.may_seal() =>
            {
                State::Waiting
            }
            Session::Open
                if self.waits_for_batches()
                    || self.snapshot_waits()
                    || self.starts_above_a_cutoff()
                    || self.keeps_a_snapshot_back() =>
            {
                State::Waiting
            }
            // The relay refused own batches for now, or can take none, or lets a removed device in.
            Session::Open
                if !self.unacked.is_empty()
                    || self.waits_for_lost()
                    || self.lost_entries_error().is_some() =>
            {
                State::Waiting
            }
            Session::Open if self.pending_change().is_some() => State::Waiting,
            Session::Open => State::UpToDate,
            Session::Closed if connection == State::Syncing && self.not_added.is_some() => {
                State::Waiting
            }
            Session::Closed => connection,
        };
        let state_of = self.list.state();
        let earlier = self.own_earlier_keys();
        let holding_back = self.holding_back_snapshots();
        let devices = state_of
            .known_device_ids()
            .iter()
            .map(|(fingerprint, ids)| {
                let report = self.reports.latest(fingerprint);
                DeviceStatus {
                    fingerprint: *fingerprint,
                    device_ids: ids.iter().copied().collect(),
                    this_device: *fingerprint == self.fingerprint,
                    current: state_of.is_current(fingerprint) || self.is_going(fingerprint),
                    added: state_of
                        .added_by_removed()
                        .get(fingerprint)
                        .map(|added| added.iter().copied().collect())
                        .unwrap_or_default(),
                    removed_at: self.reports.removed_at.get(fingerprint).copied(),
                    report_time: report.map(|r| r.time),
                    report_schema: report.map(|r| r.schema),
                    earlier_keys_of_this_device: earlier.contains(fingerprint),
                    holds_back_snapshots: holding_back.contains(fingerprint),
                }
            })
            .collect();
        Status {
            state,
            pending_up: self.pending_up(),
            pending_down: self.pending_down(),
            waiting_for: self.waiting_for(),
            last_exchange: self.last_exchange,
            error: self.shown_error(),
            notices: self.shown_notices(),
            devices,
            pending_entries: self.outbox_entries.len(),
            change: self.pending_change(),
            needs_words: self.is_recovery_without_words(),
            snapshot: self.current_snapshot(),
            pending_attachments: PendingAttachments::default(),
        }
    }

    /// The error for the status: the device's own, which the person must act on, before what waits
    /// for room and goes by itself.
    fn shown_error(&self) -> Option<StatusError> {
        let lost_entries = self
            .lost_entries_error()
            .filter(|_| self.session == Session::Open);
        // These come from the entries that the relay lost.
        let is_of_lost_entries = |error: &StatusError| {
            matches!(
                error.code,
                Some(ErrorCode::UnknownEpoch | ErrorCode::UnknownParent)
            )
        };
        let error = self
            .error
            .filter(|error| lost_entries.is_none() || !is_of_lost_entries(error));
        let own_error = if self.starts_above_a_cutoff() {
            Some(CUTOFF_BELOW_SNAPSHOT)
        } else if self.keeps_a_snapshot_back() {
            Some(SNAPSHOT_HELD_BACK)
        } else {
            let lost_batches = self.session == Session::Open && self.relay_lost_batches();
            lost_entries.or(lost_batches.then_some(RELAY_LOST_DATA))
        };
        let batches_go_at = self.again_retry_at().filter(|_| lost_entries.is_none());
        let to_error = |name| StatusError {
            name,
            code: None,
            retry_at: batches_go_at.filter(|_| name == RELAY_LOST_DATA),
        };
        // Before every other error: a device that the person removed may be let in.
        let lost_removal = lost_entries.filter(|name| *name == RELAY_LOST_REMOVAL);
        let own_error = own_error.map(to_error);
        lost_removal
            .map(to_error)
            .or(error)
            .or(own_error)
            .or_else(|| self.room_error())
    }

    /// The device ids the device list binds to this device's keys: those its `create` names, or
    /// the one derived from the keys.
    #[must_use]
    pub fn bound_ids(&self) -> Vec<DeviceId> {
        self.known_ids(&self.fingerprint)
    }

    /// How many batches the relay has that this device has not taken in, those it set aside unread
    /// too; none while there is no session, as the relay may have more.
    #[must_use]
    pub fn unread_batches(&self) -> Option<u64> {
        let relay = self
            .relay
            .as_ref()
            .filter(|_| self.session == Session::Open)?;
        let unread = relay.batch_heads.iter().map(|(id, &head)| {
            let processed = self.processed.get(id).copied().unwrap_or(0);
            let above = (*id, processed + 1)..=(*id, head.max(processed + 1));
            let done = self.done.range(above).count() as u64;
            head.saturating_sub(processed).saturating_sub(done)
        });
        // A relay can name any number.
        Some(unread.fold(0, u64::saturating_add))
    }

    /// The last write of the batch that an entry signed by this device names of `device_id`. This
    /// device held it, with every batch before it. If it no longer has the batch, the last write
    /// of the last one below it that it has. 0 when the entry names none.
    #[must_use]
    pub fn last_write_named(&self, device_id: DeviceId, named: &LastBatch) -> u64 {
        let Some(hash) = named.hash else {
            return 0;
        };
        let cutoff = crate::device_list::Cutoff {
            number: named.number,
            hashes: [hash].into(),
        };
        let started = self.started_batch(device_id);
        if let Some(link) = self.received_link(device_id, named.number) {
            return if link.hash == hash {
                link.last_write
            } else {
                0
            };
        }
        self.own_batch_named(device_id, &cutoff).unwrap_or_else(|| {
            let held = self.held.range((device_id, 0)..(device_id, named.number));
            let started = started.filter(|(number, _)| *number < named.number);
            held.map(|(_, link)| link.last_write)
                .chain(started.map(|(_, link)| link.last_write))
                .max()
                .unwrap_or(0)
        })
    }

    /// The epochs of the batches that wait here for a key. Not of those above a removed device's
    /// cut-off, which are set aside at most.
    pub(super) fn keyless_batches(&self) -> impl Iterator<Item = u32> {
        let cutoffs = self.list.state().cutoffs();
        self.waiting.iter().filter_map(|batch| {
            let cutoff = cutoffs.get(&batch.device_id);
            batch
                .key_of
                .filter(|_| cutoff.is_none_or(|cutoff| batch.number <= cutoff.number))
        })
    }

    /// Whether a batch waits here for a key, one that counts was refused or found no room, or the
    /// core holds back transactions that saw one that is missing. A removed device's counts at or
    /// below its cut-off: a join can end without it, and what other devices built on it is
    /// then left out here.
    fn waits_for_batches(&self) -> bool {
        let state = self.list.state();
        let current = state.current_device_ids();
        let counts = |id: &DeviceId| {
            let processed = self.processed.get(id).copied().unwrap_or(0);
            let cutoff = state.cutoffs().get(id);
            current.values().any(|own| own.contains(id))
                || cutoff.is_some_and(|cutoff| processed < cutoff.number)
        };
        self.keyless_batches().next().is_some()
            || self.refused.iter().any(counts)
            || self.no_room.keys().any(counts)
            || !self.applying && self.has_held_back()
    }

    fn waiting_for(&self) -> WaitingFor {
        let mut device_ids = BTreeSet::new();
        let mut transactions = 0;
        for pending in self.pending.values() {
            for transaction in &pending.transactions {
                if !self.is_done(transaction) {
                    transactions += 1;
                    device_ids.insert(transaction.device_id);
                }
            }
        }
        WaitingFor {
            transactions,
            device_ids: device_ids.into_iter().collect(),
        }
    }

    /// After the list changed: notices from its state, batches waiting for an entry or key
    /// tried again by the caller, grants asked for, own transactions sealed if they waited.
    fn after_list_change(&mut self) {
        // A batch refused may be good by the list as it is now.
        self.batches_due |= !std::mem::take(&mut self.refused).is_empty();
        self.batches_due |= !std::mem::take(&mut self.no_room).is_empty();
        // So is work of a removed device that was left out, if it no longer is (6.6).
        let relay = self.relay.as_ref();
        self.batches_due |= relay.is_some_and(|relay| self.relay_has_more(relay));
        self.batches_due |= !self.to_prove().is_empty();
        let state = self.list.state();
        let (needs_reset, reset_advised) = (state.needs_reset(), state.reset_advised());
        let epoch = state.epoch();
        self.removal_after_list_change();
        self.change_after_list_change();
        self.reports.epoch_now(epoch);
        if needs_reset {
            self.notice(Notice::NeedsReset);
        }
        if reset_advised || self.is_start_cut_off() {
            self.notice(Notice::ResetAdvised);
        }
        self.grants_due = true;
        let mut out = Vec::new();
        self.accept_held(&mut out);
        if self.pending.is_empty() {
            self.give_cutoffs(false, &mut out);
            self.check_current_snapshot();
        } else {
            // What the core held back may have waited for writes the list now accepts.
            self.hand_taken_in(&mut out);
        }
        self.retry_waiting_reports(&mut out);
        self.own_after_list_change(&mut out);
        self.queued.extend(out);
    }

    /// Tells the core of the ids of `excluded` that have no cut-off in the list. Not of this
    /// device's own: a write set aside there may never have been sent, and taken back, the
    /// others would wait for it.
    pub(super) fn lift_cutoffs(&self, excluded: &BTreeSet<DeviceId>, out: &mut Vec<Action>) {
        let cutoffs = self.list.state().cutoffs();
        let lifted = excluded.iter().filter(|id| {
            let own = self.own_ids.contains(id) || self.chains.contains_key(*id);
            !own && !cutoffs.contains_key(*id)
        });
        out.extend(lifted.map(|id| Action::Cutoff {
            sync_id: self.sync_id,
            device_id: *id,
            last_write: None,
        }));
    }

    /// Gives the caller the cut-offs of other devices' ids whose cut-off or last write accepted
    /// changed since it was last told (a batch taken in can raise it), or every one with `all`
    /// ([`Action::Cutoff`], 6.6).
    pub(super) fn give_cutoffs(&mut self, all: bool, out: &mut Vec<Action>) {
        let now: BTreeMap<DeviceId, (crate::device_list::Cutoff, u64)> = self
            .list
            .state()
            .cutoffs()
            .iter()
            .filter(|(id, _)| !self.own_ids.contains(id))
            .map(|(id, cutoff)| (*id, (cutoff.clone(), self.last_write_accepted(*id, cutoff))))
            .collect();
        let ids: BTreeSet<DeviceId> = now
            .keys()
            .chain(self.cutoffs_given.keys())
            .copied()
            .collect();
        for id in ids {
            let given = now.get(&id);
            // The batch held at the cut-off's number is not the one a removal named: the
            // removed device signed two batches under that number (6.6). Reported once,
            // whichever arrived first. When only the frontier of the snapshot this device
            // started from names another hash there, no second batch is held as proof: the
            // snapshot's signer or the remover shows another history (`forkSuspected`, 8.4).
            if let Some((cutoff, _)) = given
                && !cutoff.is_disputed()
                && self.cutoff_split(id, cutoff)
                && self.splits_noticed.insert((id, cutoff.number))
            {
                let notice = match self.started_signer() {
                    Some(signer) if !self.held.contains_key(&(id, cutoff.number)) => {
                        Notice::ForkSuspected { device: signer }
                    }
                    _ => Notice::Equivocation {
                        device_id: id,
                        number: cutoff.number,
                    },
                };
                self.notice(notice);
            }
            if !all && given == self.cutoffs_given.get(&id) {
                continue;
            }
            // The relay goes as low as a cut-off: a frontier it refused may do now.
            self.snapshots.too_low.clear();
            out.push(Action::Cutoff {
                sync_id: self.sync_id,
                device_id: id,
                last_write: given.map(|(_, last_write)| *last_write),
            });
        }
        self.cutoffs_given = now;
    }

    /// For each device id with a write that is not taken in while the list stays as it is, the lowest such write: those the core set aside, and those above a
    /// cut-off whose own batch this device holds. Before that, the last write accepted can
    /// still rise.
    fn writes_left_out(&self) -> BTreeMap<DeviceId, u64> {
        let mut from = self.set_aside.clone();
        for (id, cutoff) in self.list.state().cutoffs() {
            let is_reached = cutoff.number == 0
                || self.cutoff_split(*id, cutoff)
                || self
                    .received_link(*id, cutoff.number)
                    .is_some_and(|link| !link.quarantined);
            if is_reached && !self.own_ids.contains(id) {
                let first = self.last_write_accepted(*id, cutoff).saturating_add(1);
                let lowest = from.entry(*id).or_insert(first);
                *lowest = (*lowest).min(first);
            }
        }
        from
    }

    /// The last write number of `id` that `cutoff` accepts and that the batches held prove: a
    /// batch held but quarantined is not proven to be on the chain up to the batch named (9.4
    /// step 7), so nothing from its first write on is accepted yet. Below that: the cut-off's
    /// batch when it is taken in with the hash named, else the last batch taken in below it,
    /// else nothing. Writes not held were never given to the core, so a gap does not matter.
    /// When the cut-off is disputed, or the batch held at its number has another hash than the
    /// one named, the id's chains split somewhere at or below that number, and nothing held is
    /// proven to be on the named one: nothing is accepted (6.6). The frontier batch of the
    /// snapshot this device started from counts as a batch taken in (8.4, "Counts").
    fn last_write_accepted(&self, id: DeviceId, cutoff: &crate::device_list::Cutoff) -> u64 {
        if self.cutoff_split(id, cutoff) {
            return 0;
        }
        let held = || {
            self.held
                .range((id, 0)..=(id, u64::MAX))
                .map(|(_, link)| link)
        };
        let named = self
            .received_link(id, cutoff.number)
            .filter(|link| {
                !link.quarantined
                    && !cutoff.is_disputed()
                    && cutoff.hashes.first() == Some(&link.hash)
            })
            .map(|link| link.last_write)
            .or_else(|| self.own_batch_named(id, cutoff));
        let accepted = named.unwrap_or_else(|| {
            let taken_in = self
                .held
                .range((id, 0)..(id, cutoff.number))
                .rfind(|(_, link)| !link.quarantined)
                .map(|(&(_, number), link)| (number, link.last_write));
            let started = self
                .started_batch(id)
                .filter(|(number, _)| *number < cutoff.number)
                .map(|(number, link)| (number, link.last_write));
            // On a tie the batch taken in counts, as in `received_link`: the last of the
            // largest wins.
            started
                .into_iter()
                .chain(taken_in)
                .max_by_key(|(number, _)| *number)
                .map_or(0, |(_, last_write)| last_write)
        });
        let unproven = held()
            .filter(|link| link.quarantined)
            .map(|link| link.first_write.saturating_sub(1))
            .min();
        unproven.map_or(accepted, |cap| accepted.min(cap))
    }

    /// The last write of the batch `cutoff` names when this device sealed it, under an id of
    /// its keys since replaced (7.9): such batches are its own, never held as another
    /// device's, and a removal of the earlier keys names one of them. None when this device
    /// sealed no batch with that number and hash.
    pub(super) fn own_batch_named(
        &self,
        id: DeviceId,
        cutoff: &crate::device_list::Cutoff,
    ) -> Option<u64> {
        let chain = self.chains.get(&id)?;
        if cutoff.number == 0 || cutoff.is_disputed() {
            return None;
        }
        let (hash, last_write) = if cutoff.number == chain.number {
            (chain.hash, chain.last_write)
        } else {
            *self.snapshots.own.get(&(id, cutoff.number))?
        };
        (cutoff.hashes.first() == Some(&hash)).then_some(last_write)
    }

    /// Whether the chain of `id` splits at or below its cut-off: the cut-off is disputed, or the
    /// batch held at its number has another hash than the one named.
    fn cutoff_split(&self, id: DeviceId, cutoff: &crate::device_list::Cutoff) -> bool {
        cutoff.number > 0
            && (cutoff.is_disputed()
                || self
                    .received_link(id, cutoff.number)
                    .is_some_and(|link| !cutoff.hashes.contains(&link.hash)))
    }

    /// The exchange ended: the relay's bytes waiting for a key after `conflict` are fetched and
    /// judged again in a new exchange, each at most three times (7.5 step 1).
    fn end_conflict_waits(&mut self) {
        if self.conflict_waits.is_empty() {
            return;
        }
        for (slot, waited) in &mut self.conflict_waits {
            *waited += 1;
            self.conflicts.insert(*slot);
        }
        self.heads_due = self.session == Session::Open;
    }

    /// The core's log changed other than by an `Apply`: a cut-off or a snapshot set writes aside
    /// or no longer does. A frontier names only what the core holds (8.4).
    pub(crate) fn core_holds(&mut self, version_vector: BTreeMap<DeviceId, u64>) {
        if self.core_vector != version_vector {
            self.core_vector = version_vector;
            self.snapshots.check_due = true;
        }
    }

    /// What the core holds that reports tell (8.1).
    pub(crate) fn core_state(
        &mut self,
        schema: u64,
        quarantined: u64,
        mut refused: Vec<DeviceId>,
        set_aside: BTreeMap<DeviceId, u64>,
    ) {
        self.set_aside = set_aside;
        refused.sort_unstable();
        refused.dedup();
        self.reports.schema = schema;
        self.reports.quarantined = quarantined;
        self.reports.refused = refused;
        self.reports.core_known = true;
    }

    /// The earlier ids of this device that another copy of the files may use too, each with how
    /// many transactions are in no batch the core knows.
    pub(crate) fn ids_copied(&mut self, copied: Vec<(DeviceId, u64)>) {
        self.copied_ids = copied.into_iter().collect();
    }

    /// For each own id, the last write that others hold as far as the core knows.
    pub(crate) fn writes_brought(&mut self, brought: BTreeMap<DeviceId, u64>) {
        self.brought = brought;
    }

    /// The relay shows this device another history than the snapshot it started from: the
    /// database stops until the app changes something (8.4, "Counts").
    fn stop_on_fork(&mut self) {
        self.session = Session::Stopped;
        self.in_flight = false;
        self.reports_not_fetched(0);
        self.set_error("forkSuspected", None, None);
    }
}

/// Whether a restart does not lose `notice`: it says what a change of devices did.
fn is_kept(notice: &Notice) -> bool {
    matches!(
        notice,
        Notice::RemovalUndone { .. } | Notice::BatchesLeftOut { .. }
    )
}

/// The device ids of a `create`, or of a device resuming: at least one, in increasing order.
/// As [`check_device_ids`], but none is allowed: the core writes under an id no keys own and
/// this device sealed under none, so it seals nothing until it has new keys (7.9).
fn check_resumed_ids(ids: &[DeviceId]) -> Result<(), Error> {
    if ids.is_empty() {
        Ok(())
    } else {
        check_device_ids(ids)
    }
}

fn check_device_ids(ids: &[DeviceId]) -> Result<(), Error> {
    if ids.len() > MAX_FIRST_DEVICE_IDS {
        return Err(Error::TooLarge);
    }
    if ids.is_empty() || ids.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(Error::InvalidValue);
    }
    Ok(())
}
