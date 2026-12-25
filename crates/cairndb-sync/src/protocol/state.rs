//! The small parts of a database's sync that the caller keeps across a restart and that have no
//! table of their own, and their one encoding: the `syncState` row of `cairn_meta`
//! (`spec/storage.md` section 15.1).

use std::collections::BTreeMap;

use super::change::AskedChange;
use super::codes::ErrorCode;
use super::events::{NewKeysReason, SealingHeld};
use super::status::Notice;
use crate::cbor::Item;
use crate::device_list::{DeviceId, Fingerprint, Hash};
use crate::error::Error;
use crate::snapshot::SnapshotId;

/// What the caller keeps of a database's sync that has no table of its own
/// (`spec/storage.md` section 15.1, "What sync keeps across a restart"), from the actions
/// named on each part. [`SyncState::encode`] gives the bytes to keep, [`SyncState::decode`]
/// reads them back.
/// [`SyncState::default`] is a database that was created by this device and not yet
/// [`Created`](super::Action::Created).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // each flag is one independent fact to keep
pub struct SyncState {
    /// Whether [`Action::Created`](super::Action::Created) came, for a database this device
    /// created; `true` for one it joined.
    pub created: bool,
    /// The admission value, for a database not created yet.
    pub admission: Option<Vec<u8>>,
    /// The partner's batch vector, while the device is still joining.
    pub target: Option<BTreeMap<DeviceId, u64>>,
    /// [`Joining::added_by`](super::Joining::added_by), while the device is still joining.
    pub added_by: Option<Hash>,
    /// [`Joining::added_before`](super::Joining::added_before), while the device is still
    /// joining.
    pub added_before: Option<u64>,
    /// The hashes of the paired devices' `addDevice` entries in the outbox, as the last
    /// [`Action::Outbox`](super::Action::Outbox) gave them.
    pub paired_adds: Vec<Hash>,
    /// The entries of the last [`Action::Outbox`](super::Action::Outbox), parents first.
    pub outbox_entries: Vec<Vec<u8>>,
    /// The grants of the last [`Action::Outbox`](super::Action::Outbox).
    pub outbox_grants: Vec<Vec<u8>>,
    /// The change of devices the app asked for that the relay has not taken yet, from
    /// [`Action::Change`](super::Action::Change).
    pub change: Option<AskedChange>,
    /// Why new keys are needed: from [`Action::NewKeysNeeded`](super::Action::NewKeysNeeded)
    /// until the caller gives them with
    /// [`Connection::replace_keys`](super::Connection::replace_keys) (it is not read while
    /// [`Stored::previous_device`](super::Stored::previous_device) is set). Nothing is sealed
    /// under this device's id meanwhile.
    pub new_keys_needed: Option<NewKeysReason>,
    /// This device's earlier keys, from
    /// [`Action::ForgetPreviousKeys`](super::Action::ForgetPreviousKeys): their fingerprint and
    /// the report sequence when they were replaced.
    pub earlier_keys: Vec<(Fingerprint, u64)>,
    /// The hold on sealing after a refused own epoch entry, from
    /// [`Action::SealingHeld`](super::Action::SealingHeld).
    pub sealing_held: Option<SealingHeld>,
    /// The snapshot this device started from and its content's frontier, in write numbers, from [`Event::SnapshotLoaded`](super::Event::SnapshotLoaded).
    pub started_from: Option<(SnapshotId, BTreeMap<DeviceId, u64>)>,
    /// Whether a batch after the frontier of [`SyncState::started_from`] did not chain to it,
    /// from [`Action::StartedBroken`](super::Action::StartedBroken). Cleared when another
    /// snapshot is loaded.
    pub started_broken: bool,
    /// Whether this device, while joining, began to download a snapshot it chose, from
    /// [`Action::SnapshotTried`](super::Action::SnapshotTried). The caller clears it with
    /// [`SyncState::target`].
    pub snapshot_tried: bool,
    /// What is set aside of each removed device id's work above its cut-off, from
    /// [`Action::RemovedWork`](super::Action::RemovedWork).
    pub removed_work: BTreeMap<DeviceId, RemovedWork>,
    /// Whether this device recovers the database with the recovery words
    /// ([`Connection::find_database`](super::Connection::find_database)) and
    /// [`Action::JoinTarget`](super::Action::JoinTarget) has not come: `true` from
    /// [`RecoveryUpdate::Joining`](super::RecoveryUpdate::Joining), with an empty
    /// [`SyncState::target`].
    pub recovering: bool,
    /// The notices that say what a change of devices did, until the app clears them, from
    /// [`Action::KeepNotices`](super::Action::KeepNotices): [`Notice::RemovalUndone`] and
    /// [`Notice::BatchesLeftOut`]. Any other kind is left out.
    pub notices: Vec<Notice>,
    /// For an own device id, the batch number the relay answered with bytes nobody can have made, or
    /// that another device signed, from [`Action::RelayFaults`](super::Action::RelayFaults).
    pub relay_faults: BTreeMap<DeviceId, RelayFaults>,
    /// When this device last gave batch numbers up, from
    /// [`Action::GaveUpAt`](super::Action::GaveUpAt).
    pub gave_up_at: Vec<u64>,
    /// The hashes of the `removeDevice` entries this device signed itself, under its keys now or
    /// earlier ones, from [`Action::Outbox`](super::Action::Outbox). A copy of its files can sign
    /// others with the same keys. The machine does not read it: it is for starting over
    /// (`spec/sync.md` section 7.11).
    pub own_removals: Vec<Hash>,
    /// The ids left to another copy of the files (`spec/storage.md` section 4.5), each with
    /// [`DatabaseSync::list_number`](super::DatabaseSync::list_number) when this device found it
    /// left, and 0 once it was decided what becomes of the writes under it that no batch holds
    /// ([`DatabaseSync::left_to_decide`](super::DatabaseSync::left_to_decide)). The machine does not read it.
    pub left_ids: BTreeMap<DeviceId, u64>,
}

