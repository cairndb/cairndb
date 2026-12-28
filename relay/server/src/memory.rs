//! [`MemoryStore`]: a [`RelayStore`] in memory, for tests and trying the relay out. Nothing
//! survives the process.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use cairndb_sync::device_list::{DeviceId, Fingerprint, Hash, SyncId};

use crate::relay::sha256;
use crate::store::{
    AccountRecord, BlobInfo, BlobMark, DatabaseRecord, LowCutoff, RelayStore, Reports, Reserve,
    SessionRecord, StoredEntry, StoredSnapshot,
};

/// A relay store in memory. [`RelayStore::begin`] copies everything it holds, and
/// [`RelayStore::rollback`] puts the copy back: simple and exact, and fine for the sizes of
/// tests. It is for tests and trials only, never for a relay that serves devices.
#[derive(Clone, Debug, Default)]
pub struct MemoryStore {
    databases: BTreeMap<SyncId, Database>,
    sessions: BTreeMap<Hash, SessionRecord>,
    mailboxes: BTreeMap<[u8; 16], Mailbox>,
    last_sweep: Option<u64>,
    /// Each account's limit and what it used of its reserve.
    accounts: BTreeMap<Hash, AccountRow>,
    /// What it held at `begin`, while a transaction is open.
    saved: Option<Box<MemoryStore>>,
}

/// A mailbox's first put and its slots' bodies.
type Mailbox = (u64, BTreeMap<u64, Vec<u8>>);

/// A grant as kept: when it was stored, its recipient, the epoch whose key it holds, and its
/// bytes, shared so that a transaction's copy of the store does not copy them.
#[derive(Clone, Debug)]
struct StoredGrant {
    order: u64,
    recipient: Fingerprint,
    epoch: u32,
    bytes: Arc<[u8]>,
}

/// What is kept of an account beside its databases.
#[derive(Clone, Copy, Debug, Default)]
struct AccountRow {
    limit: Option<u64>,
    reserve: Reserve,
}

#[derive(Clone, Debug)]
struct Database {
    record: DatabaseRecord,
    entries: Vec<StoredEntry>,
    /// Each grant by its SHA-256.
    grants: BTreeMap<Hash, StoredGrant>,
    batches: BTreeMap<(DeviceId, u64), Vec<u8>>,
    deleted: BTreeMap<DeviceId, u64>,
    reports: BTreeMap<Fingerprint, (u64, Vec<u8>)>,
    report_count: u64,
    /// The headers stored, the current one (if any) last.
    snapshots: Vec<StoredSnapshot>,
    blobs: BTreeMap<Hash, (BlobInfo, Vec<u8>)>,
    /// Marks by blob and device, with when each was made.
    marks: BTreeMap<(Hash, Fingerprint), u64>,
    low_cutoffs: BTreeMap<Fingerprint, LowCutoff>,
    sweep_at: Option<u64>,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn db(&self, sync_id: &SyncId) -> Option<&Database> {
        self.databases.get(sync_id)
    }

    fn db_mut(&mut self, sync_id: &SyncId) -> &mut Database {
        self.databases
            .get_mut(sync_id)
            .expect("the relay writes only to a database it holds")
    }
}

impl RelayStore for MemoryStore {
    type Error = Infallible;

    fn begin(&mut self) -> Result<(), Infallible> {
        let mut copy = self.clone();
        copy.saved = None;
        self.saved = Some(Box::new(copy));
        Ok(())
    }

    fn commit(&mut self) -> Result<(), Infallible> {
        self.saved = None;
        Ok(())
    }

    fn rollback(&mut self) {
        if let Some(saved) = self.saved.take() {
            *self = *saved;
        }
    }

    fn database(&self, sync_id: &SyncId) -> Result<Option<DatabaseRecord>, Infallible> {
        Ok(self.db(sync_id).map(|db| db.record.clone()))
    }

    fn databases_of(&self, identity: &Fingerprint) -> Result<Vec<SyncId>, Infallible> {
        Ok(self
            .databases
            .values()
            .filter(|db| db.record.identity == *identity)
            .map(|db| db.record.sync_id)
            .collect())
    }

    fn admitted(&self, admission: &Hash) -> Result<u64, Infallible> {
        Ok(self
            .databases
            .values()
            .filter(|db| db.record.admission.as_ref() == Some(admission))
            .count() as u64)
    }

