//! What sync keeps in the database file (`spec/storage.md` section 15.1), through the core's
//! sync record: the rows each action writes, and the machine's [`Stored`] read back from them.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_core::{Database, Error, ErrorKind, Result, SyncChange, SyncMeta, SyncRecord};
use cairndb_sync::batch::{Link, OwnChain};
use cairndb_sync::device_list::{DeviceId, DeviceList, Fingerprint, SyncId, device_id};
use cairndb_sync::protocol::{Stored, SyncState, Unacknowledged};

use super::keys;
use crate::encryption::KeyStore;

/// What the host reads back of a database that synced before.
pub(super) struct Resumed {
    /// What the machine resumes from.
    pub stored: Stored,
    /// The relay's origin.
    pub origin: String,
    /// The last chain of each own device id.
    pub chains: BTreeMap<DeviceId, OwnChain>,
}

/// Reads back what sync kept in `db`, with the device's keys from `store`. `None` when the
/// database has never synced.
pub(super) fn resume(db: &Database, store: &dyn KeyStore) -> Result<Option<Resumed>> {
    let record = db.read_sync()?;
    let Some(sync_id) = record.meta(SyncMeta::SyncId) else {
        return Ok(None);
    };
    let sync_id: SyncId = fixed(sync_id)?;
    let identity: Fingerprint = fixed(required(&record, SyncMeta::Identity)?)?;
    let origin = String::from_utf8(required(&record, SyncMeta::Target)?.to_vec())
        .map_err(|_| storage("the sync target is not text"))?;
    let device = keys::load(store, &fixed(required(&record, SyncMeta::Keys)?)?)?;
    let previous_device = match record.meta(SyncMeta::PreviousKeys) {
        Some(fingerprint) => Some(keys::load(store, &fixed(fingerprint)?)?),
        None => None,
    };
    let state = state(&record)?;
    let report_sequence = match record.meta(SyncMeta::ReportSequence) {
        Some(bytes) => u64::from_be_bytes(fixed(bytes)?),
        None => 0,
    }
    // A restored file may hold an older sequence than the reports it sent (8.1).
    .max(db.recorded_report_sequence(&sync_id)?);
    let device_ids = bound_ids(
        db,
        &record,
        &sync_id,
        identity,
        &device,
        previous_device.as_ref(),
    )?;
    let mut batches = Vec::new();
    let mut chains: BTreeMap<DeviceId, OwnChain> = BTreeMap::new();
    let mut own_chains = Vec::new();
    let own = db.own_device_ids()?;
    let held = db.version_vector()?;
    for batch in &record.batches {
        // Another copy's batch, stored just before the app ended: the core lacks its transactions,
        // so it is fetched again as any other device's.
        let is_to_come = held.get(&batch.device).copied().unwrap_or(0) < batch.last
            && !batch.quarantined
            && !db.made_batch(&batch.device, batch.number)?;
        if own.contains(&batch.device) && !is_to_come {
            let chain = OwnChain {
                device_id: batch.device,
                number: batch.number,
                hash: batch.hash,
                last_write: batch.last,
            };
            own_chains.push(chain);
            chains.insert(batch.device, chain);
        } else {
            let link = Link {
                hash: batch.hash,
                previous: batch.previous,
                first_write: batch.first,
                last_write: batch.last,
                quarantined: batch.quarantined,
            };
            batches.push((batch.device, batch.number, link));
        }
    }
    let unacknowledged = record
        .sent
        .iter()
        .map(|sent| Unacknowledged {
            object: sent.sealed.clone(),
            transactions: usize::try_from(sent.transactions).unwrap_or(usize::MAX),
            before: record
                .batches
                .iter()
                .find(|b| b.device == sent.device && b.number == sent.number)
                .map(|b| (b.previous, b.first.saturating_sub(1))),
            sent: sent.may_be_stored,
        })
        .collect();
    let stored = Stored {
        sync_id,
        identity,
        device,
        device_ids,
        entries: record.entries.clone(),
        grants: record.grants.clone(),
        batches,
        version_vector: held,
        chains: own_chains,
        unacknowledged,
        state,
        report_sequence,
        reports: record.reports.clone(),
        previous_device,
        excluded: others_excluded(db, &own)?,
        snapshots: record.snapshots.clone(),
    };
    Ok(Some(Resumed {
        stored,
        origin,
        chains,
    }))
}

/// The ids the core excludes writes of, without this device's `own` ([`Stored::excluded`]).
fn others_excluded(db: &Database, own: &[DeviceId]) -> Result<BTreeSet<DeviceId>> {
    let mut excluded = db.excluded_ids()?;
    excluded.retain(|id| !own.contains(id));
    Ok(excluded)
}

