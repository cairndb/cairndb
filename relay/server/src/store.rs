//! What the relay keeps (`spec/sync.md` section 10.1), behind a trait: [`RelayStore`]. The relay's
//! rules are in the other modules; a store only keeps and gives back.
//!
//! The relay calls [`RelayStore::begin`] before a request that writes and
//! [`RelayStore::commit`] after it, so that each request's checks and writes are one transaction:
//! `createDatabase` stores its entry and grants together (7.2), `appendEntries` an entry with its
//! grants (10.3), and a blob's `DELETE` checks and deletes in one transaction with
//! `putSnapshot`'s check that the blob is stored (4.1). After a store error it calls
//! [`RelayStore::rollback`] and answers `internal`.
//!
//! Exactly one [`Relay`](crate::Relay) owns a store, and only it may write the store: the relay
//! keeps each database's device list in memory, rebuilt from the store without checking the
//! entries' signatures again (they were checked when the relay stored them), so an entry
//! written by anyone else would be taken as checked. A store's transactions must be
//! serialisable.

use std::collections::BTreeMap;

use cairndb_sync::device_list::{DeviceId, Fingerprint, Hash, SyncId};

/// The latest report of each device, with its sequence.
pub type Reports = BTreeMap<Fingerprint, (u64, Vec<u8>)>;

/// A database the relay holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseRecord {
    /// Its sync id.
    pub sync_id: SyncId,
    /// The identity's fingerprint, from its `create`: recovery finds the database by it (7.1).
    pub identity: Fingerprint,
    /// When it was created.
    pub created: u64,
    /// The SHA-256 of what the admission policy counted it under, if anything (by default
    /// the admission value it was created with; with a token, the token's subject): the
    /// operator's quota of databases per admission value counts by it (10.3).
    pub admission: Option<Hash>,
}

/// An app's account, as the admission policy counts databases (10.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccountRecord {
    /// The bytes its databases use together: the sum of [`RelayStore::used`] over them.
    pub used: u64,
    /// The bytes they may use together, if the app's server set a limit.
    pub limit: Option<u64>,
    /// What it used of its reserve.
    pub reserve: Reserve,
}

/// The bytes of grants and snapshot headers stored past an account's limit, which the relay
/// counts (10.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reserve {
    /// The bytes.
    pub used: u64,
    /// The limit they were stored past: the count means nothing under another one.
    pub limit: u64,
}

/// A device list entry as stored, with when the relay stored it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredEntry {
    /// The entry's bytes.
    pub bytes: Vec<u8>,
    /// When the relay stored it: the entry limits (6.7) and the 90 days of a cut-off count from it.
    pub stored: u64,
}

/// What the relay knows of a blob, whole or partly uploaded (4.1); its bytes are read and
/// written in parts, never whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    /// The bytes received so far, from the start.
    pub stored: u64,
    /// Its full size, as the first upload gave it.
    pub size: u64,
    /// The device that uploaded it first.
    pub uploader: Fingerprint,
    /// Whether the first upload said it is snapshot content (`?snapshot=1`).
    pub snapshot: bool,
    /// The SHA-256 state after the bytes stored, as the relay serialised it: each part
    /// carries it on, so the last part only finishes the hash. The store keeps it as given.
    pub hash_state: Vec<u8>,
    /// When it was started or its last part was stored: a blob left unfinished is deleted a
    /// while after (10.3).
    pub touched: u64,
    /// The object of the operator's object storage that holds the bytes; `None` while the store
    /// itself does ([`Relay::start_blob_move`](crate::Relay::start_blob_move)).
    pub object: Option<String>,
}

impl BlobInfo {
    /// Whether every byte has arrived.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.stored == self.size
    }
}

/// A device's request to delete a whole attachment blob, kept until the grace period passes
/// (4.1): the blob, the device that asked, and when it first asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobMark {
    /// The blob's address.
    pub address: Hash,
    /// The device that asked.
    pub device: Fingerprint,
    /// When it first asked.
    pub at: u64,
}

/// A removal or a reset whose cut-off is too low, tried and refused (6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LowCutoff {
    /// The device to remove; `None` for a reset.
    pub device: Option<Fingerprint>,
    /// For how long it has been tried, in milliseconds (6.7).
    pub tried: u64,
    /// When it was last refused.
    pub last: u64,
}

