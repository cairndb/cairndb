//! Carrying out the machine's actions (`cairndb_sync::protocol::Action`), in order: each
//! store or record is written to the database file before the next action, so before any
//! message that depends on it is sent.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;

use cairndb_core::{
    Database, Entry, ErrorKind, Result, SnapshotLoad, SyncBatch, SyncChange, SyncMeta, SyncSent,
};
use cairndb_crypto::{OsRandom, decrypt_stream, encrypt_stream, padded_length};
use cairndb_sync::Compression;
use cairndb_sync::batch::{Link, OwnChain};
use cairndb_sync::device_list::{DeviceId, Entry as ListEntry, Hash, Kind as ListKind, SyncId};
use cairndb_sync::protocol::{
    Action, AskedChange, ContentKey, Event, Failed, LoggedBatch, NewKeysReason, NotLoaded, Notice,
    SyncState,
};
use cairndb_sync::report::ReportHeader;
use cairndb_sync::snapshot::{
    ContentForm, ContentReader, ContentWriter, SnapshotHeader, SnapshotId,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::host::{HostUpdate, SyncHost, no_random};
use super::keys;
use super::record::{keep_state, storage};
use super::transport::{Blob, BlobAnswer, BlobRequest};

/// Compares or reads batches under an id of this device's own, for the machine.
fn own_batches(db: &mut Database, action: Action) -> Result<Option<Event<'static>>> {
    Ok(match action {
        Action::CompareOwn {
            sync_id,
            device_id,
            number,
            is_first,
            follows,
            transactions,
        } => {
            let made_here = db.made_batch(&device_id, number)?;
            if !made_here && is_first {
                log_a_copy(db);
            }
            let entries: Vec<Entry> = transactions.into_iter().map(Entry::from_bytes).collect();
            let holds_all = !made_here && follows && db.compare_batch(&device_id, &entries)?;
            Some(Event::OwnCompared {
                sync_id,
                device_id,
                number,
                made_here,
                holds_all,
            })
        }
        Action::ReadOwnBatches {
            sync_id,
            device_id,
            numbers,
            max_bytes,
        } => {
            let batches = db.batches_from_log(&device_id, numbers, max_bytes)?;
            let batches = batches.into_iter().map(logged_batch).collect();
            Some(Event::OwnBatchesRead {
                sync_id,
                device_id,
                batches,
            })
        }
        _ => None,
    })
}

fn logged_batch((batch, entries): (SyncBatch, Vec<Entry>)) -> LoggedBatch {
    LoggedBatch {
        number: batch.number,
        link: Link {
            hash: batch.hash,
            previous: batch.previous,
            first_write: batch.first,
            last_write: batch.last,
            quarantined: batch.quarantined,
        },
        transactions: entries.into_iter().map(Entry::into_bytes).collect(),
    }
}

/// The device list rows a step gives to keep, gathered to keep them with the step's other
/// changes in one SQLite transaction: its entries, its grants, the entries it forgets, its
/// last outbox and the change of devices asked for. So an entry of this device's own is never in
/// the list and not in the outbox, where nothing would send it, and a removal asked for is
/// either still asked for or signed, never both and never neither.
#[derive(Default)]
pub(super) struct Kept {
    entries: Vec<Vec<u8>>,
    grants: Vec<Vec<u8>>,
    forgotten: Vec<Hash>,
    outbox: Option<Outbox>,
    change: Option<NowAsked>,
    notices: Option<Vec<Notice>>,
}