/// How often the relay said that it holds another batch under an own number, and showed bytes
/// that are none (`spec/sync.md` section 7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayFaults {
    /// The batch number.
    pub number: u64,
    /// How often, up to 3: then this device gave the number up.
    pub times: u64,
}

/// How much of a removed device id's work is set aside above its cut-off
/// (`spec/sync.md` section 6.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovedWork {
    /// The number of the cut-off it is above.
    pub cutoff: u64,
    /// Its transactions' bytes, and 100 more for each.
    pub bytes: u64,
}

/// The keys of the parts in the encoding, in the order of [`SyncState`]'s fields.
mod key {
    pub(super) const CREATED: u64 = 1;
    pub(super) const ADMISSION: u64 = 2;
    pub(super) const TARGET: u64 = 3;
    pub(super) const ADDED_BY: u64 = 4;
    pub(super) const ADDED_BEFORE: u64 = 5;
    pub(super) const PAIRED_ADDS: u64 = 6;
    pub(super) const OUTBOX_ENTRIES: u64 = 7;
    pub(super) const OUTBOX_GRANTS: u64 = 8;
    pub(super) const CHANGE: u64 = 9;
    pub(super) const NEW_KEYS_NEEDED: u64 = 10;
    pub(super) const EARLIER_KEYS: u64 = 11;
    pub(super) const SEALING_HELD: u64 = 12;
    pub(super) const STARTED_FROM: u64 = 13;
    pub(super) const NOT_USED: u64 = 14;
    pub(super) const STARTED_BROKEN: u64 = 15;
    pub(super) const SNAPSHOT_TRIED: u64 = 16;
    pub(super) const REMOVED_WORK: u64 = 17;
    pub(super) const RECOVERING: u64 = 18;
    pub(super) const NOTICES: u64 = 19;
    pub(super) const RELAY_FAULTS: u64 = 20;
    pub(super) const GAVE_UP_AT: u64 = 21;
    pub(super) const OWN_REMOVALS: u64 = 22;
    pub(super) const LEFT_IDS: u64 = 23;
}