/// A snapshot header as stored: the current one, or one it replaced (8.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSnapshot {
    /// The header's bytes.
    pub header: Vec<u8>,
    /// When it was made current.
    pub made: u64,
    /// When it stopped being current, replaced by another or by none; `None` while it is.
    pub replaced: Option<u64>,
}

/// A login's session: who opened which database, until when (7.1 step 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRecord {
    /// The signer that opened each database.
    pub signers: BTreeMap<SyncId, Fingerprint>,
    /// Whether the signer is the database's identity rather than a device.
    pub identity: bool,
    /// When the token stops working.
    pub expires: u64,
}

/// What a transaction writes ([`RelayStore::transaction`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writes {
    /// Sessions only: see [`RelayStore::begin_sessions`].
    Sessions,
    /// Anything.
    Anything,
}

/// The relay's storage. Reads take `&self` and writes `&mut self`; every method may fail with
/// the store's own error, which the relay answers with `internal`.
pub trait RelayStore {
    /// The store's error.
    type Error: std::fmt::Debug;

    /// Starts a transaction: every write until [`RelayStore::commit`] is kept together or not at
    /// all.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn begin(&mut self) -> Result<(), Self::Error>;

    /// As [`RelayStore::begin`], for a transaction that writes nothing but sessions, of a login
    /// or a dropped connection. The store may keep it without waiting for the disk, so that a
    /// power cut takes it if no other write came after: the device then logs in again. It must
    /// never keep a later transaction and lose this one, or lose any other kind.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn begin_sessions(&mut self) -> Result<(), Self::Error> {
        self.begin()
    }

    /// Keeps every write since [`RelayStore::begin`].
    ///
    /// # Errors
    ///
    /// The store's error; the writes are then not kept.
    fn commit(&mut self) -> Result<(), Self::Error>;

    /// Drops every write since [`RelayStore::begin`].
    fn rollback(&mut self);

    /// Runs `work` on `holder`, which has this store where `store` finds it, in one transaction:
    /// its writes are kept if it returns true, and dropped if not. The relay makes every
    /// transaction with this. A store whose platform takes a transaction only as a function
    /// replaces it, and [`RelayStore::begin`] and the rest are then never called.
    ///
    /// # Errors
    ///
    /// The store's error, with nothing kept: the transaction did not start, and `work` did not
    /// run, or what it wrote could not be kept.
    fn transaction<H>(
        holder: &mut H,
        store: fn(&mut H) -> &mut Self,
        writes: Writes,
        work: &mut dyn FnMut(&mut H) -> bool,
    ) -> Result<(), Self::Error>
    where
        Self: Sized,
    {
        match writes {
            Writes::Sessions => store(holder).begin_sessions()?,
            Writes::Anything => store(holder).begin()?,
        }
        if !work(holder) {
            store(holder).rollback();
            return Ok(());
        }
        let kept = store(holder).commit();
        if kept.is_err() {
            store(holder).rollback();
        }
        kept
    }

    // Databases.

    /// The database `sync_id`, if the relay holds it.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn database(&self, sync_id: &SyncId) -> Result<Option<DatabaseRecord>, Self::Error>;

    /// The databases whose `create` names `identity`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn databases_of(&self, identity: &Fingerprint) -> Result<Vec<SyncId>, Self::Error>;

    /// How many databases were counted under what has the SHA-256 `admission`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn admitted(&self, admission: &Hash) -> Result<u64, Self::Error>;

    /// Stores a new database.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_database(&mut self, record: DatabaseRecord) -> Result<(), Self::Error>;

    // Accounts, each named by the SHA-256 that `DatabaseRecord::admission` holds.

    /// The account `account`; one the store does not know uses nothing and has no limit. The
    /// relay reads it on every write, so a store keeps the sum rather than work it out.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn account(&self, account: &Hash) -> Result<AccountRecord, Self::Error>;

    /// Keeps the account's limit, or that it has none, also when it has no database yet.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn set_account_limit(&mut self, account: &Hash, limit: Option<u64>) -> Result<(), Self::Error>;

    /// Keeps the account's [`AccountRecord::reserve`].
    ///
    /// # Errors
    ///
    /// The store's error.
    fn set_account_reserve(&mut self, account: &Hash, reserve: Reserve) -> Result<(), Self::Error>;

    /// Forgets the account and every database counted under it, and returns their sync ids. From
    /// then on no read finds them; their content may stay until [`RelayStore::purge_dropped`]
    /// has removed it.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn drop_account(&mut self, account: &Hash) -> Result<Vec<SyncId>, Self::Error>;

    /// Whether content of the dropped database `sync_id` is still stored: no database with this
    /// sync id is stored until it is gone. For a store whose [`RelayStore::drop_account`] leaves
    /// content behind.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn is_dropped(&self, sync_id: &SyncId) -> Result<bool, Self::Error> {
        let _ = sync_id;
        Ok(false)
    }

    /// Removes a part of the dropped databases' content, small enough not to hold requests up,
    /// and returns whether any is left. As for [`RelayStore::is_dropped`].
    ///
    /// # Errors
    ///
    /// The store's error.
    fn purge_dropped(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    // Entries and grants.

    /// Every entry of the database, in the order stored, so that parents come first.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn entries(&self, sync_id: &SyncId) -> Result<Vec<StoredEntry>, Self::Error>;

    /// Stores an entry after those stored.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_entry(&mut self, sync_id: &SyncId, entry: StoredEntry) -> Result<(), Self::Error>;

    /// The SHA-256 of each grant of the database whose recipient is `recipient`, in the order
    /// stored.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn grant_hashes(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
    ) -> Result<Vec<Hash>, Self::Error>;

    /// How many grants of the database have `recipient` as their recipient.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn grant_count(&self, sync_id: &SyncId, recipient: &Fingerprint) -> Result<u64, Self::Error>;

    /// How many grants of the database to `recipient` hold the key of `epoch`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn grant_count_in_epoch(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
        epoch: u32,
    ) -> Result<u64, Self::Error>;

    /// The grant of the database whose SHA-256 is `hash`, if it is stored.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn grant(&self, sync_id: &SyncId, hash: &Hash) -> Result<Option<Vec<u8>>, Self::Error>;

    /// Stores a grant of the key of `epoch` to `recipient`, unless the same bytes are stored.
    /// Returns whether it was new.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_grant(
        &mut self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
        epoch: u32,
        grant: &[u8],
    ) -> Result<bool, Self::Error>;

    // Batches.

    /// The batch stored under `device_id` and `number`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn batch(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
    ) -> Result<Option<Vec<u8>>, Self::Error>;

    /// Batches of `device_id` from number `from` on, the lowest first: at most `most.0` of
    /// them, and none after the one that takes their bytes past `most.1`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn batches_from(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        from: u64,
        most: (usize, usize),
    ) -> Result<Vec<Vec<u8>>, Self::Error>;

    /// The highest batch number stored per device id.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn batch_heads(&self, sync_id: &SyncId) -> Result<BTreeMap<DeviceId, u64>, Self::Error>;

    /// The highest batch number deleted per device id (8.4).
    ///
    /// # Errors
    ///
    /// The store's error.
    fn deleted(&self, sync_id: &SyncId) -> Result<BTreeMap<DeviceId, u64>, Self::Error>;

    /// Stores a batch.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_batch(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        batch: &[u8],
    ) -> Result<(), Self::Error>;

    /// Deletes up to `limit` of the batches of `device_id` numbered `number` or less, the lowest
    /// first, and returns how many it deleted. It keeps as the highest deleted for the device,
    /// if above the one kept (8.4), the highest it deleted, or `number` when fewer than `limit`
    /// were left, so that none is left now: no batch at or below the number kept is stored.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_batches_through(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        limit: usize,
    ) -> Result<usize, Self::Error>;

    /// Deletes up to `limit` of the batches of `device_id` numbered above `number`, those of a
    /// removed device above its cut-off (6.7), and returns how many it deleted. The highest
    /// deleted is not changed.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_batches_above(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        limit: usize,
    ) -> Result<usize, Self::Error>;

    /// The bytes the database uses: its batches, grants, reports, snapshot headers and blobs
    /// (10.3), a blob at its full size from its first part.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn used(&self, sync_id: &SyncId) -> Result<u64, Self::Error>;

    // Reports.

    /// The latest report of each device, with its sequence.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn reports(&self, sync_id: &SyncId) -> Result<Reports, Self::Error>;

    /// How many reports were stored: `heads` carries it (5.2).
    ///
    /// # Errors
    ///
    /// The store's error.
    fn report_count(&self, sync_id: &SyncId) -> Result<u64, Self::Error>;

    /// Stores `device`'s report in place of its last, and counts it.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_report(
        &mut self,
        sync_id: &SyncId,
        device: &Fingerprint,
        sequence: u64,
        report: &[u8],
    ) -> Result<(), Self::Error>;

    // Snapshots and blobs.

    /// The current snapshot's header.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn snapshot(&self, sync_id: &SyncId) -> Result<Option<Vec<u8>>, Self::Error>;

    /// Every snapshot header stored: the current one and those it replaced, until deleted.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn snapshots(&self, sync_id: &SyncId) -> Result<Vec<StoredSnapshot>, Self::Error>;

    /// Makes `header` current from `now`, or none; the one it replaces stays stored until
    /// deleted, with `now` as when it was replaced (8.4).
    ///
    /// # Errors
    ///
    /// The store's error.
    fn set_snapshot(
        &mut self,
        sync_id: &SyncId,
        header: Option<&[u8]>,
        now: u64,
    ) -> Result<(), Self::Error>;

    /// Deletes a header that is no longer current, named by its bytes.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_snapshot(&mut self, sync_id: &SyncId, header: &[u8]) -> Result<(), Self::Error>;

    /// What the relay knows of the blob at `address`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn blob(&self, sync_id: &SyncId, address: &Hash) -> Result<Option<BlobInfo>, Self::Error>;

    /// Starts a blob at `address` with no bytes, as `info` says (`info.stored` is 0).
    ///
    /// # Errors
    ///
    /// The store's error.
    fn create_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        info: BlobInfo,
    ) -> Result<(), Self::Error>;

    /// Adds `bytes` after the bytes stored of the blob at `address`, and keeps `hash_state` as
    /// its [`BlobInfo::hash_state`] and `now` as its [`BlobInfo::touched`].
    ///
    /// # Errors
    ///
    /// The store's error.
    fn append_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        bytes: &[u8],
        hash_state: &[u8],
        now: u64,
    ) -> Result<(), Self::Error>;

    /// Up to `length` bytes of the blob at `address`, from `start`: none when an object holds them.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn read_blob(
        &self,
        sync_id: &SyncId,
        address: &Hash,
        start: u64,
        length: usize,
    ) -> Result<Vec<u8>, Self::Error>;

    /// Deletes the blob at `address`, with its marks. The object that holds its bytes, if one does,
    /// is then listed as one to delete, in the same transaction, as with any other deletion of a
    /// blob ([`RelayStore::purge_dropped`] too).
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_blob(&mut self, sync_id: &SyncId, address: &Hash) -> Result<(), Self::Error>;

    /// Deletes, in any database, up to `limit` blobs not whole whose [`BlobInfo::touched`] is
    /// at or before `time` (10.3), and returns how many it deleted.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_unfinished_blobs_until(
        &mut self,
        time: u64,
        limit: usize,
    ) -> Result<usize, Self::Error>;

    /// The marks on the database's blobs (4.1).
    ///
    /// # Errors
    ///
    /// The store's error.
    fn blob_marks(&self, sync_id: &SyncId) -> Result<Vec<BlobMark>, Self::Error>;

    /// Marks the blob at `mark.address` as `mark.device` asked to delete it at `mark.at`; a
    /// device that marked it already keeps its first time.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn mark_blob(&mut self, sync_id: &SyncId, mark: BlobMark) -> Result<(), Self::Error>;

    /// Removes every mark on the blob at `address`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn unmark_blob(&mut self, sync_id: &SyncId, address: &Hash) -> Result<(), Self::Error>;

    /// Removes every mark `device` made on the database's blobs.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn unmark_device(&mut self, sync_id: &SyncId, device: &Fingerprint) -> Result<(), Self::Error>;

    // Attachment content in an object storage (`objects`), for a store that names objects in
    // `BlobInfo::object`. A store implements all six of these methods or none: with none, no blob
    // is moved.

    /// The first blob after `after`, by sync id and address, that is whole, not empty,
    /// attachment content of a database that is not dropped, and whose bytes the
    /// store itself holds; with its size.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn blob_to_move(
        &self,
        after: Option<(&SyncId, &Hash)>,
    ) -> Result<Option<(SyncId, Hash, u64)>, Self::Error> {
        let _ = after;
        Ok(None)
    }

    /// Names `object` as what holds the blob's bytes and takes it off the list of objects to delete.
    /// The bytes may stay in the store until [`RelayStore::remove_moved_bytes`]. Returns false, and changes nothing, unless `object` is
    /// on the list and the blob is there, whole, with its bytes in the store.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn move_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        object: &str,
    ) -> Result<bool, Self::Error> {
        let _ = (sync_id, address, object);
        Ok(false)
    }

    /// Removes a part of the bytes that moved blobs still have in the store, small enough not to
    /// hold requests up, and returns whether any may be left. Those of a blob deleted meanwhile are
    /// gone with it, and those of a later upload to its address stay.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn remove_moved_bytes(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    /// Adds `object` to the list of objects to delete.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn add_object_to_delete(&mut self, object: &str) -> Result<(), Self::Error> {
        let _ = object;
        Ok(())
    }

    /// The first object after `after`, by name, on the list of objects to delete.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn next_object_to_delete(&self, after: &str) -> Result<Option<String>, Self::Error> {
        let _ = after;
        Ok(None)
    }

    /// Removes `object` from the list of objects to delete.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn remove_object_to_delete(&mut self, object: &str) -> Result<(), Self::Error> {
        let _ = object;
        Ok(())
    }

    // Cut-offs that are too low.

    /// The removal or reset of `signer` last refused for a cut-off that is too low, if any.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn low_cutoff(
        &self,
        sync_id: &SyncId,
        signer: &Fingerprint,
    ) -> Result<Option<LowCutoff>, Self::Error>;

    /// Stores it, in place of the one `signer` had.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_low_cutoff(
        &mut self,
        sync_id: &SyncId,
        signer: &Fingerprint,
        cutoff: LowCutoff,
    ) -> Result<(), Self::Error>;

    /// Removes the one `signer` had, if any.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn forget_low_cutoff(
        &mut self,
        sync_id: &SyncId,
        signer: &Fingerprint,
    ) -> Result<(), Self::Error>;

    // The deletion pass.

    /// When the last deletion pass ran, if one did.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn last_sweep(&self) -> Result<Option<u64>, Self::Error>;

    /// Keeps when the last deletion pass ran.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn set_last_sweep(&mut self, time: u64) -> Result<(), Self::Error>;

    /// When the relay next has something to delete in the database, if it said.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn sweep_at(&self, sync_id: &SyncId) -> Result<Option<u64>, Self::Error>;

    /// Keeps when the relay next has something to delete in the database, or none.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn set_sweep_at(&mut self, sync_id: &SyncId, at: Option<u64>) -> Result<(), Self::Error>;

    /// Up to `count` databases whose next deletion is at or before `time`, the soonest first.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn sweeps_due(&self, time: u64, count: usize) -> Result<Vec<SyncId>, Self::Error>;

    // Sessions and mailboxes, outside databases.

    /// The session whose token's SHA-256 is `token_hash`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn session(&self, token_hash: &Hash) -> Result<Option<SessionRecord>, Self::Error>;

    /// Stores a session, in place of one with the same token.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_session(&mut self, token_hash: &Hash, session: SessionRecord)
    -> Result<(), Self::Error>;

    /// The token hashes of the sessions that expire after `time`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn sessions_after(&self, time: u64) -> Result<Vec<Hash>, Self::Error>;

    /// Deletes every session that expires at or before `time`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_sessions_until(&mut self, time: u64) -> Result<(), Self::Error>;

    /// When the mailbox's first put was, if it exists.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn mailbox_created(&self, mailbox: &[u8; 16]) -> Result<Option<u64>, Self::Error>;

    /// The body in a mailbox slot.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn mailbox_slot(&self, mailbox: &[u8; 16], slot: u64) -> Result<Option<Vec<u8>>, Self::Error>;

    /// Puts a body in an empty slot, creating the mailbox at `now` if it does not exist.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn put_mailbox_slot(
        &mut self,
        mailbox: &[u8; 16],
        slot: u64,
        body: &[u8],
        now: u64,
    ) -> Result<(), Self::Error>;

    /// When the first put of the oldest mailbox was, if there is a mailbox.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn oldest_mailbox(&self) -> Result<Option<u64>, Self::Error>;

    /// Deletes every mailbox whose first put was at or before `time`.
    ///
    /// # Errors
    ///
    /// The store's error.
    fn delete_mailboxes_until(&mut self, time: u64) -> Result<(), Self::Error>;
}