/// The change of devices asked for from now on; none once it is made or given up.
struct NowAsked(Option<AskedChange>);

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
            Action::ForgetEntries { hashes, .. } => self.forgotten.extend(hashes),
            Action::Outbox {
                entries,
                grants,
                paired_adds,
                ..
            } => self.outbox = Some((entries, grants, paired_adds)),
            Action::Change { change, .. } => self.change = Some(NowAsked(change)),
            Action::KeepNotices { notices, .. } => self.notices = Some(notices),
            other => return Some(other),
        }
        None
    }

    /// Moves what the state record holds of the step into `state`; returns whether there was
    /// anything.
    pub(super) fn put_in(&mut self, state: &mut SyncState) -> bool {
        let outbox = self.outbox.take();
        let change = self.change.take();
        let notices = self.notices.take();
        let mut any = outbox.is_some() || change.is_some() || notices.is_some();
        if !self.forgotten.is_empty() {
            // One the relay refused is made again as another entry.
            let before = state.own_removals.len();
            let forgotten = &self.forgotten;
            state.own_removals.retain(|hash| !forgotten.contains(hash));
            any |= state.own_removals.len() != before;
        }
        if let Some((entries, grants, paired_adds)) = outbox {
            // The outbox holds only what this device signed.
            for entry in entries.iter().filter_map(|e| ListEntry::decode(e).ok()) {
                let hash = entry.hash();
                if matches!(entry.body().kind, ListKind::RemoveDevice { .. })
                    && !state.own_removals.contains(&hash)
                {
                    state.own_removals.push(hash);
                }
            }
            state.outbox_entries = entries;
            state.outbox_grants = grants;
            state.paired_adds = paired_adds;
        }
        if let Some(NowAsked(change)) = change {
            state.change = change;
        }
        if let Some(notices) = notices {
            state.notices = notices;
        }
        any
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

    /// The changes that keep the entries (as [`Kept::entries`] gives them), the grants and what
    /// is forgotten.
    pub(super) fn changes<'a>(&'a self, entries: &'a [EntryRow<'a>]) -> Vec<SyncChange<'a>> {
        let stored = entries
            .iter()
            .map(|&(hash, number, kind, signer, entry)| SyncChange::Entry {
                hash,
                number,
                kind,
                signer,
                entry,
            });
        stored
            .chain(self.grants.iter().map(|grant| SyncChange::Grant(grant)))
            .chain(
                (!self.forgotten.is_empty()).then_some(SyncChange::ForgetEntries(&self.forgotten)),
            )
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
        content: ContentForm,
    },
    /// The content of a snapshot to load, with what the machine gave to open and load it.
    Load {
        snapshot_id: SnapshotId,
        address: [u8; 32],
        size: u64,
        content: ContentForm,
        keys: Vec<ContentKey>,
        load: SnapshotLoad,
        /// The ids to compare it for, in place of loading it.
        compare: BTreeSet<DeviceId>,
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
            // The rows of the device list that the actions after it give are kept with its own.
            let mut kept = Kept::default();
            let done = if let Some(action) = kept.take(action) {
                self.carry_one(db, action, now)
            } else {
                queue = queue.into_iter().filter_map(|a| kept.take(a)).collect();
                self.keep_list(db, kept).map(|()| Vec::new())
            };
            // The machine counts every action as done: one that fails leaves the file behind
            // it, so the host takes no more calls until it is resumed from the file.
            let events = done.inspect_err(|_| {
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

    /// Keeps a step's rows of the device list, and its outbox, in one SQLite transaction.
    fn keep_list(&mut self, db: &mut Database, mut kept: Kept) -> Result<()> {
        let state = kept.put_in(&mut self.state).then(|| self.state.encode());
        let entries = kept.entries()?;
        let mut changes = kept.changes(&entries);
        if let Some(state) = &state {
            changes.push(SyncChange::Meta(SyncMeta::State, Some(state)));
        }
        db.write_sync(&changes)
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
            action @ (Action::CompareOwn { .. } | Action::ReadOwnBatches { .. }) => {
                events.extend(own_batches(db, action)?);
            }
            Action::Quarantine { transactions, .. } => {
                let entries: Vec<Entry> = transactions.into_iter().map(Entry::from_bytes).collect();
                db.quarantine_received(&entries)?;
                events.push(self.core_state(db)?);
            }
            Action::Cutoff {
                sync_id,
                device_id,
                last_write,
            } => events.extend(self.cut_off(db, sync_id, device_id, last_write)?),
            Action::Snapshots { headers, .. } => keep_headers(db, headers)?,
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
                content,
                keys,
                ids,
                restart,
                compare,
            } => {
                let mut load = SnapshotLoad::default();
                load.ids = Some(ids);
                load.restart = restart;
                let pending = Pending::Load {
                    snapshot_id,
                    address,
                    size,
                    content,
                    keys,
                    load,
                    compare,
                };
                if !self.request_blob(sync_id, address, Blob::Get { size }, pending) {
                    events.push(not_loaded(sync_id, snapshot_id, NotLoaded::Unreached));
                }
            }
            Action::DropBlob { sync_id, address } => {
                self.request_blob(sync_id, address, Blob::Delete, Pending::Drop);
            }
            Action::AdmissionNeeded { sync_id } => {
                self.updates.push(HostUpdate::AdmissionNeeded { sync_id });
            }
            Action::IdentityNeeded { .. } => self.updates.push(HostUpdate::IdentityNeeded),
            Action::Recovery(update) => {
                self.recovered(db, &update, now)?;
                self.updates.push(HostUpdate::Recovery(update));
            }
            Action::JoinFailed { error, .. } => self.updates.push(HostUpdate::JoinFailed(error)),
            Action::Pairing { pairing, update } => {
                self.joined(db, pairing, &update, now)?;
                self.updates.push(HostUpdate::Pairing { pairing, update });
            }
            Action::StoreBatch { device_id, .. } => {
                self.keep(db, action)?;
                // It may hold what only this file had.
                if db.left_device_ids()?.contains(&device_id) {
                    events.push(self.core_state(db)?);
                }
            }
            other => self.keep(db, other)?,
        }
        Ok(events)
    }

    /// Keeps what an action gives to keep: in the sync tables, the state row, or the key store.
    fn keep(&mut self, db: &mut Database, action: Action) -> Result<()> {
        match action {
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
                sent,
                ..
            } => self.record_own(db, chain, (object, sent), transactions)?,
            Action::OwnBatchesSent { batches, sent, .. } => {
                let changes: Vec<_> = batches
                    .into_iter()
                    .map(|(device, number)| SyncChange::MayBeStored {
                        device,
                        number,
                        may_be_stored: sent,
                    })
                    .collect();
                db.write_sync(&changes)?;
            }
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
            Action::JoinTarget { target, .. } => {
                self.state.target = Some(target);
                self.state.recovering = false;
                keep_state(db, &self.state)?;
            }
            Action::SnapshotTried { .. } => {
                self.state.snapshot_tried = true;
                keep_state(db, &self.state)?;
            }
            Action::RemovedWork {
                device_id, work, ..
            } => {
                self.state.removed_work.insert(device_id, work);
                keep_state(db, &self.state)?;
            }
            Action::RelayFaults {
                device_id, faults, ..
            } => {
                match faults {
                    Some(faults) => self.state.relay_faults.insert(device_id, faults),
                    None => self.state.relay_faults.remove(&device_id),
                };
                keep_state(db, &self.state)?;
            }
            Action::GaveUpAt { times, .. } => {
                self.state.gave_up_at = times;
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
        (object, sent): (Vec<u8>, bool),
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
                    may_be_stored: sent,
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
    /// `frontier`, encrypted as a stream under `key`, uploaded as a blob. One larger than this
    /// device would take, by either size its header gives, is not uploaded: devices with the same
    /// option could not start from it, and the relay deletes the batches it covers.
    fn make_snapshot(
        &mut self,
        db: &Database,
        sync_id: SyncId,
        snapshot_id: SnapshotId,
        frontier: &BTreeMap<DeviceId, u64>,
        key: &ContentKey,
    ) -> Option<Event<'static>> {
        let not_made = |too_large| Event::SnapshotNotMade {
            sync_id,
            snapshot_id,
            too_large,
        };
        let largest = self.options.max_snapshot_bytes;
        let (plaintext, content) = match self.snapshot_content(db, frontier, largest) {
            Ok(Some(made)) => made,
            Ok(None) => return Some(not_made(true)),
            Err(_) => return Some(not_made(false)),
        };
        let Ok(stream) = encrypt_stream(&key.0, &plaintext.0, self.padding_minimum, &OsRandom)
        else {
            return Some(not_made(false));
        };
        let size = stream.len() as u64;
        if size > largest {
            return Some(not_made(true));
        }
        let address: [u8; 32] = Sha256::digest(&stream).into();
        let pending = Pending::Made {
            snapshot_id,
            address,
            size,
            content,
        };
        let blob = Blob::Put {
            bytes: stream,
            snapshot: true,
        };
        (!self.request_blob(sync_id, address, blob, pending)).then_some(not_made(false))
    }

    /// The core's log at `frontier` as the stream holds it, compressed when that makes the
    /// stream smaller, and its form. It is wiped from memory when dropped, and each buffer it
    /// outgrows too. `None` when it, or its stream, is larger than `largest`: the log is read no
    /// further than that.
    fn snapshot_content(
        &self,
        db: &Database,
        frontier: &BTreeMap<DeviceId, u64>,
        largest: u64,
    ) -> Result<Option<(Wiping, ContentForm)>> {
        if self.options.compress_before_encryption {
            let writer = ContentWriter::new(Wiping::default());
            let Some(writer) = export_up_to(db, frontier, writer, largest)? else {
                return Ok(None);
            };
            let (stored, form) = writer
                .finish()
                .map_err(|_| storage("a snapshot's content is not written"))?;
            // What the stream pads: the content after its length.
            let padded = |length: u64| padded_length(8 + length, self.padding_minimum);
            if padded(stored.0.len() as u64) < padded(form.size) {
                return Ok(Some((stored, form)));
            }
            if padded(form.size).is_none_or(|stream| stream > largest) {
                return Ok(None);
            }
        }
        // Read again when compressing gained nothing, so that both forms are never in memory.
        let Some(plain) = export_up_to(db, frontier, Wiping::default(), largest)? else {
            return Ok(None);
        };
        let form = ContentForm {
            compression: Compression::PLAIN,
            size: plain.0.len() as u64,
        };
        Ok(Some((plain, form)))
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
                content,
            } => match answer {
                BlobAnswer::Done => Event::SnapshotMade {
                    sync_id,
                    snapshot_id,
                    address,
                    size,
                    content,
                },
                _ => Event::SnapshotNotMade {
                    sync_id,
                    snapshot_id,
                    too_large: false,
                },
            },
            Pending::Load {
                snapshot_id,
                address,
                size,
                content,
                keys,
                load,
                compare,
            } => match answer {
                BlobAnswer::Bytes(bytes) => self.load_snapshot(
                    db,
                    sync_id,
                    snapshot_id,
                    bytes,
                    address,
                    size,
                    content,
                    &keys,
                    load,
                    &compare,
                )?,
                BlobAnswer::BrokenOff => not_loaded(sync_id, snapshot_id, NotLoaded::BrokenOff),
                _ => not_loaded(sync_id, snapshot_id, NotLoaded::Unreached),
            },
        };
        if matches!(event, Event::SnapshotCompared { .. }) {
            // What others hold, before the machine judges by it.
            self.give_core_state(db, now)?;
        }
        self.handle(db, event, now)
    }

    /// Takes a snapshot's content in as the database's starting log (8.4, "Using one"): its
    /// size and address checked, opened with the first key that opens it, and given to the core
    /// with the ids the machine gave, exactly. A database that holds
    /// anything (writes made here while it joins, batches taken in before) starts again on top
    /// of the content, as when the machine asks for that. Its own writes stay as they are, so
    /// what the machine was handed of them stays handed.
    #[allow(clippy::too_many_arguments)]
    fn load_snapshot(
        &mut self,
        db: &mut Database,
        sync_id: SyncId,
        snapshot_id: SnapshotId,
        bytes: Vec<u8>,
        address: [u8; 32],
        size: u64,
        form: ContentForm,
        keys: &[ContentKey],
        mut load: SnapshotLoad,
        compare: &BTreeSet<DeviceId>,
    ) -> Result<Event<'static>> {
        let not_loaded = |reason| not_loaded(sync_id, snapshot_id, reason);
        if bytes.len() as u64 != size || <[u8; 32]>::from(Sha256::digest(&bytes)) != address {
            return Ok(not_loaded(NotLoaded::WrongBytes));
        }
        // No key opening it may pass: on a forked list the other key may come later.
        let Some(stream) = keys
            .iter()
            .find_map(|key| decrypt_stream(&key.0, &bytes).ok().map(Zeroizing::new))
        else {
            return Ok(not_loaded(NotLoaded::NoKey));
        };
        // A snapshot may be 1 GiB: its two forms are in memory together no longer than needed.
        drop(bytes);
        let Ok(mut content) = ContentReader::new(form, &stream) else {
            return Ok(not_loaded(NotLoaded::Refused));
        };
        if !compare.is_empty() {
            return match db.compare_snapshot(&mut content, &load, compare) {
                Ok(compared) => {
                    db.log_sync_warning(
                        "copied",
                        "a snapshot holds changes that another copy of the database made with \
                         this device's keys: this one takes new keys",
                    );
                    Ok(Event::SnapshotCompared {
                        sync_id,
                        snapshot_id,
                        compared,
                    })
                }
                Err(e) => Ok(not_loaded(why_refused(content.is_damaged(), &e))),
            };
        }
        load.restart |= !db.version_vector()?.is_empty() || db.quarantine_counts()?.0 > 0;
        let mut state = self.state.clone();
        state.started_broken = false;
        let mut frontier = BTreeMap::new();
        let loaded = db.load_snapshot_keeping(&mut content, &load, |given| {
            frontier.clone_from(&given);
            state.started_from = Some((snapshot_id, given));
            state.encode()
        });
        match loaded {
            Ok(_) => {
                self.state = state;
                Ok(Event::SnapshotLoaded {
                    sync_id,
                    snapshot_id,
                    frontier,
                    version_vector: db.version_vector()?,
                })
            }
            Err(e) => Ok(not_loaded(why_refused(content.is_damaged(), &e))),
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
        // What is set aside first: the machine judges by it what the core held back.
        Ok([
            self.core_state(db)?,
            Event::Applied {
                sync_id,
                version_vector: db.version_vector()?,
                refused,
            },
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

    /// Gives the core a cut-off. One on this device's own id moves the core to a new id; new keys
    /// follow after this call's actions (`SyncHost::after`).
    fn cut_off(
        &self,
        db: &mut Database,
        sync_id: SyncId,
        device_id: DeviceId,
        last_write: Option<u64>,
    ) -> Result<Vec<Event<'static>>> {
        let is_own = db.own_device_ids()?.contains(&device_id);
        let transactions = db.cutoff(device_id, last_write)?.quarantined;
        let mut events = Vec::new();
        // What was cut off under an own id moves under the new keys, or is told of then.
        if transactions > 0 && !is_own {
            events.push(Event::SetAside {
                sync_id,
                transactions,
            });
        }
        events.push(self.core_state(db)?);
        Ok(events)
    }

    /// The machine's [`Event::CoreState`] from what the core holds now.
    pub(super) fn core_state(&self, db: &Database) -> Result<Event<'static>> {
        let sync_id = self.sync_id.ok_or_else(|| storage("no database syncs"))?;
        let (quarantined, refused) = db.quarantine_counts()?;
        Ok(Event::CoreState {
            sync_id,
            version_vector: db.version_vector()?,
            schema: u64::from(db.schema_version()),
            quarantined,
            refused,
            set_aside: db.set_aside_from()?,
            copied: db.left_unsent()?,
            brought: db.brought_writes()?,
        })
    }
}