    fn put_database(&mut self, record: DatabaseRecord) -> Result<(), Infallible> {
        self.databases.insert(
            record.sync_id,
            Database {
                record,
                entries: Vec::new(),
                grants: BTreeMap::new(),
                batches: BTreeMap::new(),
                deleted: BTreeMap::new(),
                reports: BTreeMap::new(),
                report_count: 0,
                snapshots: Vec::new(),
                blobs: BTreeMap::new(),
                marks: BTreeMap::new(),
                low_cutoffs: BTreeMap::new(),
                sweep_at: None,
            },
        );
        Ok(())
    }

    fn account(&self, account: &Hash) -> Result<AccountRecord, Infallible> {
        let AccountRow { limit, reserve } = self.accounts.get(account).copied().unwrap_or_default();
        let mut used = 0;
        for db in self.databases.values() {
            if db.record.admission.as_ref() == Some(account) {
                used += self.used(&db.record.sync_id)?;
            }
        }
        Ok(AccountRecord {
            used,
            limit,
            reserve,
        })
    }

    fn set_account_limit(&mut self, account: &Hash, limit: Option<u64>) -> Result<(), Infallible> {
        self.accounts.entry(*account).or_default().limit = limit;
        Ok(())
    }

    fn set_account_reserve(&mut self, account: &Hash, reserve: Reserve) -> Result<(), Infallible> {
        self.accounts.entry(*account).or_default().reserve = reserve;
        Ok(())
    }

    fn drop_account(&mut self, account: &Hash) -> Result<Vec<SyncId>, Infallible> {
        self.accounts.remove(account);
        Ok(self
            .databases
            .extract_if(.., |_, db| db.record.admission.as_ref() == Some(account))
            .map(|(sync_id, _)| sync_id)
            .collect())
    }

    fn entries(&self, sync_id: &SyncId) -> Result<Vec<StoredEntry>, Infallible> {
        Ok(self
            .db(sync_id)
            .map(|db| db.entries.clone())
            .unwrap_or_default())
    }

    fn put_entry(&mut self, sync_id: &SyncId, entry: StoredEntry) -> Result<(), Infallible> {
        self.db_mut(sync_id).entries.push(entry);
        Ok(())
    }

    fn grant_hashes(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
    ) -> Result<Vec<Hash>, Infallible> {
        let Some(db) = self.db(sync_id) else {
            return Ok(Vec::new());
        };
        let mut held: Vec<(u64, Hash)> = db
            .grants
            .iter()
            .filter(|(_, grant)| grant.recipient == *recipient)
            .map(|(hash, grant)| (grant.order, *hash))
            .collect();
        held.sort_unstable();
        Ok(held.into_iter().map(|(_, hash)| hash).collect())
    }

    fn grant_count(&self, sync_id: &SyncId, recipient: &Fingerprint) -> Result<u64, Infallible> {
        Ok(self.db(sync_id).map_or(0, |db| {
            db.grants
                .values()
                .filter(|grant| grant.recipient == *recipient)
                .count() as u64
        }))
    }

    fn grant_count_in_epoch(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
        epoch: u32,
    ) -> Result<u64, Infallible> {
        Ok(self.db(sync_id).map_or(0, |db| {
            db.grants
                .values()
                .filter(|grant| grant.recipient == *recipient && grant.epoch == epoch)
                .count() as u64
        }))
    }

    fn grant(&self, sync_id: &SyncId, hash: &Hash) -> Result<Option<Vec<u8>>, Infallible> {
        Ok(self
            .db(sync_id)
            .and_then(|db| db.grants.get(hash))
            .map(|grant| grant.bytes.to_vec()))
    }

    fn put_grant(
        &mut self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
        epoch: u32,
        grant: &[u8],
    ) -> Result<bool, Infallible> {
        let db = self.db_mut(sync_id);
        let order = db.grants.len() as u64;
        let hash = sha256(grant);
        if db.grants.contains_key(&hash) {
            return Ok(false);
        }
        db.grants.insert(
            hash,
            StoredGrant {
                order,
                recipient: *recipient,
                epoch,
                bytes: Arc::from(grant),
            },
        );
        Ok(true)
    }

    fn batch(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
    ) -> Result<Option<Vec<u8>>, Infallible> {
        Ok(self
            .db(sync_id)
            .and_then(|db| db.batches.get(&(*device_id, number)).cloned()))
    }

