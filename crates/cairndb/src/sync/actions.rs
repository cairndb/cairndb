//! Carrying out the machine's actions (`cairndb_sync::protocol::Action`), in order: each
//! store or record is written to the database file before the next action, so before any
//! message that depends on it is sent.

use std::collections::{BTreeMap, VecDeque};

use cairndb_core::{
    Database, Entry, ErrorKind, Result, SnapshotLoad, SyncBatch, SyncChange, SyncMeta, SyncSent,
};
use cairndb_crypto::{OsRandom, decrypt_stream, encrypt_stream};
use cairndb_sync::batch::OwnChain;
use cairndb_sync::device_list::{DeviceId, Entry as ListEntry, Hash, SyncId};
use cairndb_sync::protocol::{
    Action, ContentKey, Event, Failed, NewKeysReason, NotLoaded, QuarantineReason,
};
use cairndb_sync::report::ReportHeader;
use cairndb_sync::snapshot::{SnapshotHeader, SnapshotId};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::host::{HostUpdate, SyncHost, no_random};
use super::keys;
use super::record::{keep_state, storage};
use super::transport::{Blob, BlobAnswer, BlobRequest};

/// The device list rows a step gives to keep, gathered to keep them with the step's other
/// changes in one SQLite transaction: its entries, its grants, and its last outbox.
#[derive(Default)]
pub(super) struct Kept {
    entries: Vec<Vec<u8>>,
    pub grants: Vec<Vec<u8>>,
    pub outbox: Option<Outbox>,
}

/// An outbox: its entries, its grants and its paired `addDevice` entries' hashes.
pub(super) type Outbox = (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Hash>);

/// An entry's row: its hash, number, kind, signer and bytes.
pub(super) type EntryRow<'a> = ([u8; 32], u64, u64, [u8; 32], &'a [u8]);

impl Kept {
    /// Takes `action` if it is a row to keep; gives it back otherwise.
    pub(super) fn take(&mut self, action: Action) -> Option<Action> {
        match action {
            Action::StoreEntry { entry, .. } => self.entries.push(entry),
            Action::StoreGrant { grant, .. } => self.grants.push(grant),
            Action::Outbox {
                entries,
                grants,
                paired_adds,
                ..
            } => self.outbox = Some((entries, grants, paired_adds)),
            other => return Some(other),
        }
        None
    }

    /// The entries taken, as rows.
    pub(super) fn entries(&self) -> Result<Vec<EntryRow<'_>>> {
        self.entries
            .iter()
            .map(|entry| {
                let decoded = ListEntry::decode(entry)
                    .map_err(|_| storage("an entry sync kept does not read"))?;
                let body = decoded.body();
                Ok((
                    decoded.hash(),
                    body.number,
                    body.kind.number(),
                    body.signer,
                    entry.as_slice(),
                ))
            })
            .collect()
    }
}

/// What a blob request is for.
pub(super) enum Pending {
    /// The content of a snapshot to put.
    Made {
        snapshot_id: SnapshotId,
        address: [u8; 32],
        size: u64,
    },
    /// The content of a snapshot to load, with what the machine gave to open and load it.
    Load {
        snapshot_id: SnapshotId,
        address: [u8; 32],
        size: u64,
        keys: Vec<ContentKey>,
        load: SnapshotLoad,
    },
    /// A blob deleted: nothing follows.
    Drop,
    /// A request of an attachment's transfer: the transfers know which.
    #[cfg(feature = "attachments")]
    Transfer,
}