/// Keeps the snapshot headers sync gave, in place of those kept before.
fn keep_headers(db: &mut Database, headers: Vec<Vec<u8>>) -> Result<()> {
    let mut rows = Vec::new();
    for kept in headers {
        let header = SnapshotHeader::decode(&kept)
            .map_err(|_| storage("a snapshot header sync kept does not read"))?;
        rows.push((header.body().snapshot_id, kept));
    }
    db.write_sync(&[SyncChange::Snapshots(&rows)])
}

/// [`Event::SnapshotNotLoaded`].
fn not_loaded(sync_id: SyncId, snapshot_id: SnapshotId, reason: NotLoaded) -> Event<'static> {
    Event::SnapshotNotLoaded {
        sync_id,
        snapshot_id,
        reason,
    }
}

/// Writes the core's log at `frontier` to `out` and gives it back, or `None` as soon as the log
/// is longer than `largest` bytes.
fn export_up_to<W: Write>(
    db: &Database,
    frontier: &BTreeMap<DeviceId, u64>,
    out: W,
    largest: u64,
) -> Result<Option<W>> {
    let mut out = UpTo {
        out,
        left: largest,
        is_over: false,
    };
    match db.export_snapshot(frontier, &mut out) {
        Err(_) if out.is_over => Ok(None),
        Err(error) => Err(error),
        Ok(_) => Ok(Some(out.out)),
    }
}

