//! A database's device list on the relay (`spec/sync.md` sections 6.2, 6.7, 7.2 and 10.3):
//! creating a database, storing entries and grants with the checks of 6.2 and the relay's own
//! of 6.7 (devices removed since, the race window, the entry limits), and giving them back with
//! `fetchEntries` and `fetchGrants`.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::GrantHeader;
use cairndb_sync::Error;
use cairndb_sync::device_list::{DeviceId, DeviceList, Entry, Fingerprint, Hash, Kind, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, MAX_GRANT_HASHES, Outcome, Value};

use crate::access::{Access, AdmissionRequest, Admit};
use crate::relay::{Answer, ConnectionId, Refusal, Relay, internal, sha256};
use crate::settings::{BEYOND_CUTOFF_KEPT, DAY, MAX_GRANTS_PER_EPOCH, MAX_REPLY_OBJECTS};
use crate::store::{DatabaseRecord, RelayStore, StoredEntry};

/// The grants of an `appendEntries`'s recipients, read once per request: to each recipient,
/// and to each recipient of each epoch's key.
#[derive(Default)]
struct Held {
    total: BTreeMap<Fingerprint, u64>,
    in_epoch: BTreeMap<(Fingerprint, u32), u64>,
}

/// What the relay reads of a database's device list, built from the store's entries.
pub(crate) struct Database {
    pub(crate) record: DatabaseRecord,
    pub(crate) list: DeviceList,
    /// Each entry, in the order stored: its hash, parents, signer and when it was stored.
    entries: Vec<Stored>,
    /// When the relay stored the entry that removed each removed device (6.7).
    removed_at: BTreeMap<Fingerprint, u64>,
    /// Each cut-off of the list, by device id, with when the relay stored the entry that last
    /// set or moved it: the batches above it are deleted 90 days after (6.7, 10.3). Worked out
    /// again from the stored entries' times when the list is read, so it survives a restart.
    cutoffs: BTreeMap<DeviceId, (u64, u64)>,
    /// The bytes of its entries: what it counts for in the relay's cache.
    pub(crate) bytes: usize,
    /// The relay's count of reads when it was last read.
    pub(crate) read_at: u64,
}

struct Stored {
    hash: Hash,
    bytes: Vec<u8>,
    parents: Vec<Hash>,
    signer: Fingerprint,
    time: u64,
}

impl Database {
    /// The database as its stored entries give it.
    fn load(record: DatabaseRecord, entries: Vec<StoredEntry>) -> Self {
        let mut db = Self {
            list: DeviceList::new(record.sync_id, record.identity),
            record,
            entries: Vec::new(),
            removed_at: BTreeMap::new(),
            cutoffs: BTreeMap::new(),
            bytes: 0,
            read_at: 0,
        };
        for entry in entries {
            // Entries were checked when stored, so their signatures are not checked again: a
            // list dropped from the cache costs little to read back. One that no longer passes
            // the other checks is left out.
            if let Ok(decoded) = Entry::decode(&entry.bytes)
                && db
                    .list
                    .receive_unverified_from_own_store(&entry.bytes)
                    .is_ok_and(|r| !r.kept.is_empty())
            {
                db.keep(&decoded, entry.bytes, entry.stored);
            }
        }
        db
    }

    /// Records an entry the list just kept, when each device it removed was removed, and when
    /// each cut-off it set or moved changed. Returns the devices it removed.
    fn keep(&mut self, entry: &Entry, bytes: Vec<u8>, time: u64) -> Vec<Fingerprint> {
        self.bytes += bytes.len();
        self.entries.push(Stored {
            hash: entry.hash(),
            bytes,
            parents: entry.body().parents.clone(),
            signer: entry.body().signer,
            time,
        });
        let removed = self.list.state().removed().clone();
        // A reset may bring a removed device back: it is no longer removed.
        self.removed_at.retain(|device, _| removed.contains(device));
        let mut newly = Vec::new();
        for device in removed {
            self.removed_at.entry(device).or_insert_with(|| {
                newly.push(device);
                time
            });
        }
        let now: BTreeMap<DeviceId, u64> = self
            .list
            .state()
            .cutoffs()
            .iter()
            .map(|(id, cutoff)| (*id, cutoff.number))
            .collect();
        let before = std::mem::take(&mut self.cutoffs);
        for (id, number) in now {
            let since = match before.get(&id) {
                Some(&(held, since)) if held == number => since,
                _ => time,
            };
            self.cutoffs.insert(id, (number, since));
        }
        newly
    }