impl SyncState {
    /// The deterministic CBOR map of `spec/storage.md` section 15.1: each part under its key,
    /// and a part at its default (`false`, none, empty) left out, so that a state has one
    /// encoding.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut parts: Vec<(u64, Item)> = Vec::new();
        let mut put = |key: u64, item: Option<Item>| {
            if let Some(item) = item {
                parts.push((key, item));
            }
        };
        put(key::CREATED, self.created.then_some(Item::Bool(true)));
        put(key::ADMISSION, self.admission.clone().map(Item::Bytes));
        put(key::TARGET, self.target.as_ref().map(vector));
        put(key::ADDED_BY, self.added_by.map(|hash| bytes(&hash)));
        put(key::ADDED_BEFORE, self.added_before.map(Item::Unsigned));
        put(
            key::PAIRED_ADDS,
            list(&self.paired_adds, |hash| bytes(hash)),
        );
        put(
            key::OUTBOX_ENTRIES,
            list(&self.outbox_entries, |b| bytes(b)),
        );
        put(key::OUTBOX_GRANTS, list(&self.outbox_grants, |b| bytes(b)));
        put(key::CHANGE, self.change.as_ref().map(AskedChange::item));
        put(
            key::NEW_KEYS_NEEDED,
            self.new_keys_needed
                .map(|reason| Item::Unsigned(reason_code(reason))),
        );
        put(
            key::EARLIER_KEYS,
            list(&self.earlier_keys, |(fingerprint, sequence)| {
                Item::Array(vec![bytes(fingerprint), Item::Unsigned(*sequence)])
            }),
        );
        put(
            key::SEALING_HELD,
            self.sealing_held.as_ref().map(|held| {
                Item::Array(vec![
                    Item::Array(held.entries.iter().map(|hash| bytes(hash)).collect()),
                    Item::Array(held.devices.iter().map(|f| bytes(f)).collect()),
                    Item::Bool(held.rotation),
                    Item::Unsigned(held.error.code()),
                ])
            }),
        );
        put(
            key::STARTED_FROM,
            self.started_from
                .as_ref()
                .map(|(id, held)| Item::Array(vec![bytes(id), vector(held)])),
        );
        put(
            key::STARTED_BROKEN,
            self.started_broken.then_some(Item::Bool(true)),
        );
        put(
            key::SNAPSHOT_TRIED,
            self.snapshot_tried.then_some(Item::Bool(true)),
        );
        let removed_work = self.removed_work.iter().map(|(id, work)| {
            let work = vec![Item::Unsigned(work.cutoff), Item::Unsigned(work.bytes)];
            (bytes(id), Item::Array(work))
        });
        put(
            key::REMOVED_WORK,
            (!self.removed_work.is_empty()).then(|| Item::Map(removed_work.collect())),
        );
        put(key::RECOVERING, self.recovering.then_some(Item::Bool(true)));
        let notices: Vec<Item> = self.notices.iter().filter_map(notice_item).collect();
        put(
            key::NOTICES,
            (!notices.is_empty()).then_some(Item::Array(notices)),
        );
        let faults = self.relay_faults.iter().map(|(id, faults)| {
            let faults = vec![Item::Unsigned(faults.number), Item::Unsigned(faults.times)];
            (bytes(id), Item::Array(faults))
        });
        put(
            key::RELAY_FAULTS,
            (!self.relay_faults.is_empty()).then(|| Item::Map(faults.collect())),
        );
        let times = self.gave_up_at.iter().map(|at| Item::Unsigned(*at));
        put(
            key::GAVE_UP_AT,
            (!self.gave_up_at.is_empty()).then(|| Item::Array(times.collect())),
        );
        put(
            key::OWN_REMOVALS,
            list(&self.own_removals, |hash| bytes(hash)),
        );
        put(
            key::LEFT_IDS,
            (!self.left_ids.is_empty()).then(|| vector(&self.left_ids)),
        );
        Item::Map(
            parts
                .into_iter()
                .map(|(key, item)| (Item::Unsigned(key), item))
                .collect(),
        )
        .encode()
    }

    /// Reads a state [`SyncState::encode`] wrote.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] for any other bytes: not deterministic CBOR, a key this version
    /// does not know, a part of the wrong kind, or a part written at its default.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let Ok(Item::Map(pairs)) = Item::decode(bytes) else {
            return Err(Error::Malformed);
        };
        let mut state = Self::default();
        for (key, item) in pairs {
            let Item::Unsigned(key) = key else {
                return Err(Error::Malformed);
            };
            match key {
                key::CREATED => state.created = only_true(item)?,
                key::ADMISSION => state.admission = Some(read_bytes(item)?),
                key::TARGET => state.target = Some(read_vector(item)?),
                key::ADDED_BY => state.added_by = Some(fixed(item)?),
                key::ADDED_BEFORE => state.added_before = Some(unsigned(item)?),
                key::PAIRED_ADDS => state.paired_adds = some_of(item, fixed)?,
                key::OUTBOX_ENTRIES => state.outbox_entries = some_of(item, read_bytes)?,
                key::OUTBOX_GRANTS => state.outbox_grants = some_of(item, read_bytes)?,
                key::CHANGE => state.change = Some(AskedChange::read(item)?),
                key::NEW_KEYS_NEEDED => {
                    state.new_keys_needed = Some(reason_of(unsigned(item)?)?);
                }
                key::EARLIER_KEYS => {
                    state.earlier_keys = some_of(item, |pair| {
                        let [fingerprint, sequence] = array_of(pair)?;
                        Ok((fixed(fingerprint)?, unsigned(sequence)?))
                    })?;
                }
                key::SEALING_HELD => {
                    let [entries, devices, rotation, error] = array_of(item)?;
                    state.sealing_held = Some(SealingHeld {
                        entries: all_of(entries, fixed)?,
                        devices: all_of(devices, fixed)?,
                        rotation: boolean(rotation)?,
                        error: ErrorCode::from_code(unsigned(error)?).ok_or(Error::Malformed)?,
                    });
                }
                key::STARTED_FROM => {
                    let [id, held] = array_of(item)?;
                    state.started_from = Some((fixed(id)?, read_vector(held)?));
                }
                key::STARTED_BROKEN => state.started_broken = only_true(item)?,
                key::SNAPSHOT_TRIED => state.snapshot_tried = only_true(item)?,
                // Written before the first release only, and used by nothing now.
                key::NOT_USED => {}
                key::REMOVED_WORK => {
                    for (id, cutoff, bytes) in pairs_by_id(item)? {
                        let work = RemovedWork { cutoff, bytes };
                        state.removed_work.insert(id, work);
                    }
                }
                key::RECOVERING => state.recovering = only_true(item)?,
                key::NOTICES => state.notices = some_of(item, read_notice)?,
                key::RELAY_FAULTS => {
                    for (id, number, times) in pairs_by_id(item)? {
                        let faults = RelayFaults { number, times };
                        state.relay_faults.insert(id, faults);
                    }
                }
                key::GAVE_UP_AT => state.gave_up_at = some_of(item, unsigned)?,
                key::OWN_REMOVALS => state.own_removals = some_of(item, fixed)?,
                key::LEFT_IDS => {
                    state.left_ids = read_vector(item)?;
                    if state.left_ids.is_empty() {
                        return Err(Error::Malformed);
                    }
                }
                _ => return Err(Error::Malformed),
            }
        }
        Ok(state)
    }
}

