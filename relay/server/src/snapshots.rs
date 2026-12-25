//! Snapshots on the relay (`spec/sync.md` section 8.4): `putSnapshot` with the relay's checks,
//! and `fetchSnapshot`.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_sync::device_list::{Cutoff, DeviceId, Hash, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, Value};
use cairndb_sync::snapshot::{HeaderBody, MAX_SNAPSHOT_HEADER_BYTES, SnapshotHeader};

use crate::access::Access;
use crate::relay::{Answer, ConnectionId, Refusal, Relay, internal};
use crate::settings::MAX_KEPT_SNAPSHOTS;
use crate::store::{RelayStore, StoredSnapshot};

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `putSnapshot` (8.4): the header's form, its signer current and its signature, its
    /// `heads` held and with every removal behind them, no frontier
    /// number above a cut-off, `previous` the current snapshot, no frontier number below
    /// the current snapshot's, below what the relay deleted or above what it had, its blob
    /// stored, and the quota; then it is current, and the oldest replaced header goes if the
    /// relay keeps as many as it may.
    pub(crate) fn put_snapshot(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        header: &[u8],
        now: u64,
    ) -> Answer {
        match self.try_put_snapshot(connection, sync_id, header, now) {
            Ok(()) => Answer {
                changed: Some(sync_id),
                ..Answer::reply(Ok(Body::Ok))
            },
            Err(refusal) => Answer::reply(Err(refusal)),
        }
    }

    fn try_put_snapshot(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        bytes: &[u8],
        now: u64,
    ) -> Result<(), Refusal> {
        self.opened(connection, &sync_id)?;
        self.database(&sync_id)?;
        self.session(connection, &sync_id, false)?;
        if bytes.len() > MAX_SNAPSHOT_HEADER_BYTES {
            let limit = Value::Uint(MAX_SNAPSHOT_HEADER_BYTES as u64);
            return Err(Refusal::with(ErrorCode::TooLarge, limit));
        }
        let header = SnapshotHeader::decode(bytes).map_err(|e| match e {
            cairndb_sync::Error::UnsupportedSuite => Refusal::with(
                ErrorCode::UnsupportedSuite,
                Value::Uint(u64::from(cairndb_crypto::SUITE_1)),
            ),
            _ => ErrorCode::Malformed.into(),
        })?;
        let body = header.body();
        if body.sync_id != sync_id {
            return Err(ErrorCode::Malformed.into());
        }
        let db = &self.databases[&sync_id];
        let state = db.list.state();
        if !state.is_current(&body.signer) {
            let code = if state.removed().contains(&body.signer) {
                ErrorCode::DeviceRemoved
            } else {
                ErrorCode::NotDevice
            };
            return Err(code.into());
        }
        let keys = db
            .list
            .public_keys(&body.signer)
            .ok_or(Refusal::new(ErrorCode::NotDevice))?;
        header
            .verify(keys)
            .map_err(|_| Refusal::new(ErrorCode::BadSignature))?;
        // `heads` name entries the relay holds: made-up hashes cannot fill a header (section
        // 14), nor hide which removals its signer had seen.
        if let Some(missing) = body.heads.iter().find(|h| db.list.entry(h).is_none()) {
            return Err(Refusal::with(
                ErrorCode::UnknownParent,
                Value::Bytes(missing.to_vec()),
            ));
        }
        // One whose signer lacked a removal may hold what the removal cut off: a device that
        // started from it could not take that out again.
        if !db.saw_every_removal(&body.heads) {
            return Err(ErrorCode::ListChanged.into());
        }
        let above = |(id, last): &(&DeviceId, &Cutoff)| {
            body.frontier
                .get(*id)
                .is_some_and(|(n, _)| *n > last.number)
        };
        if let Some((_, last)) = state.cutoffs().iter().find(above) {
            let cutoff = Value::Uint(last.number);
            return Err(Refusal::with(ErrorCode::BeyondCutoff, cutoff));
        }
        let kept = self.store.snapshots(&sync_id).map_err(internal)?;
        let needed = self.deleted_below_cutoffs(&sync_id)?;
        self.check_frontier(&sync_id, body, &kept, &needed)?;
        // Only a whole blob uploaded as snapshot content: a header that named an attachment
        // would have the deletion pass delete it once the header is gone.
        let blob = self.store.blob(&sync_id, &body.address).map_err(internal)?;
        let Some(blob) = blob.filter(|b| b.snapshot && b.is_complete()) else {
            return Err(ErrorCode::BlobNotFound.into());
        };
        // Devices weigh the next snapshot against this size: a false one would put it off.
        if body.size != blob.size {
            return Err(ErrorCode::Malformed.into());
        }
        // A header counts against the quota as the rest does, with the reserve (10.3).
        if let Some(quota) = self.settings.quota_bytes {
            let size = bytes.len() as u64;
            let used = self.make_room_for(&sync_id, size, quota)?;
            if !self.fits_with_reserve(used, size) {
                return Err(ErrorCode::QuotaExceeded.into());
            }
        }
        self.make_room(&sync_id, &kept, body.address)?;
        self.store
            .set_snapshot(&sync_id, Some(bytes), now)
            .map_err(internal)?;
        // The batches it covers, and the snapshot it replaces, go after the grace period.
        self.sweep_by(&sync_id, now.saturating_add(self.settings.snapshot_grace))
    }

    /// The checks of a new header's `previous` and frontier against the current snapshot
    /// among the `kept` headers and the batches the relay holds or deleted (8.4). Those
    /// deleted that are `needed` must all be covered: a device that lacks one could go on from
    /// no other snapshot, and would ask for this one again and again.
    fn check_frontier(
        &self,
        sync_id: &SyncId,
        body: &HeaderBody,
        kept: &[StoredSnapshot],
        needed: &BTreeMap<DeviceId, u64>,
    ) -> Result<(), Refusal> {
        let current = kept
            .iter()
            .find(|s| s.replaced.is_none())
            .and_then(|s| SnapshotHeader::decode(&s.header).ok());
        let current_id = current.as_ref().map(|h| h.body().snapshot_id);
        let conflict = || {
            let value = current_id.map_or(Value::Null, |id| Value::Bytes(id.to_vec()));
            Refusal::with(ErrorCode::SnapshotConflict, value)
        };
        if body.previous != current_id {
            return Err(conflict());
        }
        let named = |id: &DeviceId| body.frontier.get(id).map_or(0, |(n, _)| *n);
        let covered = current.iter().flat_map(|header| &header.body().frontier);
        if covered
            .into_iter()
            .any(|(id, (number, _))| named(id) < *number)
            || needed.iter().any(|(id, gone)| named(id) < *gone)
        {
            return Err(conflict());
        }
        let mut highest = self.store.batch_heads(sync_id).map_err(internal)?;
        for (id, gone) in self.store.deleted(sync_id).map_err(internal)? {
            let head = highest.entry(id).or_default();
            *head = (*head).max(gone);
        }
        // What a reset names, though the relay deleted it, the device that made the reset has.
        for (id, named) in self.databases[sync_id].named_by_resets() {
            let head = highest.entry(id).or_default();
            *head = (*head).max(named);
        }
        // Frontiers are maps by device id, so the first at fault is the lowest id.
        if let Some((id, _)) = body
            .frontier
            .iter()
            .find(|(id, (number, _))| *number > highest.get(*id).copied().unwrap_or(0))
        {
            let next = highest.get(id).copied().unwrap_or(0) + 1;
            return Err(Refusal::with(ErrorCode::Gap, Value::Uint(next)));
        }
        Ok(())
    }

    /// Before a new header naming `address` is stored: if the relay keeps
    /// [`MAX_KEPT_SNAPSHOTS`] headers already, the oldest replaced ones go at once instead of
    /// after the grace period, with its blob as the deletion pass would take it (snapshot
    /// content no other kept header names). So reading every header stays cheap, and no
    /// device waits. A device still downloading that snapshot gets `blobNotFound` and fetches
    /// the current one.
    fn make_room(
        &mut self,
        sync_id: &SyncId,
        kept: &[StoredSnapshot],
        address: Hash,
    ) -> Result<(), Refusal> {
        // The oldest replaced first, in the order stored (a clock set back does not change
        // it), until the new header fits; a store from before the limit may keep more.
        let over = (kept.len() + 1).saturating_sub(MAX_KEPT_SNAPSHOTS);
        let gone: BTreeSet<usize> = kept
            .iter()
            .enumerate()
            .filter(|(_, s)| s.replaced.is_some())
            .map(|(at, _)| at)
            .take(over)
            .collect();
        let named: BTreeSet<Hash> = kept
            .iter()
            .enumerate()
            .filter(|(at, _)| !gone.contains(at))
            .filter_map(|(_, s)| SnapshotHeader::decode(&s.header).ok())
            .map(|h| h.body().address)
            .chain([address])
            .collect();
        for &at in &gone {
            let header = &kept[at].header;
            if let Ok(decoded) = SnapshotHeader::decode(header) {
                let blob = decoded.body().address;
                let content = self
                    .store
                    .blob(sync_id, &blob)
                    .map_err(internal)?
                    .is_some_and(|b| b.snapshot);
                if content && !named.contains(&blob) {
                    self.store.delete_blob(sync_id, &blob).map_err(internal)?;
                }
            }
            self.store
                .delete_snapshot(sync_id, header)
                .map_err(internal)?;
        }
        Ok(())
    }

    /// The current header; with none, the last one that was, whose signer an entry removed: the
    /// relay keeps it until another takes its place, since it may be all that is left of the
    /// batches the relay deleted (8.4).
    pub(crate) fn snapshot_to_start_from(
        &self,
        sync_id: &SyncId,
    ) -> Result<Option<Vec<u8>>, Refusal> {
        if let Some(current) = self.store.snapshot(sync_id).map_err(internal)? {
            return Ok(Some(current));
        }
        let mut kept = self.store.snapshots(sync_id).map_err(internal)?;
        Ok(kept.pop().map(|last| last.header))
    }

    /// `fetchSnapshot`: the current header, or the last one, if any.
    pub(crate) fn fetch_snapshot(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
    ) -> Result<Body, Refusal> {
        self.database(&sync_id)?;
        self.session(connection, &sync_id, false)?;
        let header = self.snapshot_to_start_from(&sync_id)?;
        Ok(Body::Snapshot { sync_id, header })
    }
}