    /// Each cut-off by device id: its batch number, and when the relay stored the entry that
    /// last set or moved it.
    pub(crate) fn cutoffs(&self) -> &BTreeMap<DeviceId, (u64, u64)> {
        &self.cutoffs
    }

    /// Whether `device`'s removal was stored less than `window` before `now`.
    pub(crate) fn within_race_window(&self, device: &Fingerprint, window: u64, now: u64) -> bool {
        self.removed_at
            .get(device)
            .is_some_and(|at| now < at.saturating_add(window))
    }

    /// The relay's checks of one received entry, before the list's own (6.2 step 2, 6.7):
    /// parents held, signer current in everything held, and the entry limits.
    fn check_entry(
        &self,
        entry: &Entry,
        race_window: u64,
        per_device_per_day: u64,
        per_database: u64,
        now: u64,
    ) -> Result<(), Refusal> {
        let body = entry.body();
        if body.sync_id != self.record.sync_id {
            return Err(ErrorCode::InvalidEntry.into());
        }
        if let Some(missing) = body.parents.iter().find(|p| self.list.entry(p).is_none()) {
            return Err(Refusal::with(
                ErrorCode::UnknownParent,
                Value::Bytes(missing.to_vec()),
            ));
        }
        let identity = body.signer == self.record.identity;
        let state = self.list.state();
        // A device not current in everything held gets no more entries in (6.7): one removed,
        // or one whose add a reset voided. One no entry adds is left to the list's checks.
        let known = state.known_device_ids().contains_key(&body.signer);
        if !identity && known && !state.is_current(&body.signer) {
            // A removal by a device removed meanwhile counts if it races its own (6.7).
            let racing = matches!(body.kind, Kind::RemoveDevice { .. })
                && state.removed().contains(&body.signer)
                && self.within_race_window(&body.signer, race_window, now);
            if !racing {
                return Err(ErrorCode::DeviceRemoved.into());
            }
        }
        if self.entries.len() as u64 >= per_database {
            return Err(Refusal::with(ErrorCode::RateLimited, Value::Uint(DAY)));
        }
        if !identity {
            let today: Vec<u64> = self
                .entries
                .iter()
                .filter(|e| e.signer == body.signer && e.time + DAY > now)
                .map(|e| e.time)
                .collect();
            if today.len() as u64 >= per_device_per_day {
                let wait = today.first().map_or(DAY, |first| first + DAY - now);
                return Err(Refusal::with(ErrorCode::RateLimited, Value::Uint(wait)));
            }
        }
        Ok(())
    }

    /// The checks of a grant sent with entries (10.3): its form (kind, suite and length:
    /// `malformed` otherwise, encryption.md 8.2 step 5) and sync id, its epoch's entry, and its
    /// maker. Returns its header.
    fn check_grant(&self, grant: &[u8]) -> Result<GrantHeader, Refusal> {
        let header = GrantHeader::read(grant).map_err(|e| match e {
            cairndb_crypto::Error::UnsupportedSuite => Refusal::with(
                ErrorCode::UnsupportedSuite,
                Value::Uint(u64::from(cairndb_crypto::SUITE_1)),
            ),
            _ => ErrorCode::Malformed.into(),
        })?;
        if header.sync_id != self.record.sync_id {
            return Err(ErrorCode::Malformed.into());
        }
        let state = self.list.state();
        if header.epoch == 0 || header.epoch > state.highest_epoch() {
            return Err(Refusal::with(
                ErrorCode::UnknownEpoch,
                Value::Uint(u64::from(state.highest_epoch())),
            ));
        }
        // The recipient must be known too (beyond 10.3's checks): a grant for no device of the
        // list could only ever fill the store.
        let known = |device: &Fingerprint| {
            *device == self.record.identity || state.known_device_ids().contains_key(device)
        };
        if !known(&header.maker) || !known(&header.recipient) {
            return Err(ErrorCode::InvalidEntry.into());
        }
        Ok(header)
    }