/// This device's own ids that its keys own: those the device list binds to its keys (or its
/// old keys, while a change waits), the ids its own batches are under, and the ids its keys
/// derive. An id the core took that no keys own (after a copy, or a cut-off that
/// set this device's writes aside) is left out: the machine never seals under it, and the host
/// makes new keys.
fn bound_ids(
    db: &Database,
    record: &SyncRecord,
    sync_id: &SyncId,
    identity: Fingerprint,
    device: &cairndb_crypto::PrivateKeys,
    previous: Option<&cairndb_crypto::PrivateKeys>,
) -> Result<Vec<DeviceId>> {
    let mut list = DeviceList::new(*sync_id, identity);
    for entry in &record.entries {
        // The machine checks them again when it resumes; one that does not go in binds nothing.
        let _ = list.receive(entry);
    }
    let fingerprints: Vec<Fingerprint> = std::iter::once(device)
        .chain(previous)
        .map(|keys| keys.public_keys().fingerprint())
        .collect();
    let known = list.state().known_device_ids();
    let ids: Vec<DeviceId> = db
        .own_device_ids()?
        .into_iter()
        .filter(|id| {
            fingerprints.iter().any(|fingerprint| {
                *id == device_id(sync_id, fingerprint)
                    || known.get(fingerprint).is_some_and(|ids| ids.contains(id))
            }) || record.batches.iter().any(|batch| batch.device == *id)
                || record.sent.iter().any(|sent| sent.device == *id)
        })
        .collect();
    // None when the core writes under an id no keys own and the device sealed under none
    // (a copy, before it has its own keys): the machine seals nothing, and the host makes
    // new keys.
    Ok(ids)
}

/// What a database that joins one keeps first.
pub(super) struct Start<'a> {
    pub sync_id: &'a SyncId,
    pub identity: &'a Fingerprint,
    pub origin: &'a str,
    /// The device keys' fingerprint.
    pub keys: &'a Fingerprint,
    pub state: &'a SyncState,
    /// The id the device takes: the one its keys derive.
    pub device_id: DeviceId,
}

/// Writes the first rows of a database that joins one, in one SQLite transaction: its sync id,
/// identity, target and keys' fingerprint, its state, and the id it takes. The keys are no longer
/// pending.
pub(super) fn start(db: &mut Database, start: &Start<'_>) -> Result<()> {
    let state = start.state.encode();
    let changes = [
        SyncChange::Meta(SyncMeta::SyncId, Some(start.sync_id)),
        SyncChange::Meta(SyncMeta::Identity, Some(start.identity)),
        SyncChange::Meta(SyncMeta::Target, Some(start.origin.as_bytes())),
        SyncChange::Meta(SyncMeta::Keys, Some(start.keys)),
        SyncChange::Meta(SyncMeta::State, Some(&state)),
        SyncChange::Meta(SyncMeta::PendingKeys, None),
        SyncChange::TakeDeviceId {
            id: start.device_id,
            from: &[],
            offset: 0,
        },
    ];
    db.write_sync(&changes)
}

/// The state kept; the default without one.
pub(super) fn state(record: &SyncRecord) -> Result<SyncState> {
    record
        .meta(SyncMeta::State)
        .map_or_else(|| Ok(SyncState::default()), SyncState::decode)
        .map_err(|_| storage("the sync state does not read"))
}

/// The fingerprint of this device's keys.
pub(super) fn own_keys(record: &SyncRecord) -> Result<Fingerprint> {
    fixed(required(record, SyncMeta::Keys)?)
}

/// Writes `state` in place of the one kept.
pub(super) fn keep_state(db: &mut Database, state: &SyncState) -> Result<()> {
    let state = state.encode();
    db.write_sync(&[SyncChange::Meta(SyncMeta::State, Some(&state))])
}

/// The keys the device list `record` holds shows current, as this file knows it; none when
/// the database does not sync.
pub(super) fn current_keys(record: &SyncRecord) -> Result<BTreeSet<Fingerprint>> {
    Ok(device_list(record)?.map_or_else(BTreeSet::new, |(_, list)| list.state().current().clone()))
}

/// The database's sync id and device list, as this file knows it; none when the database does
/// not sync.
pub(super) fn device_list(record: &SyncRecord) -> Result<Option<(SyncId, DeviceList)>> {
    let Some(sync_id) = record.meta(SyncMeta::SyncId) else {
        return Ok(None);
    };
    let sync_id = fixed(sync_id)?;
    let identity: Fingerprint = fixed(required(record, SyncMeta::Identity)?)?;
    let mut list = DeviceList::new(sync_id, identity);
    for entry in &record.entries {
        // One that does not go in says nothing.
        let _ = list.receive(entry);
    }
    Ok(Some((sync_id, list)))
}

fn required(record: &SyncRecord, name: SyncMeta) -> Result<&[u8]> {
    record
        .meta(name)
        .ok_or_else(|| storage("a synced database lacks a row of its sync state"))
}

fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| storage("a row of the sync state has the wrong length"))
}

pub(super) fn storage(message: &str) -> Error {
    Error::new(ErrorKind::Storage, message)
}