/// A map that is not empty of two numbers for each device id.
fn pairs_by_id(item: Item) -> Result<Vec<(DeviceId, u64, u64)>, Error> {
    let Item::Map(pairs) = item else {
        return Err(Error::Malformed);
    };
    if pairs.is_empty() {
        return Err(Error::Malformed);
    }
    let read = |(id, numbers)| {
        let [first, second] = array_of(numbers)?;
        Ok((fixed(id)?, unsigned(first)?, unsigned(second)?))
    };
    pairs.into_iter().map(read).collect()
}

/// `[1, device, batches]` for batches left out, `[2, device, by]` for a removal undone; none for a
/// notice that is not kept.
fn notice_item(notice: &Notice) -> Option<Item> {
    let parts = match notice {
        Notice::BatchesLeftOut { device, batches } => {
            vec![Item::Unsigned(1), bytes(device), Item::Unsigned(*batches)]
        }
        Notice::RemovalUndone { device, by } => vec![Item::Unsigned(2), bytes(device), bytes(by)],
        _ => return None,
    };
    Some(Item::Array(parts))
}

fn read_notice(item: Item) -> Result<Notice, Error> {
    let [kind, device, what] = array_of(item)?;
    let device = fixed(device)?;
    Ok(match unsigned(kind)? {
        1 => Notice::BatchesLeftOut {
            device,
            batches: unsigned(what)?,
        },
        2 => Notice::RemovalUndone {
            device,
            by: fixed(what)?,
        },
        _ => return Err(Error::Malformed),
    })
}