    /// The list's heads (6.4 step 11), sorted.
    pub(crate) fn heads(&self) -> Vec<Hash> {
        self.list.state().heads().iter().copied().collect()
    }
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// The database `sync_id`, read from the store if the relay has not yet; `unknownDatabase`
    /// if there is none.
    pub(crate) fn database(&mut self, sync_id: &SyncId) -> Result<&mut Database, Refusal> {
        if self.databases.contains_key(sync_id) {
            self.database_reads += 1;
        } else {
            let record = self
                .store
                .database(sync_id)
                .map_err(internal)?
                .ok_or(Refusal::new(ErrorCode::UnknownDatabase))?;
            let entries = self.store.entries(sync_id).map_err(internal)?;
            self.cache(Database::load(record, entries));
        }
        let db = self.databases.get_mut(sync_id).expect("just read");
        db.read_at = self.database_reads;
        Ok(db)
    }

    /// Keeps `db` in the cache of device lists, and drops the lists used least recently while
    /// the cache holds more than its bytes; never `db`, which the caller is about to use.
    fn cache(&mut self, mut db: Database) {
        let sync_id = db.record.sync_id;
        self.database_reads += 1;
        db.read_at = self.database_reads;
        self.databases.insert(sync_id, db);
        let mut held: usize = self.databases.values().map(|db| db.bytes).sum();
        while held > self.settings.device_list_cache_bytes {
            let Some((oldest, bytes)) = self
                .databases
                .iter()
                .filter(|(id, _)| **id != sync_id)
                .min_by_key(|(_, db)| db.read_at)
                .map(|(id, db)| (*id, db.bytes))
            else {
                break;
            };
            self.databases.remove(&oldest);
            held -= bytes;
        }
    }

    /// `createDatabase` (7.2): the `create` checked as 6.2 says, no database with this sync id,
    /// the admission policy; then the database, its entry and its grants, stored together.
    pub(crate) fn create(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        entry: &[u8],
        grants: &[Vec<u8>],
        admission: Option<&[u8]>,
        now: u64,
    ) -> Answer {
        Answer::reply(self.try_create(connection, sync_id, entry, grants, admission, now))
    }

    fn try_create(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        entry: &[u8],
        grants: &[Vec<u8>],
        admission: Option<&[u8]>,
        now: u64,
    ) -> Result<Body, Refusal> {
        let create = Entry::decode(entry).map_err(entry_refusal)?;
        let body = create.body();
        if body.sync_id != sync_id || !matches!(body.kind, Kind::Create { .. }) {
            return Err(ErrorCode::InvalidEntry.into());
        }
        let mut record = DatabaseRecord {
            sync_id,
            identity: body.signer,
            created: now,
            admission: None,
        };
        let mut db = Database::load(record.clone(), Vec::new());
        // The cheap checks first: the signature's is not.
        if self.store.database(&sync_id).map_err(internal)?.is_some() {
            return Err(ErrorCode::DatabaseExists.into());
        }
        let address = self
            .connections
            .get(&connection)
            .ok_or(ErrorCode::Internal)?
            .address;
        let per_minute = self.settings.logins_per_minute;
        if let Err(wait) = self.limits.login(address, per_minute, now) {
            return Err(Refusal::with(ErrorCode::RateLimited, Value::Uint(wait)));
        }
        if let Some(per_day) = self.settings.databases_per_address
            && let Err(wait) = self.limits.may_create(address, per_day, now)
        {
            return Err(Refusal::with(ErrorCode::RateLimited, Value::Uint(wait)));
        }
        db.list.receive(entry).map_err(entry_refusal)?;
        let app_token = self
            .connections
            .get(&connection)
            .and_then(|c| c.app_token.clone());
        let request = AdmissionRequest {
            app_token: app_token.as_deref(),
            admission,
            sync_id: &sync_id,
            now,
        };
        let counted_as = match self.access.admit(&request) {
            Admit::Refused => return Err(ErrorCode::AdmissionRefused.into()),
            Admit::Admitted { counted_as } => counted_as.as_deref().map(sha256),
        };
        if let (Some(limit), Some(counted_as)) =
            (self.settings.databases_per_admission, &counted_as)
            && self.store.admitted(counted_as).map_err(internal)? >= limit
        {
            return Err(ErrorCode::QuotaExceeded.into());
        }
        record.admission = counted_as;
        db.record.admission = counted_as;
        let headers = grants
            .iter()
            .map(|grant| db.check_grant(grant))
            .collect::<Result<Vec<_>, _>>()?;
        // A refused create stores nothing: the grants' size is checked before any write.
        let size: u64 = grants.iter().map(|g| g.len() as u64).sum();
        if self.settings.quota_bytes.is_some_and(|quota| size > quota) {
            return Err(ErrorCode::QuotaExceeded.into());
        }
        self.store.put_database(record).map_err(internal)?;
        let stored = StoredEntry {
            bytes: entry.to_vec(),
            stored: now,
        };
        self.store.put_entry(&sync_id, stored).map_err(internal)?;
        for (grant, header) in grants.iter().zip(&headers) {
            self.store
                .put_grant(&sync_id, &header.recipient, header.epoch, grant)
                .map_err(internal)?;
        }
        db.keep(&create, entry.to_vec(), now);
        self.cache(db);
        if self.settings.databases_per_address.is_some() {
            self.limits.created(address, now);
        }
        Ok(Body::Ok)
    }

