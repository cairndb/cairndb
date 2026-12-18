//! Snapshots on the relay (`spec/sync.md` section 8.4): `putSnapshot` with the relay's checks,
//! and `fetchSnapshot`.

use cairndb_sync::device_list::SyncId;
use cairndb_sync::protocol::{Body, ErrorCode, Value};
use cairndb_sync::snapshot::{MAX_SNAPSHOT_HEADER_BYTES, SnapshotHeader};

use crate::access::Access;
use crate::relay::{Answer, ConnectionId, Refusal, Relay, internal};
use crate::store::RelayStore;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `putSnapshot` (8.4): the header's form, its signer current and its signature, `previous`
    /// the current snapshot, no frontier number below the current snapshot's or above what the
    /// relay holds or deleted, and its blob stored; then it is current.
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
        self.session(connection, &sync_id, false, false)?;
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
        let current = self
            .store
            .snapshot(&sync_id)
            .map_err(internal)?
            .and_then(|h| SnapshotHeader::decode(&h).ok());
        let current_id = current.as_ref().map(|h| h.body().snapshot_id);
        let conflict = || {
            let value = current_id.map_or(Value::Null, |id| Value::Bytes(id.to_vec()));
            Refusal::with(ErrorCode::SnapshotConflict, value)
        };
        if body.previous != current_id {
            return Err(conflict());
        }
        if let Some(current) = &current {
            let below =
                current.body().frontier.iter().any(|(id, (number, _))| {
                    body.frontier.get(id).map_or(0, |(n, _)| *n) < *number
                });
            if below {
                return Err(conflict());
            }
        }
        let mut highest = self.store.batch_heads(&sync_id).map_err(internal)?;
        for (id, gone) in self.store.deleted(&sync_id).map_err(internal)? {
            let head = highest.entry(id).or_default();
            *head = (*head).max(gone);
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
        // Only a whole blob uploaded as snapshot content: a header that named an attachment
        // would have the deletion pass delete it once the header is gone.
        let blob = self.store.blob(&sync_id, &body.address).map_err(internal)?;
        if !blob.is_some_and(|b| b.snapshot && b.is_complete()) {
            return Err(ErrorCode::BlobNotFound.into());
        }
        self.store
            .set_snapshot(&sync_id, Some(bytes), now)
            .map_err(internal)?;
        // The batches it covers, and the snapshot it replaces, go after the grace period.
        self.sweep_by(&sync_id, now.saturating_add(self.settings.snapshot_grace))
    }

    /// `fetchSnapshot`: the current header, if any.
    pub(crate) fn fetch_snapshot(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
    ) -> Result<Body, Refusal> {
        self.database(&sync_id)?;
        self.session(connection, &sync_id, false, false)?;
        let header = self.store.snapshot(&sync_id).map_err(internal)?;
        Ok(Body::Snapshot { sync_id, header })
    }
}