/// The number of a reason for new keys in the encoding.
fn reason_code(reason: NewKeysReason) -> u64 {
    match reason {
        NewKeysReason::Refused => 1,
        NewKeysReason::BatchConflict => 2,
        NewKeysReason::Equivocation => 3,
        NewKeysReason::KeysRefused => 4,
        // 5 is not written any more.
        NewKeysReason::IdNotOwned => 6,
    }
}

fn reason_of(code: u64) -> Result<NewKeysReason, Error> {
    Ok(match code {
        1 => NewKeysReason::Refused,
        2 => NewKeysReason::BatchConflict,
        3 => NewKeysReason::Equivocation,
        4 => NewKeysReason::KeysRefused,
        // 5 was written before the first release only: new keys are needed all the same.
        5 | 6 => NewKeysReason::IdNotOwned,
        _ => return Err(Error::Malformed),
    })
}

fn bytes(bytes: &[u8]) -> Item {
    Item::Bytes(bytes.to_vec())
}

fn vector(held: &BTreeMap<DeviceId, u64>) -> Item {
    Item::Map(
        held.iter()
            .map(|(id, n)| (bytes(id), Item::Unsigned(*n)))
            .collect(),
    )
}

/// A list's array, or none when the list is empty (its default).
fn list<T>(items: &[T], item: impl Fn(&T) -> Item) -> Option<Item> {
    (!items.is_empty()).then(|| Item::Array(items.iter().map(item).collect()))
}

#[allow(clippy::needless_pass_by_value)] // read like the other parts, by value
fn unsigned(item: Item) -> Result<u64, Error> {
    match item {
        Item::Unsigned(n) => Ok(n),
        _ => Err(Error::Malformed),
    }
}

#[allow(clippy::needless_pass_by_value)] // read like the other parts, by value
fn boolean(item: Item) -> Result<bool, Error> {
    match item {
        Item::Bool(b) => Ok(b),
        _ => Err(Error::Malformed),
    }
}

/// `true`: `false` is the default, never written.
#[allow(clippy::needless_pass_by_value)] // read like the other parts, by value
fn only_true(item: Item) -> Result<bool, Error> {
    match item {
        Item::Bool(true) => Ok(true),
        _ => Err(Error::Malformed),
    }
}

fn read_bytes(item: Item) -> Result<Vec<u8>, Error> {
    match item {
        Item::Bytes(b) => Ok(b),
        _ => Err(Error::Malformed),
    }
}

fn fixed<const N: usize>(item: Item) -> Result<[u8; N], Error> {
    read_bytes(item)?.try_into().map_err(|_| Error::Malformed)
}

fn array_of<const N: usize>(item: Item) -> Result<[Item; N], Error> {
    match item {
        Item::Array(items) => items.try_into().map_err(|_| Error::Malformed),
        _ => Err(Error::Malformed),
    }
}

fn all_of<T>(item: Item, read: impl Fn(Item) -> Result<T, Error>) -> Result<Vec<T>, Error> {
    match item {
        Item::Array(items) => items.into_iter().map(read).collect(),
        _ => Err(Error::Malformed),
    }
}

/// A list written only when it is not empty.
fn some_of<T>(item: Item, read: impl Fn(Item) -> Result<T, Error>) -> Result<Vec<T>, Error> {
    let items = all_of(item, read)?;
    if items.is_empty() {
        return Err(Error::Malformed);
    }
    Ok(items)
}

fn read_vector(item: Item) -> Result<BTreeMap<DeviceId, u64>, Error> {
    let Item::Map(pairs) = item else {
        return Err(Error::Malformed);
    };
    pairs
        .into_iter()
        .map(|(id, n)| Ok((fixed(id)?, unsigned(n)?)))
        .collect()
}

#[cfg(test)]
mod tests;