    /// `appendEntries` (10.3): each entry checked as 6.2 and 6.7 say, in order, then each grant,
    /// with the quota and the limits of grants per recipient; results in order, entries first. A
    /// device removed within the race window may send only this request.
    pub(crate) fn append(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        entries: &[Vec<u8>],
        grants: &[Vec<u8>],
        now: u64,
    ) -> Answer {
        if let Err(refusal) = self.database(&sync_id) {
            return Answer::reply(Err(refusal));
        }
        if let Err(refusal) = self.session(connection, &sync_id, true, true) {
            return Answer::reply(Err(refusal));
        }
        let cutoffs_before = self.databases[&sync_id].list.state().cutoffs().clone();
        let mut results = Vec::new();
        let mut removed = Vec::new();
        let mut changed = false;
        for bytes in entries {
            match self.append_entry(&sync_id, bytes, now) {
                Ok((new, gone)) => {
                    changed |= new;
                    removed.extend(gone.into_iter().map(|device| (sync_id, device)));
                    results.push(stored(!new));
                }
                Err(refusal) if refusal.code == ErrorCode::Internal => {
                    return Answer::reply(Err(refusal));
                }
                Err(refusal) => results.push(outcome(refusal)),
            }
        }
        // Grants come from a current device or the identity, or with a racing removal this
        // request stored (6.7: the removal's new epoch is granted with it); a device removed
        // within the race window sends no others.
        let session = self
            .session(connection, &sync_id, true, false)
            .map(|_| ())
            .or_else(|refusal| if changed { Ok(()) } else { Err(refusal) });
        let mut used = match self.store.used(&sync_id) {
            Ok(used) => used,
            Err(error) => return Answer::reply(Err(internal(error))),
        };
        let mut held = Held::default();
        for grant in grants {
            if let Err(refusal) = &session {
                results.push(outcome(refusal.clone()));
                continue;
            }
            match self.append_grant(&sync_id, grant, &mut used, &mut held) {
                Ok((result, new)) => {
                    // Its recipient learns by the push that a key it lacks may be there.
                    changed |= new;
                    results.push(result);
                }
                Err(error) => return Answer::reply(Err(error)),
            }
        }
        if !removed.is_empty() && self.drop_removed_snapshot(&sync_id, now).is_err() {
            return Answer::reply(Err(Refusal::new(ErrorCode::Internal)));
        }
        // A removed device's requests to delete attachment content fall with it (4.1), a
        // reset that does not keep it included.
        for (_, device) in &removed {
            if self.store.unmark_device(&sync_id, device).is_err() {
                return Answer::reply(Err(Refusal::new(ErrorCode::Internal)));
            }
        }
        // Batches stored above a cut-off are deleted 90 days after it is set or moved: by a new
        // removal, a racing one that lowers it, or a reset that restates it.
        let cutoffs_moved = self.databases[&sync_id].list.state().cutoffs() != &cutoffs_before;
        if cutoffs_moved
            && self
                .sweep_by(&sync_id, now.saturating_add(BEYOND_CUTOFF_KEPT))
                .is_err()
        {
            return Answer::reply(Err(Refusal::new(ErrorCode::Internal)));
        }
        Answer {
            reply: Ok(Body::Results { results }),
            changed: changed.then_some(sync_id),
            removed,
            close: false,
        }
    }