impl SyncHost {
    /// Carries out `actions`, and those of the events they lead to.
    pub(super) fn carry(
        &mut self,
        db: &mut Database,
        actions: Vec<Action>,
        now: u64,
    ) -> Result<()> {
        self.usable()?;
        let mut queue: VecDeque<Action> = actions.into();
        let mut failed = false;
        let generation = self.generation;
        while let Some(action) = queue.pop_front() {
            // The machine counts every action as done: one that fails leaves the file behind
            // it, so the host takes no more calls until it is resumed from the file.
            let events = self.carry_one(db, action, now).inspect_err(|_| {
                self.broken = true;
                #[cfg(feature = "attachments")]
                cairndb_core::attachments::set_reachable(db, None);
            })?;
            if self.claim_refused {
                // A claim was refused: what the old machine asked for next is dropped.
                return self.reload(db, now);
            }
            if self.generation != generation {
                // The machine was made again inside this action: its own actions are done.
                return Ok(());
            }
            for event in events {
                match self.machine.handle(event, now, &OsRandom) {
                    Ok(more) => queue.extend(more),
                    Err(Failed { actions, .. }) => {
                        queue.extend(actions);
                        failed = true;
                    }
                }
            }
        }
        if failed { Err(no_random()) } else { Ok(()) }
    }