    fn batches_from(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        from: u64,
        (count, bytes): (usize, usize),
    ) -> Result<Vec<Vec<u8>>, Infallible> {
        Ok(self
            .db(sync_id)
            .map(|db| {
                let mut read = 0;
                db.batches
                    .range((*device_id, from)..=(*device_id, u64::MAX))
                    .take(count)
                    .take_while(|(_, batch)| {
                        let more = read <= bytes;
                        read += batch.len();
                        more
                    })
                    .map(|(_, batch)| batch.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    fn batch_heads(&self, sync_id: &SyncId) -> Result<BTreeMap<DeviceId, u64>, Infallible> {
        let mut heads = BTreeMap::new();
        if let Some(db) = self.db(sync_id) {
            for (id, number) in db.batches.keys() {
                heads.insert(*id, *number);
            }
        }
        Ok(heads)
    }

    fn deleted(&self, sync_id: &SyncId) -> Result<BTreeMap<DeviceId, u64>, Infallible> {
        Ok(self
            .db(sync_id)
            .map(|db| db.deleted.clone())
            .unwrap_or_default())
    }

    fn put_batch(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        batch: &[u8],
    ) -> Result<(), Infallible> {
        self.db_mut(sync_id)
            .batches
            .insert((*device_id, number), batch.to_vec());
        Ok(())
    }

    fn delete_batches_through(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        limit: usize,
    ) -> Result<usize, Infallible> {
        let db = self.db_mut(sync_id);
        let doomed: Vec<_> = db
            .batches
            .range((*device_id, 0)..=(*device_id, number))
            .map(|(key, _)| *key)
            .take(limit)
            .collect();
        for key in &doomed {
            db.batches.remove(key);
        }
        let gone = if doomed.len() < limit {
            Some(number)
        } else {
            doomed.last().map(|(_, n)| *n)
        };
        if let Some(gone) = gone {
            let deleted = db.deleted.entry(*device_id).or_default();
            *deleted = (*deleted).max(gone);
        }
        Ok(doomed.len())
    }

    fn delete_batches_above(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        limit: usize,
    ) -> Result<usize, Infallible> {
        let db = self.db_mut(sync_id);
        let doomed: Vec<_> = db
            .batches
            .range((*device_id, number.saturating_add(1))..=(*device_id, u64::MAX))
            .filter(|((_, n), _)| *n > number)
            .rev()
            .map(|(key, _)| *key)
            .take(limit)
            .collect();
        for key in &doomed {
            db.batches.remove(key);
        }
        Ok(doomed.len())
    }

    fn used(&self, sync_id: &SyncId) -> Result<u64, Infallible> {
        Ok(self.db(sync_id).map_or(0, |db| {
            let batches: usize = db.batches.values().map(Vec::len).sum();
            let reports: usize = db.reports.values().map(|(_, r)| r.len()).sum();
            let headers: usize = db.snapshots.iter().map(|s| s.header.len()).sum();
            // A blob counts at its full size from its first part, so parts cannot pass the quota.
            let blobs: u64 = db.blobs.values().map(|(info, _)| info.size).sum();
            let grants: usize = db.grants.values().map(|g| g.bytes.len()).sum();
            (batches + reports + headers + grants) as u64 + blobs
        }))
    }

    fn reports(&self, sync_id: &SyncId) -> Result<Reports, Infallible> {
        Ok(self
            .db(sync_id)
            .map(|db| db.reports.clone())
            .unwrap_or_default())
    }

    fn report_count(&self, sync_id: &SyncId) -> Result<u64, Infallible> {
        Ok(self.db(sync_id).map_or(0, |db| db.report_count))
    }

    fn put_report(
        &mut self,
        sync_id: &SyncId,
        device: &Fingerprint,
        sequence: u64,
        report: &[u8],
    ) -> Result<(), Infallible> {
        let db = self.db_mut(sync_id);
        db.reports.insert(*device, (sequence, report.to_vec()));
        db.report_count += 1;
        Ok(())
    }

    fn snapshot(&self, sync_id: &SyncId) -> Result<Option<Vec<u8>>, Infallible> {
        Ok(self.db(sync_id).and_then(|db| {
            db.snapshots
                .iter()
                .find(|s| s.replaced.is_none())
                .map(|s| s.header.clone())
        }))
    }

    fn snapshots(&self, sync_id: &SyncId) -> Result<Vec<StoredSnapshot>, Infallible> {
        Ok(self
            .db(sync_id)
            .map(|db| db.snapshots.clone())
            .unwrap_or_default())
    }

    fn set_snapshot(
        &mut self,
        sync_id: &SyncId,
        header: Option<&[u8]>,
        now: u64,
    ) -> Result<(), Infallible> {
        let db = self.db_mut(sync_id);
        for old in db.snapshots.iter_mut().filter(|s| s.replaced.is_none()) {
            old.replaced = Some(now);
        }
        if let Some(header) = header {
            db.snapshots.push(StoredSnapshot {
                header: header.to_vec(),
                made: now,
                replaced: None,
            });
        }
        Ok(())
    }

    fn delete_snapshot(&mut self, sync_id: &SyncId, header: &[u8]) -> Result<(), Infallible> {
        self.db_mut(sync_id)
            .snapshots
            .retain(|s| s.replaced.is_none() || s.header != header);
        Ok(())
    }

    fn blob(&self, sync_id: &SyncId, address: &Hash) -> Result<Option<BlobInfo>, Infallible> {
        Ok(self
            .db(sync_id)
            .and_then(|db| db.blobs.get(address).map(|(info, _)| info.clone())))
    }

    fn create_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        info: BlobInfo,
    ) -> Result<(), Infallible> {
        self.db_mut(sync_id)
            .blobs
            .insert(*address, (info, Vec::new()));
        Ok(())
    }

    fn append_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        bytes: &[u8],
        hash_state: &[u8],
        now: u64,
    ) -> Result<(), Infallible> {
        if let Some((info, held)) = self.db_mut(sync_id).blobs.get_mut(address) {
            held.extend_from_slice(bytes);
            info.stored = held.len() as u64;
            info.hash_state = hash_state.to_vec();
            info.touched = now;
        }
        Ok(())
    }

    fn read_blob(
        &self,
        sync_id: &SyncId,
        address: &Hash,
        start: u64,
        length: usize,
    ) -> Result<Vec<u8>, Infallible> {
        Ok(self
            .db(sync_id)
            .and_then(|db| db.blobs.get(address))
            .map(|(_, bytes)| {
                let start = usize::try_from(start)
                    .unwrap_or(usize::MAX)
                    .min(bytes.len());
                let end = start.saturating_add(length).min(bytes.len());
                bytes[start..end].to_vec()
            })
            .unwrap_or_default())
    }

    fn delete_blob(&mut self, sync_id: &SyncId, address: &Hash) -> Result<(), Infallible> {
        let db = self.db_mut(sync_id);
        db.blobs.remove(address);
        db.marks.retain(|(marked, _), _| marked != address);
        Ok(())
    }

    fn blob_marks(&self, sync_id: &SyncId) -> Result<Vec<BlobMark>, Infallible> {
        Ok(self.db(sync_id).map_or_else(Vec::new, |db| {
            db.marks
                .iter()
                .map(|((address, device), at)| BlobMark {
                    address: *address,
                    device: *device,
                    at: *at,
                })
                .collect()
        }))
    }

    fn mark_blob(&mut self, sync_id: &SyncId, mark: BlobMark) -> Result<(), Infallible> {
        self.db_mut(sync_id)
            .marks
            .entry((mark.address, mark.device))
            .or_insert(mark.at);
        Ok(())
    }

    fn unmark_blob(&mut self, sync_id: &SyncId, address: &Hash) -> Result<(), Infallible> {
        self.db_mut(sync_id)
            .marks
            .retain(|(marked, _), _| marked != address);
        Ok(())
    }

    fn unmark_device(&mut self, sync_id: &SyncId, device: &Fingerprint) -> Result<(), Infallible> {
        self.db_mut(sync_id).marks.retain(|(_, by), _| by != device);
        Ok(())
    }

    fn low_cutoff(
        &self,
        sync_id: &SyncId,
        signer: &Fingerprint,
    ) -> Result<Option<LowCutoff>, Infallible> {
        Ok(self
            .db(sync_id)
            .and_then(|db| db.low_cutoffs.get(signer).copied()))
    }

    fn put_low_cutoff(
        &mut self,
        sync_id: &SyncId,
        signer: &Fingerprint,
        cutoff: LowCutoff,
    ) -> Result<(), Infallible> {
        self.db_mut(sync_id).low_cutoffs.insert(*signer, cutoff);
        Ok(())
    }

    fn forget_low_cutoff(
        &mut self,
        sync_id: &SyncId,
        signer: &Fingerprint,
    ) -> Result<(), Infallible> {
        self.db_mut(sync_id).low_cutoffs.remove(signer);
        Ok(())
    }

    fn delete_unfinished_blobs_until(
        &mut self,
        time: u64,
        limit: usize,
    ) -> Result<usize, Infallible> {
        let mut count = 0;
        for db in self.databases.values_mut() {
            let doomed: Vec<_> = db
                .blobs
                .iter()
                .filter(|(_, (info, _))| !info.is_complete() && info.touched <= time)
                .map(|(address, _)| *address)
                .take(limit - count)
                .collect();
            for address in &doomed {
                db.blobs.remove(address);
            }
            count += doomed.len();
            if count == limit {
                break;
            }
        }
        Ok(count)
    }

    fn last_sweep(&self) -> Result<Option<u64>, Infallible> {
        Ok(self.last_sweep)
    }

    fn set_last_sweep(&mut self, time: u64) -> Result<(), Infallible> {
        self.last_sweep = Some(time);
        Ok(())
    }

    fn sweep_at(&self, sync_id: &SyncId) -> Result<Option<u64>, Infallible> {
        Ok(self.db(sync_id).and_then(|db| db.sweep_at))
    }

    fn set_sweep_at(&mut self, sync_id: &SyncId, at: Option<u64>) -> Result<(), Infallible> {
        self.db_mut(sync_id).sweep_at = at;
        Ok(())
    }

    fn sweeps_due(&self, time: u64, count: usize) -> Result<Vec<SyncId>, Infallible> {
        let mut due: Vec<(u64, SyncId)> = self
            .databases
            .values()
            .filter_map(|db| {
                db.sweep_at
                    .filter(|at| *at <= time)
                    .map(|at| (at, db.record.sync_id))
            })
            .collect();
        due.sort_unstable();
        Ok(due.into_iter().take(count).map(|(_, id)| id).collect())
    }

    fn session(&self, token_hash: &Hash) -> Result<Option<SessionRecord>, Infallible> {
        Ok(self.sessions.get(token_hash).cloned())
    }

    fn put_session(&mut self, token_hash: &Hash, session: SessionRecord) -> Result<(), Infallible> {
        self.sessions.insert(*token_hash, session);
        Ok(())
    }

    fn sessions_after(&self, time: u64) -> Result<Vec<Hash>, Infallible> {
        let after = self.sessions.iter().filter(|(_, s)| s.expires > time);
        Ok(after.map(|(token, _)| *token).collect())
    }

    fn delete_sessions_until(&mut self, time: u64) -> Result<(), Infallible> {
        self.sessions.retain(|_, session| session.expires > time);
        Ok(())
    }

    fn mailbox_created(&self, mailbox: &[u8; 16]) -> Result<Option<u64>, Infallible> {
        Ok(self.mailboxes.get(mailbox).map(|(created, _)| *created))
    }

    fn mailbox_slot(&self, mailbox: &[u8; 16], slot: u64) -> Result<Option<Vec<u8>>, Infallible> {
        Ok(self
            .mailboxes
            .get(mailbox)
            .and_then(|(_, slots)| slots.get(&slot).cloned()))
    }

    fn put_mailbox_slot(
        &mut self,
        mailbox: &[u8; 16],
        slot: u64,
        body: &[u8],
        now: u64,
    ) -> Result<(), Infallible> {
        self.mailboxes
            .entry(*mailbox)
            .or_insert_with(|| (now, BTreeMap::new()))
            .1
            .insert(slot, body.to_vec());
        Ok(())
    }

    fn oldest_mailbox(&self) -> Result<Option<u64>, Infallible> {
        Ok(self.mailboxes.values().map(|(created, _)| *created).min())
    }

    fn delete_mailboxes_until(&mut self, time: u64) -> Result<(), Infallible> {
        self.mailboxes.retain(|_, (created, _)| *created > time);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_drops_every_write_since_begin() {
        let mut store = MemoryStore::new();
        let record = |sync_id| DatabaseRecord {
            sync_id,
            identity: [1; 32],
            created: 0,
            admission: None,
        };
        store.put_database(record([1; 16])).unwrap();
        store.begin().unwrap();
        store.put_database(record([2; 16])).unwrap();
        store.put_batch(&[1; 16], &[3; 16], 1, b"batch").unwrap();
        store.rollback();
        assert_eq!(store.database(&[2; 16]).unwrap(), None);
        assert_eq!(store.batch(&[1; 16], &[3; 16], 1).unwrap(), None);
        assert!(store.database(&[1; 16]).unwrap().is_some());
        store.begin().unwrap();
        store.put_database(record([2; 16])).unwrap();
        store.commit().unwrap();
        store.rollback();
        assert!(
            store.database(&[2; 16]).unwrap().is_some(),
            "kept by commit"
        );
    }
}
