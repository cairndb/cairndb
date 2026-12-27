//! Reports on the relay (`spec/sync.md` sections 8.1 and 10.3): `putReport` keeps the latest
//! of each device, `fetchReports` gives the others'. The relay reads only a report's header; devices
//! check the rest.

use cairndb_sync::device_list::SyncId;
use cairndb_sync::protocol::{Body, ErrorCode, Value};
use cairndb_sync::report::ReportHeader;

use crate::access::Access;
use crate::relay::{Answer, ConnectionId, Refusal, Relay, internal};
use crate::store::RelayStore;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `putReport` (10.3): the header's form and sync id, its fingerprint the session's signer,
    /// its epoch one of the list, its sequence above the one stored.
    pub(crate) fn put_report(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        report: &[u8],
    ) -> Answer {
        match self.try_put_report(connection, sync_id, report) {
            Ok(()) => Answer {
                changed: Some(sync_id),
                ..Answer::reply(Ok(Body::Ok))
            },
            Err(refusal) => Answer::reply(Err(refusal)),
        }
    }

    fn try_put_report(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        report: &[u8],
    ) -> Result<(), Refusal> {
        self.opened(connection, &sync_id)?;
        let highest_epoch = self.database(&sync_id)?.list.state().highest_epoch();
        let session = self.session(connection, &sync_id, false)?;
        let header = ReportHeader::read(report)
            .ok()
            .filter(|h| h.sync_id == sync_id)
            .ok_or(Refusal::new(ErrorCode::Malformed))?;
        if header.fingerprint != session.signer {
            return Err(ErrorCode::NotDevice.into());
        }
        if header.epoch == 0 || header.epoch > highest_epoch {
            let highest = Value::Uint(u64::from(highest_epoch));
            return Err(Refusal::with(ErrorCode::UnknownEpoch, highest));
        }
        let reports = self.store.reports(&sync_id).map_err(internal)?;
        if let Some((sequence, held)) = reports.get(&session.signer)
            && header.sequence <= *sequence
        {
            let hash = Value::Bytes(crate::relay::sha256(held).to_vec());
            return Err(Refusal::with(ErrorCode::Conflict, hash));
        }
        // No limit holds a report back, but it may take the account past its own: what the account
        // used of its reserve is settled first.
        self.room(&sync_id)?;
        self.store
            .put_report(&sync_id, &session.signer, header.sequence, report)
            .map_err(internal)
    }

    /// `fetchReports`: the latest report of each device but the one that asks, which knows its
    /// own.
    pub(crate) fn fetch_reports(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
    ) -> Result<Body, Refusal> {
        self.database(&sync_id)?;
        let asker = self.session(connection, &sync_id, false)?.signer;
        let reports = self.store.reports(&sync_id).map_err(internal)?;
        Ok(Body::Reports {
            sync_id,
            reports: reports
                .into_iter()
                .filter(|(device, _)| *device != asker)
                .map(|(_, (_, report))| report)
                .collect(),
        })
    }
}
