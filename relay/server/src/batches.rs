//! Batches on the relay (`spec/sync.md` sections 5.2 and 10.2): `putBatches` with the results
//! of 10.2 in their order, `fetchBatches`, and the `heads` of a database.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_sync::batch::Header;
use cairndb_sync::device_list::{DeviceId, State, SyncId};
use cairndb_sync::protocol::{Body, DatabaseHeads, ErrorCode, Outcome, Value};
use cairndb_sync::snapshot::SnapshotHeader;

use crate::access::Access;
use crate::database::{outcome, stored};
use crate::relay::{Answer, ConnectionId, Refusal, Relay, internal, sha256};
use crate::store::RelayStore;

/// Batches read from the store at a time while filling a `batches` reply.
const PAGE: usize = 16;

/// What 10.2 reads of the device list: the device ids of the devices known in it, the cut-off
/// of each removed device's id, and the highest epoch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ListFacts {
    pub(crate) known: BTreeSet<DeviceId>,
    pub(crate) cutoffs: BTreeMap<DeviceId, u64>,
    pub(crate) highest_epoch: u32,
}

impl ListFacts {
    pub(crate) fn of(state: &State) -> Self {
        Self {
            known: state
                .known_device_ids()
                .values()
                .flatten()
                .copied()
                .collect(),
            cutoffs: state
                .cutoffs()
                .iter()
                .map(|(id, cutoff)| (*id, cutoff.number))
                .collect(),
            highest_epoch: state.highest_epoch(),
        }
    }
}

/// What 10.2 reads of the store for one batch: the bytes held at its number, the highest
/// number stored or deleted for its device id, and whether the quota has room for it.
pub(crate) struct Held<'a> {
    pub(crate) at_number: Option<&'a [u8]>,
    pub(crate) highest: u64,
    pub(crate) quota_left: Option<u64>,
}