    /// One entry of `appendEntries`: whether it was new, and the devices it removed.
    fn append_entry(
        &mut self,
        sync_id: &SyncId,
        bytes: &[u8],
        now: u64,
    ) -> Result<(bool, Vec<Fingerprint>), Refusal> {
        let entry = Entry::decode(bytes).map_err(entry_refusal)?;
        let settings = &self.settings;
        let db = self.databases.get_mut(sync_id).expect("read by the caller");
        if db.list.entry(&entry.hash()).is_some() {
            return Ok((false, Vec::new()));
        }
        db.check_entry(
            &entry,
            settings.race_window,
            settings.entries_per_device_per_day,
            settings.entries_per_database,
            now,
        )?;
        let receipt = db.list.receive(bytes).map_err(entry_refusal)?;
        if receipt.kept.is_empty() {
            // Its parents are all held, so it cannot wait: nothing new.
            return Ok((false, Vec::new()));
        }
        let stored = StoredEntry {
            bytes: bytes.to_vec(),
            stored: now,
        };
        self.store.put_entry(sync_id, stored).map_err(internal)?;
        let db = self.databases.get_mut(sync_id).expect("read by the caller");
        let removed = db.keep(&entry, bytes.to_vec(), now);
        Ok((true, removed))
    }

    /// One grant of `appendEntries`: its result and whether it is new, or `internal`. A grant
    /// already stored is stored again, outside the quota and the limit per recipient (section
    /// 14). `used` is the database's bytes, and `held` the grants of each recipient, and of each
    /// recipient and epoch, read so far; both are kept up to date.
    fn append_grant(
        &mut self,
        sync_id: &SyncId,
        grant: &[u8],
        used: &mut u64,
        held: &mut Held,
    ) -> Result<(Outcome, bool), Refusal> {
        let db = self.databases.get(sync_id).expect("read by the caller");
        let header = match db.check_grant(grant) {
            Ok(header) => header,
            Err(refusal) => return Ok((outcome(refusal), false)),
        };
        let (recipient, epoch) = (header.recipient, header.epoch);
        if self
            .store
            .grant(sync_id, &sha256(grant))
            .map_err(internal)?
            .is_some()
        {
            return Ok((stored(true), false));
        }
        let total = match held.total.get(&recipient) {
            Some(&count) => count,
            None => self
                .store
                .grant_count(sync_id, &recipient)
                .map_err(internal)?,
        };
        let in_epoch = match held.in_epoch.get(&(recipient, epoch)) {
            Some(&count) => count,
            None => self
                .store
                .grant_count_in_epoch(sync_id, &recipient, epoch)
                .map_err(internal)?,
        };
        held.total.insert(recipient, total);
        held.in_epoch.insert((recipient, epoch), in_epoch);
        if total >= MAX_GRANT_HASHES as u64 || in_epoch >= MAX_GRANTS_PER_EPOCH {
            return Ok((outcome(ErrorCode::QuotaExceeded.into()), false));
        }
        let size = grant.len() as u64;
        if self
            .settings
            .quota_bytes
            .is_some_and(|quota| used.saturating_add(size) > quota)
        {
            return Ok((outcome(ErrorCode::QuotaExceeded.into()), false));
        }
        let new = self
            .store
            .put_grant(sync_id, &recipient, epoch, grant)
            .map_err(internal)?;
        if new {
            *used += size;
            held.total.insert(recipient, total + 1);
            held.in_epoch.insert((recipient, epoch), in_epoch + 1);
        }
        Ok((stored(!new), new))
    }

    /// After an entry removed devices: no current snapshot if its signer is among them (8.4).
    fn drop_removed_snapshot(&mut self, sync_id: &SyncId, now: u64) -> Result<(), Refusal> {
        let Some(header) = self.store.snapshot(sync_id).map_err(internal)? else {
            return Ok(());
        };
        let signer = cairndb_sync::snapshot::SnapshotHeader::decode(&header)
            .map(|h| h.body().signer)
            .ok();
        let db = self.databases.get(sync_id).expect("read by the caller");
        if signer.is_none_or(|s| !db.list.state().is_current(&s)) {
            self.store
                .set_snapshot(sync_id, None, now)
                .map_err(internal)?;
            self.sweep_by(sync_id, now.saturating_add(self.settings.snapshot_grace))?;
        }
        Ok(())
    }