/// Writes to `out`, and fails at the first write that would pass `left` bytes.
struct UpTo<W> {
    out: W,
    left: u64,
    is_over: bool,
}

impl<W: Write> Write for UpTo<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.left {
            self.is_over = true;
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        let written = self.out.write(bytes)?;
        self.left -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// A buffer for plaintext that leaves no copy behind as it grows: each buffer it outgrows is
/// wiped as it is let go, and the last when the buffer is dropped.
#[derive(Default)]
struct Wiping(Zeroizing<Vec<u8>>);

impl Write for Wiping {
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

/// Why the core refused a snapshot's content. It cannot tell a stream that does not decompress
/// (`is_damaged`) from storage that fails, and the device's own storage failing may pass; any other
/// refusal is the content's.
fn why_refused(is_damaged: bool, error: &cairndb_core::Error) -> NotLoaded {
    let is_storage = matches!(error.kind(), ErrorKind::Storage | ErrorKind::StorageFull);
    if is_storage && !is_damaged {
        NotLoaded::Storage
    } else {
        NotLoaded::Refused
    }
}

/// Logs that another copy of the whole machine uses this device's keys.
fn log_a_copy(db: &Database) {
    db.log_sync_warning(
        "copied",
        "another copy of the database sent changes with this device's keys: this one takes new keys",
    );
}