/// The result of 10.2 for one batch, the first that applies, or `None` when it is to be
/// stored.
pub(crate) fn check_batch(
    batch: &[u8],
    header: Option<Header>,
    sync_id: &SyncId,
    max_bytes: usize,
    list: &ListFacts,
    held: &Held<'_>,
) -> Option<Outcome> {
    let Some(header) = header.filter(|h| h.sync_id == *sync_id) else {
        return Some(outcome(ErrorCode::Malformed.into()));
    };
    if batch.len() > max_bytes {
        let limit = Value::Uint(max_bytes as u64);
        return Some(outcome(Refusal::with(ErrorCode::TooLarge, limit)));
    }
    if !list.known.contains(&header.device_id) {
        return Some(outcome(ErrorCode::UnknownDevice.into()));
    }
    if let Some(&cutoff) = list.cutoffs.get(&header.device_id)
        && header.number > cutoff
    {
        let cutoff = Value::Uint(cutoff);
        return Some(outcome(Refusal::with(ErrorCode::BeyondCutoff, cutoff)));
    }
    if let Some(at_number) = held.at_number {
        if at_number == batch {
            return Some(stored(true));
        }
        let hash = Value::Bytes(sha256(at_number).to_vec());
        return Some(outcome(Refusal::with(ErrorCode::Conflict, hash)));
    }
    if header.number != held.highest + 1 {
        let expected = Value::Uint(held.highest + 1);
        return Some(outcome(Refusal::with(ErrorCode::Gap, expected)));
    }
    if header.epoch > list.highest_epoch {
        let highest = Value::Uint(u64::from(list.highest_epoch));
        return Some(outcome(Refusal::with(ErrorCode::UnknownEpoch, highest)));
    }
    if held
        .quota_left
        .is_some_and(|left| (batch.len() as u64) > left)
    {
        return Some(outcome(ErrorCode::QuotaExceeded.into()));
    }
    None
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `putBatches` (10.2), from a current device: each batch's result in order.
    pub(crate) fn put_batches(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        batches: &[Vec<u8>],
        now: u64,
    ) -> Answer {
        match self.try_put_batches(connection, sync_id, batches, now) {
            Ok((results, changed)) => Answer {
                changed: changed.then_some(sync_id),
                ..Answer::reply(Ok(Body::Results { results }))
            },
            Err(refusal) => Answer::reply(Err(refusal)),
        }
    }

    fn try_put_batches(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        batches: &[Vec<u8>],
        now: u64,
    ) -> Result<(Vec<Outcome>, bool), Refusal> {
        let facts = ListFacts::of(self.database(&sync_id)?.list.state());
        let session = self.session(connection, &sync_id, false)?;
        let mut highest = self.store.batch_heads(&sync_id).map_err(internal)?;
        for (id, gone) in self.store.deleted(&sync_id).map_err(internal)? {
            let head = highest.entry(id).or_default();
            *head = (*head).max(gone);
        }
        let mut used = self.store.used(&sync_id).map_err(internal)?;
        let mut made_room = false;
        let mut results = Vec::new();
        let mut changed = false;
        // By device id, the first number this request met other bytes at: what follows there chains
        // on a batch that the relay does not hold.
        let mut conflicts: BTreeMap<DeviceId, u64> = BTreeMap::new();
        for batch in batches {
            let header = Header::read(batch).ok();
            let at_number = match header {
                Some(h) => self
                    .store
                    .batch(&sync_id, &h.device_id, h.number)
                    .map_err(internal)?,
                None => None,
            };
            let quota = self.settings.quota_bytes;
            let mut held = Held {
                at_number: at_number.as_deref(),
                highest: header.map_or(0, |h| highest.get(&h.device_id).copied().unwrap_or(0)),
                quota_left: quota.map(|q| q.saturating_sub(used)),
            };
            let max = self.settings.max_batch_bytes;
            let mut refusal = check_batch(batch, header, &sync_id, max, &facts, &held);
            let is_full = |r: &Outcome| r.code == ErrorCode::QuotaExceeded.code();
            if let Some(quota) =
                quota.filter(|_| !made_room && refusal.as_ref().is_some_and(is_full))
            {
                made_room = true;
                used = self.make_room_for(&sync_id, batch.len() as u64, quota)?;
                held.quota_left = Some(quota.saturating_sub(used));
                refusal = check_batch(batch, header, &sync_id, max, &facts, &held);
            }
            if let Some(result) = refusal {
                if let Some(h) = header.filter(|_| result.code == ErrorCode::Conflict.code()) {
                    let first = conflicts.entry(h.device_id).or_insert(h.number);
                    *first = (*first).min(h.number);
                }
                results.push(result);
                continue;
            }
            let conflict = header.and_then(|h| conflicts.get(&h.device_id));
            if let Some(&first) = conflict {
                results.push(outcome(Refusal::with(ErrorCode::Gap, Value::Uint(first))));
                continue;
            }
            let (per_second, burst) = (self.settings.batches_per_second, self.settings.batch_burst);
            if let Err(wait) = self.limits.batch(session.signer, per_second, burst, now) {
                results.push(outcome(Refusal::with(
                    ErrorCode::RateLimited,
                    Value::Uint(wait),
                )));
                continue;
            }
            let h = header.expect("checked by check_batch");
            self.store
                .put_batch(&sync_id, &h.device_id, h.number, batch)
                .map_err(internal)?;
            highest.insert(h.device_id, h.number);
            used += batch.len() as u64;
            changed = true;
            results.push(stored(false));
        }
        Ok((results, changed))
    }

    /// `fetchBatches` (5.2): for each device id in byte order, the batches above `since`, the
    /// lowest first, until the next would pass `max_bytes` (at least one); `snapshotRequired`
    /// when `since` is below a number deleted (8.4).
    pub(crate) fn fetch_batches(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        since: &BTreeMap<DeviceId, u64>,
        max_bytes: u64,
    ) -> Result<Body, Refusal> {
        self.database(&sync_id)?;
        self.session(connection, &sync_id, true)?;
        let deleted = self.deleted_below_cutoffs(&sync_id)?;
        if deleted
            .iter()
            .any(|(id, gone)| since.get(id).copied().unwrap_or(0) < *gone)
        {
            // Else the last one, for a device that recovers when no other could make one (8.4).
            let last = self.snapshot_to_start_from(&sync_id)?;
            let last = last.and_then(|header| SnapshotHeader::decode(&header).ok());
            let value = last.map_or(Value::Null, |header| {
                Value::Bytes(header.body().snapshot_id.to_vec())
            });
            return Err(Refusal::with(ErrorCode::SnapshotRequired, value));
        }
        let max = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let heads = self.store.batch_heads(&sync_id).map_err(internal)?;
        let mut batches = Vec::new();
        let mut size = 0;
        for (id, head) in heads {
            let mut next = since.get(&id).copied().unwrap_or(0).saturating_add(1);
            while next <= head {
                let page = self
                    .store
                    .batches_from(&sync_id, &id, next, (PAGE, max.saturating_sub(size)))
                    .map_err(internal)?;
                if page.is_empty() {
                    break;
                }
                for batch in page {
                    if !batches.is_empty() && size + batch.len() > max {
                        return Ok(Body::Batches {
                            sync_id,
                            batches,
                            more: true,
                        });
                    }
                    size += batch.len();
                    next = Header::read(&batch).map_or(u64::MAX, |h| h.number + 1);
                    batches.push(batch);
                }
            }
        }
        Ok(Body::Batches {
            sync_id,
            batches,
            more: false,
        })
    }

    /// The highest batch number deleted per device id, as far as anyone still needs it: for a
    /// removed device's id no more than its cut-off, since no device takes in what is above
    /// (8.4).
    pub(crate) fn deleted_below_cutoffs(
        &mut self,
        sync_id: &SyncId,
    ) -> Result<BTreeMap<DeviceId, u64>, Refusal> {
        let mut deleted = self.store.deleted(sync_id).map_err(internal)?;
        for (id, (cutoff, _)) in self.database(sync_id)?.cutoffs() {
            if let Some(gone) = deleted.get_mut(id) {
                *gone = (*gone).min(*cutoff);
            }
        }
        Ok(deleted)
    }

    /// `getHeads` (5.2), for databases opened on this connection by a device.
    pub(crate) fn get_heads(
        &mut self,
        connection: ConnectionId,
        sync_ids: &[SyncId],
    ) -> Result<Body, Refusal> {
        // Each id once, and only ids opened on this connection: any other is answered as one
        // with no session, before the database is read.
        let sync_ids: BTreeSet<SyncId> = sync_ids.iter().copied().collect();
        let mut databases = Vec::new();
        for sync_id in &sync_ids {
            self.opened(connection, sync_id)?;
            self.database(sync_id)?;
            self.session(connection, sync_id, false)?;
            databases.push(self.heads(sync_id)?);
        }
        Ok(Body::Heads { databases })
    }

    /// What the relay holds of a database, as `heads` carries it: per device id, the highest
    /// batch number stored or deleted, so that devices do not send again what a snapshot
    /// covers.
    pub(crate) fn heads(&mut self, sync_id: &SyncId) -> Result<DatabaseHeads, Refusal> {
        let entry_heads = self.database(sync_id)?.heads();
        let mut batch_heads = self.store.batch_heads(sync_id).map_err(internal)?;
        for (id, gone) in self.store.deleted(sync_id).map_err(internal)? {
            let head = batch_heads.entry(id).or_default();
            *head = (*head).max(gone);
        }
        Ok(DatabaseHeads {
            sync_id: *sync_id,
            batch_heads,
            entry_heads,
            reports: self.store.report_count(sync_id).map_err(internal)?,
            snapshot: self.snapshot_id(sync_id)?,
        })
    }

    /// The current snapshot's id.
    pub(crate) fn snapshot_id(&self, sync_id: &SyncId) -> Result<Option<[u8; 16]>, Refusal> {
        let header = self.store.snapshot(sync_id).map_err(internal)?;
        Ok(header
            .and_then(|h| SnapshotHeader::decode(&h).ok())
            .map(|h| h.body().snapshot_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value as Json;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn id(text: &str) -> DeviceId {
        hex(text).try_into().unwrap()
    }

    /// `relay-001` (`spec/vectors/sync/README.md`, kind `relayBatches`): each batch given to
    /// `putBatches` in order, from an empty store, gets the result the vector expects.
    #[test]
    fn relay_001() {
        let vector: Json =
            serde_json::from_str(include_str!("../../../spec/vectors/sync/relay-001.json"))
                .unwrap();
        let sync_id: SyncId = hex(vector["syncId"].as_str().unwrap()).try_into().unwrap();
        let list = &vector["list"];
        let mut facts = ListFacts {
            highest_epoch: u32::try_from(list["highestEpoch"].as_u64().unwrap()).unwrap(),
            ..ListFacts::default()
        };
        for device in list["deviceIds"].as_object().unwrap().values() {
            let device_id = id(device["id"].as_str().unwrap());
            facts.known.insert(device_id);
            if let Some(cutoff) = device["cutoff"].as_u64() {
                facts.cutoffs.insert(device_id, cutoff);
            }
        }
        let max = usize::try_from(vector["limits"]["batch"].as_u64().unwrap()).unwrap();
        let mut store: BTreeMap<(DeviceId, u64), Vec<u8>> = BTreeMap::new();
        for step in vector["steps"].as_array().unwrap() {
            let batch = hex(step["batch"].as_str().unwrap());
            let header = Header::read(&batch).ok();
            let at_number = header.and_then(|h| store.get(&(h.device_id, h.number)));
            let highest = header.map_or(0, |h| {
                store
                    .keys()
                    .filter(|(d, _)| *d == h.device_id)
                    .map(|(_, n)| *n)
                    .max()
                    .unwrap_or(0)
            });
            let held = Held {
                at_number: at_number.map(Vec::as_slice),
                highest,
                quota_left: None,
            };
            let result = check_batch(&batch, header, &sync_id, max, &facts, &held);
            let result = result.unwrap_or_else(|| {
                let h = header.unwrap();
                store.insert((h.device_id, h.number), batch.clone());
                stored(false)
            });
            let expect = &step["expect"];
            let value = match &expect["value"] {
                Json::Null => Value::Null,
                Json::String(bytes) => Value::Bytes(hex(bytes)),
                number => Value::Uint(number.as_u64().unwrap()),
            };
            let expected = Outcome {
                code: expect["code"].as_u64().unwrap(),
                value,
            };
            assert_eq!(result, expected, "{}", step["why"]);
        }
    }
}