    /// Carries out one action; returns the events it leads to.
    fn carry_one(
        &mut self,
        db: &mut Database,
        action: Action,
        now: u64,
    ) -> Result<Vec<Event<'static>>> {
        let mut events = Vec::new();
        match action {
            Action::Connect => self.transport.connect(),
            Action::Close => self.transport.close(),
            Action::Send(message) => self.transport.send(message),
            Action::Apply {
                sync_id,
                transactions,
            } => events.extend(self.apply(db, sync_id, transactions)?),
            Action::Quarantine {
                transactions,
                reason,
                ..
            } => {
                let entries: Vec<Entry> = transactions.into_iter().map(Entry::from_bytes).collect();
                db.quarantine_received(&entries, reason == QuarantineReason::Late)?;
                events.push(self.core_state(db)?);
            }
            Action::Cutoff {
                device_id,
                last_write,
                ..
            } => {
                // A cut-off on this device's own id moves the core to a new id; new keys follow
                // after this call's actions (`SyncHost::after`).
                db.cutoff(device_id, last_write)?;
                events.push(self.core_state(db)?);
            }
            Action::Late {
                sync_id, frontiers, ..
            } => {
                let report = db.late(&frontiers)?;
                if report.own {
                    events.push(Event::OwnTransactionLate { sync_id });
                }
                events.push(self.core_state(db)?);
            }
            Action::CompactTo { frontier, .. } => {
                let limit: BTreeMap<DeviceId, u64> = frontier
                    .iter()
                    .map(|(id, batch)| (*id, batch.last_write))
                    .collect();
                self.state.compacted = frontier;
                keep_state(db, &self.state)?;
                db.compact_to(&limit)?;
            }
            Action::Snapshots { headers, .. } => {
                let mut rows = Vec::new();
                for kept in headers {
                    let header = SnapshotHeader::decode(&kept.header)
                        .map_err(|_| storage("a snapshot header sync kept does not read"))?;
                    rows.push((header.body().snapshot_id, kept.header, kept.counted));
                }
                db.write_sync(&[SyncChange::Snapshots(&rows)])?;
            }
            Action::MakeSnapshot {
                sync_id,
                snapshot_id,
                frontier,
                key,
            } => events.extend(self.make_snapshot(db, sync_id, snapshot_id, &frontier, &key)),
            Action::LoadSnapshot {
                sync_id,
                snapshot_id,
                address,
                size,
                keys,
                ids,
                compacted,
                restart,
            } => {
                let mut load = SnapshotLoad::default();
                load.compacted = compacted;
                load.ids = Some(ids);
                load.restart = restart;
                if restart {
                    load.offset = super::host::take_offset()?;
                }
                let pending = Pending::Load {
                    snapshot_id,
                    address,
                    size,
                    keys,
                    load,
                };
                if !self.request_blob(sync_id, address, Blob::Get { size }, pending) {
                    events.push(not_loaded(sync_id, snapshot_id, NotLoaded::Unreached));
                }
            }
            Action::DropBlob { sync_id, address } => {
                self.request_blob(sync_id, address, Blob::Delete, Pending::Drop);
            }
            Action::IdentityNeeded { .. } => self.updates.push(HostUpdate::IdentityNeeded),
            Action::JoinFailed { error, .. } => self.updates.push(HostUpdate::JoinFailed(error)),
            Action::Pairing { pairing, update } => {
                self.joined(db, pairing, &update, now)?;
                self.updates.push(HostUpdate::Pairing { pairing, update });
            }
            other => self.keep(db, other)?,
        }
        Ok(events)
    }

    /// Keeps what an action gives to keep: in the sync tables, the state row, or the key store.
    fn keep(&mut self, db: &mut Database, action: Action) -> Result<()> {
        match action {
            Action::StoreEntry { entry, .. } => {
                let decoded = ListEntry::decode(&entry)
                    .map_err(|_| storage("an entry sync kept does not read"))?;
                let body = decoded.body();
                db.write_sync(&[SyncChange::Entry {
                    hash: decoded.hash(),
                    number: body.number,
                    kind: body.kind.number(),
                    signer: body.signer,
                    entry: &entry,
                }])?;
            }
            Action::StoreGrant { grant, .. } => db.write_sync(&[SyncChange::Grant(&grant)])?,
            Action::StoreBatch {
                device_id,
                number,
                link,
                ..
            } => {
                db.write_sync(&[SyncChange::Batch(&SyncBatch {
                    device: device_id,
                    number,
                    first: link.first_write,
                    last: link.last_write,
                    previous: link.previous,
                    hash: link.hash,
                    quarantined: link.quarantined,
                })])?;
            }
            Action::RecordOwnBatch {
                chain,
                object,
                transactions,
                ..
            } => self.record_own(db, chain, object, transactions)?,
            Action::Acknowledged {
                device_id, number, ..
            } => db.write_sync(&[SyncChange::Stored {
                device: device_id,
                number,
            }])?,
            Action::ReportSequence { sync_id, sequence } => {
                // Outside the file first: a restored file must not use a sequence again (8.1).
                db.record_report_sequence(&sync_id, sequence)?;
                db.write_sync(&[SyncChange::Meta(
                    SyncMeta::ReportSequence,
                    Some(&sequence.to_be_bytes()),
                )])?;
            }
            Action::StoreReport { report, .. } => {
                let header = ReportHeader::read(&report)
                    .map_err(|_| storage("a report sync kept does not read"))?;
                db.write_sync(&[SyncChange::Report {
                    fingerprint: header.fingerprint,
                    report: &report,
                }])?;
            }
            Action::StoreProof {
                device_id,
                number,
                object,
                ..
            } => db.write_sync(&[SyncChange::Proof {
                device: device_id,
                number,
                batch: &object,
            }])?,
            Action::ForgetEntries { hashes, .. } => {
                db.write_sync(&[SyncChange::ForgetEntries(&hashes)])?;
            }
            Action::OwnBatchesDropped {
                device_id,
                from,
                chain,
                ..
            } => {
                db.write_sync(&[
                    SyncChange::ForgetBatches {
                        device: device_id,
                        from,
                    },
                    SyncChange::ForgetSent {
                        device: device_id,
                        from,
                    },
                ])?;
                self.chains.insert(device_id, chain);
            }
            other => self.keep_state_of(db, other)?,
        }
        Ok(())
    }

    /// Keeps the parts of [`SyncState`](cairndb_sync::protocol::SyncState) an action changes,
    /// and forgets old keys once the machine is done with them.
    fn keep_state_of(&mut self, db: &mut Database, action: Action) -> Result<()> {
        match action {
            Action::Outbox {
                entries,
                grants,
                paired_adds,
                ..
            } => {
                self.state.outbox_entries = entries;
                self.state.outbox_grants = grants;
                self.state.paired_adds = paired_adds;
                keep_state(db, &self.state)?;
            }
            Action::Created { .. } => {
                self.state.created = true;
                self.state.admission = None;
                keep_state(db, &self.state)?;
            }
            Action::NewKeysNeeded { reason, .. } => {
                if reason == NewKeysReason::KeysRefused {
                    self.keys_refused(db)?;
                }
                // Made after this call's actions (`SyncHost::after`), once the machine can
                // take them.
                self.state.new_keys_needed = Some(reason);
                keep_state(db, &self.state)?;
            }
            Action::StartedBroken { .. } => {
                self.state.started_broken = true;
                keep_state(db, &self.state)?;
            }
            Action::SnapshotTried { .. } => {
                self.state.snapshot_tried = true;
                keep_state(db, &self.state)?;
            }
            Action::SealingHeld { held, .. } => {
                self.state.sealing_held = held;
                keep_state(db, &self.state)?;
            }
            Action::ForgetPreviousKeys {
                fingerprint,
                sequence,
                ..
            } => {
                self.state.earlier_keys.push((fingerprint, sequence));
                self.state.new_keys_needed = None;
                let state = self.state.encode();
                db.write_sync(&[
                    SyncChange::Meta(SyncMeta::State, Some(&state)),
                    SyncChange::Meta(SyncMeta::PreviousKeys, None),
                ])?;
                // The old keys' seeds stay in the key store: a copy of the database on this
                // machine, which finds its keys there by their fingerprint, may still use them
                // (`spec/sync.md` section 7.9, "Its old keys stay with the other copy").
                self.previous = None;
            }
            #[cfg(feature = "attachments")]
            Action::Stable {
                writes,
                quarantined,
                ..
            } => self.transfers.stable(writes, quarantined),
            _ => {}
        }
        Ok(())
    }

    /// Keeps an own batch: its row of `cairn_batches`, with the chain before it, and its sealed
    /// bytes until the relay stores them.
    fn record_own(
        &mut self,
        db: &mut Database,
        chain: OwnChain,
        object: Vec<u8>,
        transactions: usize,
    ) -> Result<()> {
        let before = self
            .chains
            .get(&chain.device_id)
            .copied()
            .unwrap_or_else(|| OwnChain::new(chain.device_id));
        // The batch is kept with its number's claim in the record outside the file
        // (`spec/storage.md` section 15.1). Refused, the file is a copy or a restore that
        // another holder of the id moved past: the batch is forgotten and never sent, the core
        // already writes under a new id, and the machine is made again from the file, to take
        // new keys (`spec/sync.md` 7.9).
        let claimed = db.claim_batch(
            chain.device_id,
            chain.number,
            &[
                SyncChange::Batch(&SyncBatch {
                    device: chain.device_id,
                    number: chain.number,
                    first: before.last_write + 1,
                    last: chain.last_write,
                    previous: before.hash,
                    hash: chain.hash,
                    quarantined: false,
                }),
                SyncChange::Sent(&SyncSent {
                    device: chain.device_id,
                    number: chain.number,
                    sealed: object,
                    transactions: transactions as u64,
                }),
            ],
        )?;
        if !claimed {
            self.claim_refused = true;
            return Ok(());
        }
        self.chains.insert(chain.device_id, chain);
        Ok(())
    }

    /// Makes a snapshot's content (`spec/sync.md` section 8.4, "Content"): the core's log at
    /// `frontier`, encrypted as a stream under `key`, uploaded as a blob.
    fn make_snapshot(
        &mut self,
        db: &Database,
        sync_id: SyncId,
        snapshot_id: SnapshotId,
        frontier: &BTreeMap<DeviceId, u64>,
        key: &ContentKey,
    ) -> Option<Event<'static>> {
        let not_made = Event::SnapshotNotMade {
            sync_id,
            snapshot_id,
        };
        // The plaintext is wiped from memory once encrypted, and each buffer it outgrows too.
        let mut content = Wiping(Zeroizing::new(Vec::new()));
        if db.export_snapshot(frontier, &mut content).is_err() {
            return Some(not_made);
        }
        let Ok(stream) = encrypt_stream(&key.0, &content.0, self.padding_minimum, &OsRandom) else {
            return Some(not_made);
        };
        let address: [u8; 32] = Sha256::digest(&stream).into();
        let size = stream.len() as u64;
        let pending = Pending::Made {
            snapshot_id,
            address,
            size,
        };
        let blob = Blob::Put {
            bytes: stream,
            snapshot: true,
        };
        (!self.request_blob(sync_id, address, blob, pending)).then_some(not_made)
    }

    /// Hands a blob request to the transport; `false` when there is no session to carry it.
    fn request_blob(
        &mut self,
        sync_id: SyncId,
        address: [u8; 32],
        blob: Blob,
        pending: Pending,
    ) -> bool {
        let Some(token) = self.machine.session_token(&sync_id) else {
            return false;
        };
        let id = self.next_blob;
        self.next_blob += 1;
        self.blobs.insert(id, pending);
        self.transport.blob(BlobRequest {
            id,
            token,
            sync_id,
            address,
            blob,
        });
        true
    }

    /// A blob request's outcome.
    pub(super) fn answered(
        &mut self,
        db: &mut Database,
        id: u64,
        answer: BlobAnswer,
        now: u64,
    ) -> Result<()> {
        let (Some(pending), Some(sync_id)) = (self.blobs.remove(&id), self.sync_id) else {
            return Ok(());
        };
        let event = match pending {
            Pending::Drop => return Ok(()),
            #[cfg(feature = "attachments")]
            Pending::Transfer => return self.transfer_answered(db, id, answer, now),
            Pending::Made {
                snapshot_id,
                address,
                size,
            } => match answer {
                BlobAnswer::Done => Event::SnapshotMade {
                    sync_id,
                    snapshot_id,
                    address,
                    size,
                },
                _ => Event::SnapshotNotMade {
                    sync_id,
                    snapshot_id,
                },
            },
            Pending::Load {
                snapshot_id,
                address,
                size,
                keys,
                load,
            } => match answer {
                BlobAnswer::Bytes(bytes) => self.load_snapshot(
                    db,
                    sync_id,
                    snapshot_id,
                    bytes,
                    address,
                    size,
                    &keys,
                    &load,
                )?,
                BlobAnswer::BrokenOff => not_loaded(sync_id, snapshot_id, NotLoaded::BrokenOff),
                _ => not_loaded(sync_id, snapshot_id, NotLoaded::Unreached),
            },
        };
        self.handle(db, event, now)
    }

    /// Takes a snapshot's content in as the database's starting log (8.4, "Using one"): its
    /// size and address checked, opened with the first key that opens it, and given to the core
    /// with the ids, the compaction setting and the restart the machine gave, exactly. After a
    /// restart, the own writes not sealed are handed to the machine again: they were made
    /// again on top of the content.
    #[allow(clippy::too_many_arguments)]
    fn load_snapshot(
        &mut self,
        db: &mut Database,
        sync_id: SyncId,
        snapshot_id: SnapshotId,
        bytes: Vec<u8>,
        address: [u8; 32],
        size: u64,
        keys: &[ContentKey],
        load: &SnapshotLoad,
    ) -> Result<Event<'static>> {
        let not_loaded = |reason| not_loaded(sync_id, snapshot_id, reason);
        if bytes.len() as u64 != size || <[u8; 32]>::from(Sha256::digest(&bytes)) != address {
            return Ok(not_loaded(NotLoaded::WrongBytes));
        }
        // No key opening it may pass: on a forked list the other key may come later.
        let Some(content) = keys
            .iter()
            .find_map(|key| decrypt_stream(&key.0, &bytes).ok().map(Zeroizing::new))
        else {
            return Ok(not_loaded(NotLoaded::NoKey));
        };
        // A snapshot may be 1 GiB: its two forms are in memory together no longer than needed.
        drop(bytes);
        match db.load_snapshot(&mut content.as_slice(), load) {
            Ok(_) => {
                if load.restart {
                    let core = db.device_id();
                    let sealed = self.chains.get(&core).map_or(0, |chain| chain.last_write);
                    self.handed.insert(core, sealed);
                }
                let version_vector = db.version_vector()?;
                self.state.started_from = Some((snapshot_id, version_vector.clone()));
                self.state.started_broken = false;
                keep_state(db, &self.state)?;
                Ok(Event::SnapshotLoaded {
                    sync_id,
                    snapshot_id,
                    version_vector,
                })
            }
            // The device's own storage failing may pass; any other refusal is the content's.
            Err(e) if matches!(e.kind(), ErrorKind::Storage | ErrorKind::StorageFull) => {
                Ok(not_loaded(NotLoaded::Storage))
            }
            Err(_) => Ok(not_loaded(NotLoaded::Refused)),
        }
    }

    /// Hands received transactions to the core, and tells the machine what it took in.
    fn apply(
        &self,
        db: &mut Database,
        sync_id: SyncId,
        transactions: Vec<Vec<u8>>,
    ) -> Result<[Event<'static>; 2]> {
        let entries: Vec<Entry> = transactions.into_iter().map(Entry::from_bytes).collect();
        let report = db.apply(&entries)?;
        let refused = report.refused.iter().map(|(at, _)| *at).collect();
        Ok([
            Event::Applied {
                sync_id,
                version_vector: db.version_vector()?,
                refused,
            },
            self.core_state(db)?,
        ])
    }

    /// The relay refused the new keys for good (`spec/sync.md` section 7.9): the old keys are
    /// the database's again, the refused ones are forgotten, and [`SyncHost::after`] makes
    /// others.
    fn keys_refused(&mut self, db: &mut Database) -> Result<()> {
        let (Some(refused), Some(old)) = (self.keys, self.previous.take()) else {
            return Ok(());
        };
        db.write_sync(&[
            SyncChange::Meta(SyncMeta::Keys, Some(&old)),
            SyncChange::Meta(SyncMeta::PreviousKeys, None),
        ])?;
        self.keys = Some(old);
        keys::forget(self.store.as_ref(), &refused)
    }

    /// The machine's [`Event::CoreState`] from what the core holds now.
    pub(super) fn core_state(&self, db: &Database) -> Result<Event<'static>> {
        let sync_id = self.sync_id.ok_or_else(|| storage("no database syncs"))?;
        let (quarantined, schema_mismatch, refused) = db.quarantine_counts()?;
        Ok(Event::CoreState {
            sync_id,
            schema: u64::from(db.schema_version()),
            quarantined,
            schema_mismatch,
            refused,
            set_aside: db.set_aside_from()?,
        })
    }
}

/// [`Event::SnapshotNotLoaded`].
fn not_loaded(sync_id: SyncId, snapshot_id: SnapshotId, reason: NotLoaded) -> Event<'static> {
    Event::SnapshotNotLoaded {
        sync_id,
        snapshot_id,
        reason,
    }
}

/// A buffer for plaintext that leaves no copy behind as it grows: each buffer it outgrows is
/// wiped as it is let go, and the last when the buffer is dropped.
struct Wiping(Zeroizing<Vec<u8>>);

impl std::io::Write for Wiping {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let needed = self.0.len().saturating_add(bytes.len());
        if needed > self.0.capacity() {
            let capacity = needed.max(self.0.capacity().saturating_mul(2)).max(1 << 16);
            let mut grown = Zeroizing::new(Vec::with_capacity(capacity));
            grown.extend_from_slice(&self.0);
            // The outgrown buffer is wiped as it drops.
            self.0 = grown;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