    /// `fetchEntries` (5.2): every entry that is neither one of `heads` nor an ancestor of one,
    /// and those in `want`, parents first, up to 4 MiB.
    pub(crate) fn fetch_entries(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        heads: &[Hash],
        want: &[Hash],
    ) -> Result<Body, Refusal> {
        self.opened(connection, &sync_id)?;
        self.database(&sync_id)?;
        self.session(connection, &sync_id, true, false)?;
        let db = &self.databases[&sync_id];
        let parents: BTreeMap<Hash, &Vec<Hash>> =
            db.entries.iter().map(|e| (e.hash, &e.parents)).collect();
        let mut covered = BTreeSet::new();
        let mut stack: Vec<Hash> = heads.to_vec();
        while let Some(hash) = stack.pop() {
            if let Some(of) = parents.get(&hash)
                && covered.insert(hash)
            {
                stack.extend(of.iter().copied());
            }
        }
        let wanted = db
            .entries
            .iter()
            .filter(|e| !covered.contains(&e.hash) || want.contains(&e.hash))
            .map(|e| e.bytes.clone());
        let (entries, more) = up_to(wanted, MAX_REPLY_OBJECTS);
        Ok(Body::Entries {
            sync_id,
            entries,
            more,
        })
    }

    /// `fetchGrants` (5.2): the grants to the session's signer that the device does not have,
    /// up to 4 MiB. `have` holds at most [`MAX_GRANT_HASHES`] hashes, as reading the message
    /// checked, and the relay keeps no more grants for one recipient.
    pub(crate) fn fetch_grants(
        &mut self,
        connection: ConnectionId,
        sync_id: SyncId,
        have: &[Hash],
    ) -> Result<Body, Refusal> {
        self.database(&sync_id)?;
        let signer = self.session(connection, &sync_id, false, false)?.signer;
        let have: BTreeSet<&Hash> = have.iter().collect();
        let mut grants = Vec::new();
        let mut size = 0;
        // Each grant is read by its hash, and only those the reply takes.
        for hash in self
            .store
            .grant_hashes(&sync_id, &signer)
            .map_err(internal)?
            .iter()
            .filter(|hash| !have.contains(hash))
        {
            let Some(grant) = self.store.grant(&sync_id, hash).map_err(internal)? else {
                continue;
            };
            if !grants.is_empty() && size + grant.len() > MAX_REPLY_OBJECTS {
                return Ok(Body::Grants {
                    sync_id,
                    grants,
                    more: true,
                });
            }
            size += grant.len();
            grants.push(grant);
        }
        Ok(Body::Grants {
            sync_id,
            grants,
            more: false,
        })
    }
}

/// Objects in order until the next would pass `max` bytes (at least one), and whether any were
/// left out.
fn up_to(objects: impl Iterator<Item = Vec<u8>>, max: usize) -> (Vec<Vec<u8>>, bool) {
    let mut taken = Vec::new();
    let mut size = 0;
    for object in objects {
        if !taken.is_empty() && size + object.len() > max {
            return (taken, true);
        }
        size += object.len();
        taken.push(object);
    }
    (taken, false)
}

/// The code of an entry refused by the list's checks (6.2).
fn entry_refusal(error: Error) -> Refusal {
    match error {
        Error::Malformed => ErrorCode::Malformed.into(),
        Error::UnsupportedVersion => Refusal::with(ErrorCode::UnsupportedVersion, Value::Uint(1)),
        Error::UnsupportedSuite => Refusal::with(
            ErrorCode::UnsupportedSuite,
            Value::Uint(u64::from(cairndb_crypto::SUITE_1)),
        ),
        Error::BadSignature => ErrorCode::BadSignature.into(),
        Error::DeviceRemoved => ErrorCode::DeviceRemoved.into(),
        Error::TooLarge => Refusal::with(
            ErrorCode::TooLarge,
            Value::Uint(cairndb_sync::device_list::MAX_ENTRY_BYTES as u64),
        ),
        _ => ErrorCode::InvalidEntry.into(),
    }
}

/// `results`' item for an object stored: value 1 if the relay held it already.
pub(crate) fn stored(again: bool) -> Outcome {
    Outcome {
        code: 0,
        value: Value::Uint(u64::from(again)),
    }
}

/// `results`' item for a refusal.
pub(crate) fn outcome(refusal: Refusal) -> Outcome {
    Outcome {
        code: refusal.code.code(),
        value: refusal.value,
    }
}
