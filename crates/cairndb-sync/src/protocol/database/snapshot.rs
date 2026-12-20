//! Snapshots in the protocol (`spec/sync.md` sections 8.2 to 8.4): the relay's current snapshot
//! fetched and checked, which snapshots count and the late transactions they make, making and
//! putting a snapshot (when enough became stable, when the relay needs one, when a device's
//! compacted frontier is no longer covered), joining from one after `snapshotRequired`, and
//! the compaction gate.
//!
//! The content of a snapshot and compaction itself are the core's: the machine asks for them
//! with [`Action::MakeSnapshot`], [`Action::LoadSnapshot`] and [`Action::CompactTo`], and tells
//! the core which snapshots make transactions late with [`Action::Late`].

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::RandomSource;

use super::{DatabaseSync, Requested};
use crate::batch::{Gatherer, HeldBatches, Link, OwnChain};
use crate::device_list::{DeviceId, Fingerprint, Hash};
use crate::protocol::codes::{ErrorCode, Handling};
use crate::protocol::events::{Action, ContentKey, FrontierBatch, KeptHeader, NewKeysReason};
use crate::protocol::message::{Body, Value};
use crate::protocol::status::Notice;
use crate::report::Stability;
use crate::snapshot::{
    Frontier, FrontierHeld, FrontierInputs, HeaderBody, SnapshotHeader, SnapshotId,
    choose_frontier, counts, frontier_held, frontier_writes, snapshot_key,
};

/// The most snapshot headers a database keeps: the current one, those that still count, and
/// those a compacted device keeps its late transactions quarantined for. Beyond, the oldest
/// that neither counts nor covers the compacted frontier is forgotten, then the oldest but the
/// current one. Fixed, not an option: it bounds memory and the headers kept with the caller,
/// and a newer snapshot covers at least what an older one did.
const MAX_KNOWN: usize = 16;

/// A snapshot's frontier as last write numbers, for the late rule.
type Writes = BTreeMap<DeviceId, u64>;

/// What a database holds of snapshots.
#[derive(Debug, Default)]
pub(super) struct Snapshots {
    /// Headers read and checked (their sync id, and their signature with the signer's keys),
    /// in the order read.
    known: Vec<SnapshotHeader>,
    /// The relay's current snapshot, as last read.
    current: Option<SnapshotId>,
    /// The hash of its header's body: headers are told apart by it, not by snapshot id alone.
    current_key: Option<Hash>,
    /// A header the relay sent whose signer's entry is not held yet: read again once it comes.
    unread: Option<Vec<u8>>,
    /// `fetchSnapshot` is due.
    fetch_due: bool,
    /// The frontiers last given with [`Action::Late`].
    late: Vec<Writes>,
    /// The snapshot this device started from (8.4, "Using one").
    started: Option<Started>,
    /// A snapshot's content asked for with [`Action::MakeSnapshot`].
    making: Option<Making>,
    /// Content made: the header is signed at the next chance and put.
    made: Option<(Making, [u8; 32], u64)>,
    /// A signed header to put, and whether its `putSnapshot` went.
    putting: Option<(SnapshotHeader, bool)>,
    /// `snapshotRequired` came for batches asked for.
    required: Option<Required>,
    /// A snapshot's content asked for with [`Action::LoadSnapshot`].
    /// With its header's key, and whether it starts this device again.
    loading: Option<(SnapshotId, Hash, bool)>,
    /// The relay has no current snapshot and has deleted batches: a current device must make
    /// one (8.4, "When").
    null_required: bool,
    /// The current snapshot names, at a number this device holds, another hash: it must make
    /// one at least this high (8.4, "Counts").
    fork_floor: Option<BTreeMap<DeviceId, u64>>,
    /// Exchanges ended while the snapshot `snapshotRequired` named waits for its heads.
    required_waits: u64,
    /// The headers (by body hash) that have counted on this device, kept with the caller: only
    /// they keep late transactions quarantined for a compacted frontier (8.3).
    counted: BTreeSet<Hash>,
    /// Snapshots already reported for a hash that differs.
    forks_noticed: BTreeSet<Hash>,
    /// Snapshots this device does not take: their content was refused, or this device is not
    /// joining. `snapshotRequired` naming one fetches nothing more.
    not_taken: BTreeSet<SnapshotId>,
    /// The frontier the core compacted to (8.3).
    pub(super) compacted: BTreeMap<DeviceId, FrontierBatch>,
    /// Transactions and sealed bytes of the batches held, taken in or sealed in this run, for
    /// "When" (8.4); a batch held from before counts its writes.
    sizes: BTreeMap<(DeviceId, u64), (u64, u64)>,
    /// This device's own batches: hash and last write, from the chains recorded.
    pub(super) own: BTreeMap<(DeviceId, u64), (Hash, u64)>,
    /// After a snapshot was not made, "When" counts from its frontier.
    tried: BTreeMap<DeviceId, u64>,
    /// Whether making, the compaction gate and the duties are to be looked at again.
    check_due: bool,
    /// Not before this time are batches fetched again (`snapshotRequired` with no snapshot).
    batches_after: u64,
    /// What the core holds quarantined for `schemaMismatch` (8.3).
    pub(super) schema_mismatch: u64,
    /// What [`Action::Stable`] last said.
    told_stable: Option<(Writes, bool)>,
}

/// The snapshot a device started from.
#[derive(Debug)]
struct Started {
    id: SnapshotId,
    key: Hash,
    signer: Fingerprint,
    frontier: Frontier,
    writes: Writes,
    /// A batch after its frontier did not chain to it (`forkSuspected`): it counts no more.
    broken: bool,
}

/// A snapshot whose content is being made.
#[derive(Clone, Debug)]
struct Making {
    id: SnapshotId,
    frontier: Frontier,
    epoch: u32,
}

/// What `snapshotRequired` named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Required {
    /// The current snapshot, to fetch and judge.
    Snapshot(SnapshotId),
    /// One judged and taken: loading.
    Loading,
}

/// The batches a device holds for the snapshot rules: those taken in, its own (from the chains
/// recorded), and those named by the snapshot it started from.
struct Holding<'a> {
    sync: &'a DatabaseSync,
}

impl HeldBatches for Holding<'_> {
    fn link(&self, device_id: &DeviceId, number: u64) -> Option<Link> {
        if let Some(link) = self.sync.held.get(&(*device_id, number)) {
            return Some(*link);
        }
        let made = |hash: Hash, last_write: u64| Link {
            hash,
            previous: [0; 32],
            first_write: 0,
            last_write,
            quarantined: false,
        };
        if let Some(&(hash, last_write)) = self.sync.snapshots.own.get(&(*device_id, number)) {
            return Some(made(hash, last_write));
        }
        if let Some(chain) = self.sync.chains.get(device_id)
            && chain.number == number
            && number > 0
        {
            return Some(made(chain.hash, chain.last_write));
        }
        let started = self.sync.snapshots.started.as_ref()?;
        match started.frontier.get(device_id) {
            Some(&(at, hash)) if at == number && !started.broken => {
                Some(made(hash, started.writes.get(device_id).copied()?))
            }
            _ => None,
        }
    }
}

impl DatabaseSync {
    fn holding(&self) -> Holding<'_> {
        Holding { sync: self }
    }

    /// The hash of batch `number` of `device_id` among the batches held for the snapshot rules.
    pub(super) fn held_hash(&self, device_id: DeviceId, number: u64) -> Option<Hash> {
        self.holding()
            .link(&device_id, number)
            .map(|link| link.hash)
    }

    /// The relay's current snapshot, unless its signer was removed: the relay then has none
    /// (8.4, "Upload").
    fn current_header(&self) -> Option<&SnapshotHeader> {
        self.relay_current()
            .filter(|header| self.list.state().is_current(&header.body().signer))
    }

    /// The header the relay last served as current.
    fn relay_current(&self) -> Option<&SnapshotHeader> {
        self.snapshots.current_key.and_then(|key| self.header(&key))
    }

    fn header(&self, key: &Hash) -> Option<&SnapshotHeader> {
        self.snapshots
            .known
            .iter()
            .find(|header| header.hash() == *key)
    }

    /// Whether this device holds every entry `header` names as heads: a snapshot is judged
    /// with at least what its signer held (8.4, "Counts").
    fn heads_held(&self, header: &SnapshotHeader) -> bool {
        header
            .body()
            .heads
            .iter()
            .all(|head| self.list.entry(head).is_some())
    }

    /// The snapshots that count on this device, with their frontiers as last write numbers.
    fn counting(&self) -> Vec<(&SnapshotHeader, Writes)> {
        let holding = self.holding();
        let state = self.list.state();
        self.snapshots
            .known
            .iter()
            .filter(|header| self.heads_held(header))
            .filter(|header| {
                counts(
                    &header.body().signer,
                    &header.body().frontier,
                    state,
                    &holding,
                )
            })
            .filter_map(|header| {
                Some((header, frontier_writes(&header.body().frontier, &holding)?))
            })
            .collect()
    }

    /// Whether a snapshot that counts covers the compacted frontier (8.3).
    fn compacted_covered(&self, counting: &[(&SnapshotHeader, Writes)]) -> bool {
        self.snapshots.compacted.is_empty()
            || counting
                .iter()
                .any(|(header, _)| covers(&header.body().frontier, &self.snapshots.compacted))
    }

    /// The frontiers of the late rule: those of the snapshots that count, and, while no
    /// snapshot that counts covers the compacted frontier, those of the snapshots that covered
    /// it, so that the late transactions stay quarantined (8.3).
    fn late_frontiers(&self) -> Vec<Writes> {
        let counting = self.counting();
        let mut frontiers: Vec<Writes> =
            counting.iter().map(|(_, writes)| writes.clone()).collect();
        if !self.compacted_covered(&counting) {
            let holding = self.holding();
            let mut any = false;
            for header in &self.snapshots.known {
                if self.snapshots.counted.contains(&header.hash())
                    && covers(&header.body().frontier, &self.snapshots.compacted)
                    && let Some(writes) = frontier_writes(&header.body().frontier, &holding)
                {
                    frontiers.push(writes);
                    any = true;
                }
            }
            if !any {
                frontiers.push(
                    self.snapshots
                        .compacted
                        .iter()
                        .map(|(id, batch)| (*id, batch.last_write))
                        .collect(),
                );
            }
        }
        frontiers.sort();
        frontiers.dedup();
        frontiers
    }

    /// After the list, the batches held or the snapshots known changed: gives the caller the
    /// frontiers of the late rule if they changed, or with `all` if any snapshot is known
    /// ([`Action::Late`]); reports a current snapshot whose frontier names, at a number held,
    /// another hash, and takes on the duty to make one (8.4, "Counts").
    pub(super) fn give_late(&mut self, all: bool, out: &mut Vec<Action>) {
        if self.snapshots.known.is_empty() && self.snapshots.compacted.is_empty() {
            return;
        }
        let counted: Vec<Hash> = self
            .counting()
            .iter()
            .map(|(header, _)| header.hash())
            .filter(|key| !self.snapshots.counted.contains(key))
            .collect();
        if !counted.is_empty() {
            self.snapshots.counted.extend(counted);
            self.keep_headers(out);
        }
        let frontiers = self.late_frontiers();
        if all || frontiers != self.snapshots.late {
            out.push(Action::Late {
                sync_id: self.sync_id,
                frontiers: frontiers.clone(),
            });
            self.snapshots.late = frontiers;
            self.snapshots.check_due = true;
        }
        // Only a device that holds a batch at every number of the frontier judges it (8.4).
        let holding = self.holding();
        let current = self
            .current_header()
            .filter(|header| {
                let frontier = &header.body().frontier;
                frontier
                    .iter()
                    .all(|(id, (n, _))| holding.link(id, *n).is_some())
                    && frontier_held(frontier, &holding) == FrontierHeld::Differs
            })
            .map(|header| {
                let body = header.body();
                let floor = body.frontier.iter().map(|(id, (n, _))| (*id, *n)).collect();
                (header.hash(), body.signer, floor)
            });
        let sound = self.current_header().is_some_and(|header| {
            frontier_held(&header.body().frontier, &self.holding()) == FrontierHeld::All
        });
        if sound {
            // The current snapshot counts here: no fork duty is left.
            self.snapshots.fork_floor = None;
        }
        if let Some((id, signer, floor)) = current
            && self.snapshots.forks_noticed.insert(id)
        {
            self.notice(Notice::ForkSuspected { device: signer });
            if self.is_current_device() {
                self.snapshots.fork_floor = Some(floor);
                self.snapshots.check_due = true;
            }
        }
    }

    /// Whether a transaction is late under the frontiers last given ([`Action::Late`]).
    pub(super) fn is_late_now(&self, transaction: &[u8]) -> bool {
        if self.snapshots.late.is_empty() {
            return false;
        }
        crate::batch::span_and_saw(transaction).is_some_and(|(span, saw)| {
            self.snapshots.late.iter().any(|frontier| {
                crate::snapshot::is_late(&span.device_id, span.first, &saw, frontier)
            })
        })
    }

    /// The relay's heads name a current snapshot (or none) other than the one held: it is
    /// fetched.
    pub(super) fn snapshot_named(&mut self, named: Option<SnapshotId>) {
        if named != self.snapshots.current {
            self.snapshots.fetch_due = true;
        }
    }

    /// Records the size of a batch taken in or sealed, for "When" (8.4).
    pub(super) fn snapshot_sizes(
        &mut self,
        device_id: DeviceId,
        number: u64,
        transactions: usize,
        bytes: usize,
    ) {
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        self.snapshots
            .sizes
            .insert((device_id, number), (count(transactions), count(bytes)));
    }

    /// The connection closed: a `putSnapshot` or `fetchSnapshot` in flight is lost, and goes
    /// again.
    pub(super) fn snapshot_connection_closed(&mut self) {
        if let Some((_, sent)) = &mut self.snapshots.putting {
            *sent = false;
        }
        if matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
            self.snapshots.fetch_due = true;
        }
    }

    /// The exchange ended: making, the compaction gate and the duties are looked at again.
    pub(super) fn snapshot_exchange_ended(&mut self) {
        self.snapshots.check_due = true;
        // A snapshot whose heads do not come within three exchanges is not taken: batches are
        // fetched again, and the relay says again what it needs (6.8, 8.4).
        if matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
            self.snapshots.required_waits += 1;
            if self.snapshots.required_waits >= 3 {
                self.snapshots.required = None;
                self.snapshots.required_waits = 0;
                self.batches_due = true;
            }
        } else {
            self.snapshots.required_waits = 0;
        }
    }

    /// Whether a snapshot request or reply waits, so the exchange is not over.
    pub(super) fn snapshot_busy(&self) -> bool {
        self.snapshots.fetch_due
            || self
                .snapshots
                .putting
                .as_ref()
                .is_some_and(|(_, sent)| !sent)
    }

    /// Whether batches may be fetched: not while a snapshot is judged or loaded after
    /// `snapshotRequired`, nor before the time it gave to ask again.
    pub(super) fn batches_allowed(&self, now: u64) -> bool {
        self.snapshots.required.is_none() && now >= self.snapshots.batches_after
    }

    /// When fetching batches may go again after `snapshotRequired` with no snapshot.
    pub(super) fn snapshot_wakes_at(&self) -> Option<u64> {
        (self.snapshots.batches_after > 0).then_some(self.snapshots.batches_after)
    }

    /// The next snapshot request: `fetchSnapshot`, then a header to put.
    pub(super) fn snapshot_request(&mut self) -> Option<(Body, Requested)> {
        let sync_id = self.sync_id;
        if self.snapshots.fetch_due {
            self.snapshots.fetch_due = false;
            return Some((Body::FetchSnapshot { sync_id }, Requested::Snapshot));
        }
        None
    }

    /// The `putSnapshot` of a header signed and not sent yet.
    pub(super) fn put_snapshot_request(&mut self) -> Option<(Body, Requested)> {
        let (header, sent) = self.snapshots.putting.as_mut()?;
        if *sent {
            return None;
        }
        *sent = true;
        let body = Body::PutSnapshot {
            sync_id: self.sync_id,
            header: header.encode(),
        };
        Some((body, Requested::PutSnapshot))
    }

    /// Keeps `header` among the snapshots known, and the headers kept with the caller. A
    /// header of the snapshot this device started from under another body is not kept.
    fn keep_header(&mut self, header: SnapshotHeader, out: &mut Vec<Action>) {
        let key = header.hash();
        let started = self.snapshots.started.as_ref();
        if self.header(&key).is_some()
            || started.is_some_and(|s| s.id == header.body().snapshot_id && s.key != key)
        {
            return;
        }
        self.snapshots.known.push(header);
        if self.snapshots.known.len() > MAX_KNOWN {
            self.evict_headers();
        }
        self.keep_headers(out);
    }

    /// Forgets headers past [`MAX_KNOWN`]: first the oldest that neither counts nor has
    /// counted, then one whose frontier a kept header that counts reaches for every id. The
    /// current header and the one this device started from stay, and so does any other that
    /// counts: the relay decides the order headers come in, so age decides nothing among them.
    fn evict_headers(&mut self) {
        while self.snapshots.known.len() > MAX_KNOWN {
            let counting: Vec<(Hash, Frontier)> = self
                .counting()
                .iter()
                .map(|(header, _)| (header.hash(), header.body().frontier.clone()))
                .collect();
            let pinned = |key: &Hash| {
                Some(*key) == self.snapshots.current_key
                    || self
                        .snapshots
                        .started
                        .as_ref()
                        .is_some_and(|s| s.key == *key)
            };
            let keys: Vec<Hash> = self
                .snapshots
                .known
                .iter()
                .map(SnapshotHeader::hash)
                .collect();
            let unused = keys.iter().position(|key| {
                !pinned(key)
                    && !self.snapshots.counted.contains(key)
                    && !counting.iter().any(|(k, _)| k == key)
            });
            let dominated = || {
                self.snapshots
                    .known
                    .iter()
                    .zip(&keys)
                    .position(|(header, key)| {
                        !pinned(key)
                            && counting.iter().any(|(other, frontier)| {
                                other != key && reaches(frontier, &header.body().frontier)
                            })
                    })
            };
            let Some(place) = unused.or_else(dominated) else {
                break;
            };
            let key = keys[place];
            self.snapshots.counted.remove(&key);
            self.snapshots.known.remove(place);
        }
    }

    fn keep_headers(&self, out: &mut Vec<Action>) {
        out.push(Action::Snapshots {
            sync_id: self.sync_id,
            headers: self
                .snapshots
                .known
                .iter()
                .map(|header| KeptHeader {
                    header: header.encode(),
                    counted: self.snapshots.counted.contains(&header.hash()),
                })
                .collect(),
        });
    }

    /// The relay's `snapshot`: its current header, or none.
    pub(crate) fn on_snapshot(&mut self, header: Option<Vec<u8>>, now: u64, out: &mut Vec<Action>) {
        let Some(bytes) = header else {
            self.snapshots.current = None;
            self.snapshots.current_key = None;
            if matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
                // The relay named a snapshot, then has none: as `snapshotRequired` with null.
                self.snapshots.required = None;
                self.no_snapshot_to_take(now);
            }
            return;
        };
        let Some(header) = self.read_header(&bytes) else {
            return;
        };
        self.snapshots.current = Some(header.body().snapshot_id);
        self.snapshots.current_key = Some(header.hash());
        // Heads it names that this device lacks are fetched first (8.4, "Counts").
        for head in &header.body().heads {
            if self.list.entry(head).is_none() {
                self.want_head(*head, header.body().signer);
            }
        }
        let frontier = header.body().frontier.clone();
        self.keep_header(header, out);
        self.give_late(false, out);
        // "When" counts from the current snapshot: sizes below it are not needed. Only a
        // current signer's snapshot prunes, so a removed device's keys cannot make this device
        // forget its own batches.
        if self.current_header().is_some() {
            self.prune_sizes(&frontier);
        }
        self.judge_when_ready(now, out);
    }

    /// Judges the snapshot `snapshotRequired` named once its header is read and every entry its
    /// `heads` names is held (8.4, "Counts").
    fn judge_when_ready(&mut self, now: u64, out: &mut Vec<Action>) {
        let Some(Required::Snapshot(id)) = self.snapshots.required else {
            return;
        };
        if let Some(header) = self.relay_current()
            && header.body().snapshot_id == id
            && self.heads_held(header)
        {
            self.judge_required(header.hash(), now, out);
        }
    }

    /// Reads a header the relay sent: of this database, and signed by the keys of the device
    /// it names. One whose signer's entry is not held waits for the entries.
    fn read_header(&mut self, bytes: &[u8]) -> Option<SnapshotHeader> {
        let header = match SnapshotHeader::decode(bytes) {
            Ok(header) if header.body().sync_id == self.sync_id => header,
            Ok(_) => {
                self.set_error("malformed", None, None);
                return None;
            }
            Err(error) => {
                self.set_error(error.name(), None, None);
                return None;
            }
        };
        let Some(keys) = self.list.public_keys(&header.body().signer) else {
            self.snapshots.unread = Some(bytes.to_vec());
            self.entries_due = true;
            return None;
        };
        if let Err(error) = header.verify(keys) {
            self.set_error(error.name(), None, None);
            return None;
        }
        Some(header)
    }

    /// After the list changed: a header that waited for its signer's entry is read again.
    pub(super) fn snapshot_after_list_change(&mut self, now: u64, out: &mut Vec<Action>) {
        if let Some(bytes) = self.snapshots.unread.take() {
            self.on_snapshot(Some(bytes), now, out);
        }
        self.judge_when_ready(now, out);
    }

    /// `snapshotRequired` for the batches asked for (8.4): with the current snapshot's id, it
    /// is fetched and judged; with none, a current device must make one, and any other waits
    /// and asks again.
    pub(crate) fn snapshot_required(&mut self, value: &Value, now: u64) {
        self.batches_due = false;
        match value {
            Value::Bytes(bytes) => {
                let Ok(id) = SnapshotId::try_from(bytes.as_slice()) else {
                    self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
                    return self.set_error("malformed", None, Some(self.snapshots.batches_after));
                };
                if self.snapshots.not_taken.contains(&id) {
                    self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
                    return self.set_error(
                        ErrorCode::SnapshotRequired.name(),
                        Some(ErrorCode::SnapshotRequired),
                        Some(self.snapshots.batches_after),
                    );
                }
                self.snapshots.required = Some(Required::Snapshot(id));
                self.snapshots.fetch_due = true;
            }
            _ => self.no_snapshot_to_take(now),
        }
    }

    /// The relay deleted batches this device asks for and has no snapshot to give.
    fn no_snapshot_to_take(&mut self, now: u64) {
        if self.is_current_device() && self.target.is_none() {
            self.snapshots.null_required = true;
            self.snapshots.check_due = true;
        }
        self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
        self.set_error(
            ErrorCode::SnapshotRequired.name(),
            Some(ErrorCode::SnapshotRequired),
            Some(self.snapshots.batches_after),
        );
    }

    /// Judges the snapshot `snapshotRequired` named, once its header is read (8.4, "Using
    /// one"): its signer must be current; a device that is not joining takes it only if its
    /// frontier is at or below what it sealed for its own ids and every batch the frontier
    /// names that it holds has the frontier's hash (batches of other ids it holds beyond the
    /// frontier stay), and then starts again from it. Taken, its content is asked for.
    fn judge_required(&mut self, header_key: Hash, now: u64, out: &mut Vec<Action>) {
        let Some(header) = self.header(&header_key).cloned() else {
            return;
        };
        let body = header.body();
        let id = body.snapshot_id;
        if !self.list.state().is_current(&body.signer) {
            self.notice(Notice::ForkSuspected {
                device: body.signer,
            });
            self.snapshots.required = None;
            self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
            return;
        }
        if self.target.is_none() {
            let number = |id: &DeviceId| body.frontier.get(id).map_or(0, |(n, _)| *n);
            let sealed = |id: &DeviceId| self.chains.get(id).map_or(0, |chain| chain.number);
            // Batches of other ids it holds beyond the frontier stay: they are checked
            // against the content's, and kept (`spec/storage.md` section 5.9).
            let behind = self.own_ids.iter().any(|id| number(id) > sealed(id))
                // A batch it holds, or sealed, under another hash: another history.
                || frontier_held(&body.frontier, &self.holding()) == FrontierHeld::Differs;
            if behind {
                self.notice(Notice::ForkSuspected {
                    device: body.signer,
                });
                self.snapshots.required = None;
                self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
                return;
            }
        }
        // Its content is opened in memory: one larger than the app allows is not taken.
        if body.size > self.options.max_snapshot_bytes {
            self.not_taken(id, "tooLarge");
            self.snapshots.required = None;
            self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
            return;
        }
        // A forked device list can start one epoch number twice, with two keys (6.5): the
        // header does not say which, so the caller tries each.
        let keys: Vec<ContentKey> = self
            .keys
            .of_epoch(body.epoch)
            .map(|key| ContentKey(snapshot_key(key, &self.sync_id, body.epoch, &id)))
            .collect();
        if keys.is_empty() {
            // Its epoch's key comes with the grants; judged again when the relay names it.
            self.grants_due = true;
            self.snapshots.required = None;
            self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
            return;
        }
        self.snapshots.required = Some(Required::Loading);
        let restart = self.target.is_none();
        self.snapshots.loading = Some((id, header_key, restart));
        out.push(Action::LoadSnapshot {
            sync_id: self.sync_id,
            snapshot_id: id,
            address: body.address,
            size: body.size,
            keys,
            ids: body.frontier.keys().copied().collect(),
            compacted: self.options.compaction,
            restart,
        });
    }

    /// The caller took the snapshot's content in (8.4, "Using one"): the batch vector starts
    /// at its frontier, and the batches after it are fetched, each checked against the
    /// frontier's hash. A device that started again drops what it was handed and not sealed.
    pub(crate) fn snapshot_loaded(
        &mut self,
        id: SnapshotId,
        version_vector: &BTreeMap<DeviceId, u64>,
        out: &mut Vec<Action>,
    ) {
        let Some((_, key, restart)) = self
            .snapshots
            .loading
            .filter(|(loading, ..)| *loading == id)
        else {
            return;
        };
        self.snapshots.loading = None;
        self.snapshots.required = None;
        if restart {
            // Started again: the own transactions handed and not sealed were made again on
            // top of the content, so the caller hands them anew.
            self.gatherer =
                Gatherer::new(self.options.gather()).expect("checked by `Connection::new`");
            self.unsealed.clear();
        }
        // Other headers of this id are not the one taken in, and are forgotten with the caller
        // too, so that at a restart the id names this header alone.
        self.snapshots
            .known
            .retain(|header| header.body().snapshot_id != id || header.hash() == key);
        self.keep_headers(out);
        self.start_from(key, version_vector);
        for (id, &n) in version_vector {
            let held = self.core_vector.entry(*id).or_insert(0);
            *held = (*held).max(n);
        }
        self.batches_due = true;
        self.reports.wanted = true;
        self.give_late(false, out);
        self.end_joining_when_caught_up();
    }

    /// Starts the batch vector at the frontier of the header `key`, the content the core holds.
    fn start_from(&mut self, key: Hash, version_vector: &BTreeMap<DeviceId, u64>) {
        let Some(header) = self.header(&key) else {
            return;
        };
        let (id, signer) = (header.body().snapshot_id, header.body().signer);
        let frontier = header.body().frontier.clone();
        let writes = frontier
            .keys()
            .map(|id| (*id, version_vector.get(id).copied().unwrap_or(0)))
            .collect();
        for (device_id, (number, _)) in &frontier {
            for vector in [&mut self.processed, &mut self.fetched] {
                let at = vector.entry(*device_id).or_insert(0);
                *at = (*at).max(*number);
            }
        }
        self.snapshots.started = Some(Started {
            id,
            key,
            signer,
            frontier,
            writes,
            broken: false,
        });
    }

    /// The caller could not take the snapshot in. A failure that may pass is asked again
    /// later; a content refused is never downloaded again, since its signer is at fault or
    /// this app is too old for it, and the app is told.
    pub(crate) fn snapshot_not_loaded(&mut self, id: SnapshotId, refused: bool, now: u64) {
        if self
            .snapshots
            .loading
            .is_some_and(|(loading, ..)| loading == id)
        {
            self.snapshots.loading = None;
            self.snapshots.required = None;
            self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
            if refused {
                self.not_taken(id, "refused");
            }
        }
    }

    /// Takes the snapshot `id` no more, and tells the app why.
    fn not_taken(&mut self, id: SnapshotId, reason: &'static str) {
        self.snapshots.not_taken.insert(id);
        self.notice(Notice::SnapshotNotTaken {
            snapshot_id: id,
            reason,
        });
    }

    /// A batch after the frontier of the snapshot this device started from must chain to it
    /// and continue its writes (8.4, "Counts"). Otherwise the relay shows another history:
    /// `forkSuspected`, the snapshot counts no more, and the database stops.
    pub(super) fn follows_start(&mut self, device_id: DeviceId, number: u64, link: &Link) -> bool {
        let Some(started) = &self.snapshots.started else {
            return true;
        };
        let Some(&(at, hash)) = started.frontier.get(&device_id) else {
            return true;
        };
        if at.checked_add(1) != Some(number) {
            return true;
        }
        let writes = started.writes.get(&device_id).copied().unwrap_or(0);
        if link.previous == hash && link.first_write == writes.saturating_add(1) {
            return true;
        }
        let signer = started.signer;
        if let Some(started) = &mut self.snapshots.started {
            started.broken = true;
        }
        self.notice(Notice::ForkSuspected { device: signer });
        self.stop_on_fork();
        false
    }

    /// The caller made the content asked for: the header is signed at the next chance.
    /// Content made for another id than the one asked for (one given up meanwhile) is dropped.
    pub(crate) fn snapshot_made(
        &mut self,
        id: SnapshotId,
        address: [u8; 32],
        size: u64,
        out: &mut Vec<Action>,
    ) {
        match self.snapshots.making.take_if(|making| making.id == id) {
            Some(making) => self.snapshots.made = Some((making, address, size)),
            None => self.drop_blob(address, out),
        }
    }

    /// Asks the caller to delete the content of a snapshot this device made and will not put.
    fn drop_blob(&self, address: [u8; 32], out: &mut Vec<Action>) {
        out.push(Action::DropBlob {
            sync_id: self.sync_id,
            address,
        });
    }

    /// The caller could not make it: "When" counts from its frontier, and a duty is tried
    /// again at the next exchange.
    pub(crate) fn snapshot_not_made(&mut self, id: SnapshotId) {
        if let Some(making) = self.snapshots.making.take_if(|making| making.id == id) {
            self.snapshots.tried = making
                .frontier
                .iter()
                .map(|(id, (n, _))| (*id, *n))
                .collect();
        }
    }

    /// The relay made this device's snapshot current.
    pub(crate) fn snapshot_stored(&mut self, out: &mut Vec<Action>) {
        let Some((header, _)) = self.snapshots.putting.take() else {
            return;
        };
        self.snapshots.current = Some(header.body().snapshot_id);
        self.snapshots.current_key = Some(header.hash());
        self.snapshots.null_required = false;
        self.snapshots.fork_floor = None;
        self.snapshots.tried.clear();
        self.prune_sizes(&header.body().frontier);
        self.keep_header(header, out);
        self.give_late(false, out);
        self.snapshots.check_due = true;
    }

    /// The relay refused this device's snapshot (8.4, "Upload"; section 13). After a retry
    /// code, a code to log in again, `unknownEpoch` or `unknownDevice`, the same header goes
    /// again once the hold is over, or the login, or the entries the relay lacks (sent first).
    /// Otherwise it is dropped, with its content's blob: after `snapshotConflict` the current
    /// one is fetched, after `gap` the relay's heads, and a duty is tried again at the next
    /// exchange, with a frontier the relay holds. Other errors go on as for any request.
    ///
    /// `snapshotConflict` naming this header's own snapshot means an earlier send of it was
    /// stored and its reply lost: it is taken as stored, and its content kept.
    pub(crate) fn snapshot_refused(
        &mut self,
        code: ErrorCode,
        value: &Value,
        out: &mut Vec<Action>,
    ) {
        if code == ErrorCode::SnapshotConflict
            && let Some((header, _)) = &self.snapshots.putting
            && matches!(value, Value::Bytes(id) if id[..] == header.body().snapshot_id[..])
        {
            self.snapshot_stored(out);
            return;
        }
        let Some((header, _)) = self.snapshots.putting.take() else {
            return;
        };
        let lacks_entry = matches!(code, ErrorCode::UnknownEpoch | ErrorCode::UnknownDevice);
        if lacks_entry || matches!(code.handling(), Handling::Retry | Handling::Login) {
            self.snapshots.putting = Some((header, false));
            if lacks_entry {
                self.send_entries_relay_lacks(out);
            }
            return;
        }
        if code != ErrorCode::BlobNotFound {
            self.drop_blob(header.body().address, out);
        }
        if code == ErrorCode::SnapshotConflict {
            // Another device made one: the duty to answer `snapshotRequired` is done.
            self.snapshots.null_required = false;
            self.snapshots.fetch_due = true;
        } else {
            if code == ErrorCode::Gap {
                self.heads_due = true;
            }
            self.snapshots.tried = header
                .body()
                .frontier
                .iter()
                .map(|(id, (n, _))| (*id, *n))
                .collect();
        }
        self.set_error(code.name(), Some(code), None);
    }

    /// Signs the header of content made, and looks at making, the compaction gate and the
    /// duties when due.
    ///
    /// # Errors
    ///
    /// The random source's error; what was due stays due.
    pub(super) fn snapshot_prepare<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        let epoch_now = self.keys.current(&self.list).map(|(epoch, _)| epoch);
        if let Some((_, address, _)) = self
            .snapshots
            .made
            .take_if(|(making, _, _)| Some(making.epoch) != epoch_now)
        {
            // The epoch changed since the content was made: it is made again under the new key.
            self.drop_blob(address, out);
            self.snapshots.check_due = true;
        }
        if let Some((header, _)) = self
            .snapshots
            .putting
            .take_if(|(header, sent)| !*sent && Some(header.body().epoch) != epoch_now)
        {
            self.drop_blob(header.body().address, out);
            self.snapshots.check_due = true;
        }
        if let Some((making, address, size)) = self.snapshots.made.take() {
            let body = HeaderBody {
                sync_id: self.sync_id,
                snapshot_id: making.id,
                previous: self
                    .current_header()
                    .map(|header| header.body().snapshot_id),
                heads: self.list.state().heads().iter().copied().collect(),
                frontier: making.frontier.clone(),
                epoch: making.epoch,
                address,
                size,
                signer: self.fingerprint,
            };
            match SnapshotHeader::sign(body, &self.device, random) {
                Ok(header) => self.snapshots.putting = Some((header, false)),
                Err(error) => {
                    self.snapshots.made = Some((making, address, size));
                    return Err(error);
                }
            }
        }
        if !std::mem::take(&mut self.snapshots.check_due) {
            return Ok(());
        }
        let stability = self.stability_now();
        self.compaction_gate(&stability, out);
        self.tell_stable(&stability, out);
        if let Err(error) = self.make_snapshot_if_due(&stability, random, out) {
            self.snapshots.check_due = true;
            return Err(error);
        }
        Ok(())
    }

    /// Asks for a snapshot's content when one must be made, or when enough became stable since
    /// the current one (8.3, 8.4 "When").
    fn make_snapshot_if_due<R: RandomSource + ?Sized>(
        &mut self,
        stability: &Stability<Fingerprint, DeviceId>,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if !self.may_make_snapshot() {
            return Ok(());
        }
        let counting = self.counting();
        let cover = !self.compacted_covered(&counting);
        let must = self.snapshots.null_required || self.snapshots.fork_floor.is_some() || cover;
        let current = self.current_header();
        let current_numbers: BTreeMap<DeviceId, u64> = current
            .map(|header| {
                header
                    .body()
                    .frontier
                    .iter()
                    .map(|(id, (n, _))| (*id, *n))
                    .collect()
            })
            .unwrap_or_default();
        let mut floor = current_numbers.clone();
        let raise = |floor: &mut BTreeMap<DeviceId, u64>, by: &BTreeMap<DeviceId, u64>| {
            for (id, &n) in by {
                let at = floor.entry(*id).or_insert(0);
                *at = (*at).max(n);
            }
        };
        if cover {
            let compacted = self
                .snapshots
                .compacted
                .iter()
                .map(|(id, b)| (*id, b.number))
                .collect();
            raise(&mut floor, &compacted);
        }
        if let Some(fork) = &self.snapshots.fork_floor {
            raise(&mut floor, fork);
        }
        let Some((epoch, key)) = self.keys.current(&self.list) else {
            return Ok(());
        };
        let key = key.clone();
        let ceiling = self.frontier_ceiling();
        let latest_settled = self.latest_settled_held();
        let own_ids = self.list.state().current_device_ids().clone();
        let inputs = FrontierInputs {
            stable: &stability.stable,
            own_ids: &own_ids,
            latest_settled: &latest_settled,
            floor: &floor,
            ceiling: &ceiling,
        };
        let Some(frontier) =
            choose_frontier(&inputs, |id, low, high| self.highest_known(id, low, high))
        else {
            return Ok(());
        };
        let numbers: BTreeMap<DeviceId, u64> =
            frontier.iter().map(|(id, (n, _))| (*id, *n)).collect();
        if frontier.is_empty() || (numbers == current_numbers && !must) {
            // Nothing beyond the current snapshot.
            return Ok(());
        }
        if !must {
            let mut since = current_numbers;
            raise(&mut since, &self.snapshots.tried);
            let (transactions, bytes) = self.sizes_between(&since, &numbers);
            if transactions <= self.options.snapshot_transactions
                && bytes <= self.options.snapshot_bytes
            {
                return Ok(());
            }
        }
        let Some(writes) = frontier_writes(&frontier, &self.holding()) else {
            return Ok(());
        };
        let mut id = [0; 16];
        random.fill_random(&mut id)?;
        let content_key = snapshot_key(&key, &self.sync_id, epoch, &id);
        self.snapshots.making = Some(Making {
            id,
            frontier,
            epoch,
        });
        out.push(Action::MakeSnapshot {
            sync_id: self.sync_id,
            snapshot_id: id,
            frontier: writes,
            key: ContentKey(content_key),
        });
        Ok(())
    }

    /// Whether this device may make a snapshot now: current and settled, joined, and with no
    /// other snapshot under way.
    fn may_make_snapshot(&self) -> bool {
        self.snapshots.making.is_none()
            && self.snapshots.made.is_none()
            && self.snapshots.putting.is_none()
            && self.snapshots.required.is_none()
            && self.target.is_none()
            && self.is_current_device()
            && self.lifecycle.is_settled()
            && !self.lifecycle.is_new_keys_needed()
    }

    /// The highest batch a frontier may name for each id: what the relay holds, and for a
    /// removed device's ids no more than its cut-off, the batches above it being set aside.
    fn frontier_ceiling(&self) -> BTreeMap<DeviceId, u64> {
        let mut ceiling = self
            .relay
            .as_ref()
            .map(|relay| relay.batch_heads.clone())
            .unwrap_or_default();
        for (id, cutoff) in self.list.state().cutoffs() {
            let at = ceiling.entry(*id).or_insert(0);
            *at = (*at).min(cutoff.number);
        }
        ceiling
    }

    /// The highest batch of `id` from `low` to `high` whose hash this device knows.
    fn highest_known(&self, id: DeviceId, low: u64, high: u64) -> Option<(u64, Hash)> {
        // Only a batch whose writes the core holds, none set aside: a frontier over writes set
        // aside would make every later transaction late (8.4, "Content").
        let core = self.core_vector.get(&id).copied().unwrap_or(0);
        let held = self
            .held
            .range((id, low)..=(id, high))
            .rev()
            .find(|(_, link)| !link.quarantined && link.last_write <= core)
            .map(|(&(_, n), link)| (n, link.hash));
        let own = self
            .snapshots
            .own
            .range((id, low)..=(id, high))
            .next_back()
            .map(|(&(_, n), &(hash, _))| (n, hash));
        let chain = self
            .chains
            .get(&id)
            .filter(|chain| (low..=high).contains(&chain.number))
            .map(|chain| (chain.number, chain.hash));
        let started = self.snapshots.started.as_ref().and_then(|started| {
            started
                .frontier
                .get(&id)
                .filter(|(n, _)| (low..=high).contains(n) && !started.broken)
                .copied()
        });
        [held, own, chain, started]
            .into_iter()
            .flatten()
            .max_by_key(|(n, _)| *n)
    }

    /// The transactions and sealed bytes of the batches above `from` and up to `to`, as far as
    /// their sizes are known.
    fn sizes_between(
        &self,
        from: &BTreeMap<DeviceId, u64>,
        to: &BTreeMap<DeviceId, u64>,
    ) -> (u64, u64) {
        let mut total = (0_u64, 0_u64);
        for (id, &top) in to {
            let low = from.get(id).copied().unwrap_or(0);
            if top <= low {
                continue;
            }
            let range = (*id, low + 1)..=(*id, top);
            let numbers: BTreeSet<u64> = self
                .snapshots
                .sizes
                .range(range.clone())
                .map(|(&(_, n), _)| n)
                .chain(self.held.range(range).map(|(&(_, n), _)| n))
                .collect();
            for number in numbers {
                // A batch whose size this run did not see counts its writes, and no bytes.
                let (transactions, bytes) = self
                    .snapshots
                    .sizes
                    .get(&(*id, number))
                    .copied()
                    .or_else(|| {
                        let link = self.held.get(&(*id, number))?;
                        let writes = link
                            .last_write
                            .saturating_sub(link.first_write)
                            .saturating_add(1);
                        Some((writes, 0))
                    })
                    .unwrap_or_default();
                total.0 = total.0.saturating_add(transactions);
                total.1 = total.1.saturating_add(bytes);
            }
        }
        total
    }

    /// Forgets the sizes and own hashes below a frontier the relay made current: "When" counts
    /// from it, and no later frontier names a batch below it.
    fn prune_sizes(&mut self, frontier: &Frontier) {
        for (id, (n, _)) in frontier {
            self.snapshots
                .sizes
                .retain(|(at, number), _| at != id || number > n);
        }
        // Own batches stay while a kept header names them or a later batch: one whose signer is
        // current, or that has counted.
        let state = self.list.state();
        let lowest = |id: &DeviceId| {
            self.snapshots
                .known
                .iter()
                .filter(|header| {
                    state.is_current(&header.body().signer)
                        || self.snapshots.counted.contains(&header.hash())
                })
                .filter_map(|header| header.body().frontier.get(id).map(|(n, _)| *n))
                .chain(frontier.get(id).map(|(n, _)| *n))
                .min()
                .unwrap_or(0)
        };
        let floors: BTreeMap<DeviceId, u64> = frontier.keys().map(|id| (*id, lowest(id))).collect();
        self.snapshots
            .own
            .retain(|(at, number), _| floors.get(at).is_none_or(|low| number >= low));
    }

    /// Tells the caller when the stable batches, as last write numbers, or whether a current
    /// device's latest settled report shows transactions quarantined, changed (7.10,
    /// "Deleting content"). Only a current device deletes content.
    fn tell_stable(&mut self, stability: &Stability<Fingerprint, DeviceId>, out: &mut Vec<Action>) {
        if !self.is_current_device() {
            return;
        }
        let holding = self.holding();
        let writes: Writes = stability
            .stable
            .iter()
            .filter(|(_, number)| **number > 0)
            .filter_map(|(id, number)| Some((*id, holding.link(id, *number)?.last_write)))
            .collect();
        let quarantined = self.settled_quarantined();
        let told = (writes, quarantined);
        if self.snapshots.told_stable.as_ref() != Some(&told) {
            out.push(Action::Stable {
                sync_id: self.sync_id,
                writes: told.0.clone(),
                quarantined: told.1,
            });
            self.snapshots.told_stable = Some(told);
        }
    }

    /// With compaction on, tells the caller how far the core may compact (8.3): up to the
    /// frontier of a snapshot that counts, and only batches stable by this device's own
    /// reports; never while transactions are quarantined for `schemaMismatch`.
    fn compaction_gate(
        &mut self,
        stability: &Stability<Fingerprint, DeviceId>,
        out: &mut Vec<Action>,
    ) {
        // After a restart, not before the core has said what it holds quarantined.
        if !self.options.compaction
            || !self.reports.core_known
            || self.snapshots.schema_mismatch > 0
        {
            return;
        }
        let holding = self.holding();
        let mut best: Option<BTreeMap<DeviceId, FrontierBatch>> = None;
        for (header, _) in self.counting() {
            let mut target = BTreeMap::new();
            for (id, (number, _)) in &header.body().frontier {
                let number = (*number).min(stability.stable.get(id).copied().unwrap_or(0));
                if number == 0 {
                    continue;
                }
                if let Some(link) = holding.link(id, number) {
                    target.insert(
                        *id,
                        FrontierBatch {
                            number,
                            last_write: link.last_write,
                        },
                    );
                }
            }
            let reaches = |target: &BTreeMap<DeviceId, FrontierBatch>| -> u64 {
                target.values().map(|b| b.number).sum()
            };
            if best
                .as_ref()
                .is_none_or(|best| reaches(&target) > reaches(best))
            {
                best = Some(target);
            }
        }
        let Some(target) = best else {
            return;
        };
        let compacted = &self.snapshots.compacted;
        let beyond = compacted
            .iter()
            .all(|(id, batch)| target.get(id).is_some_and(|at| at.number >= batch.number));
        if beyond && target != *compacted && !target.is_empty() {
            self.snapshots.compacted = target.clone();
            out.push(Action::CompactTo {
                sync_id: self.sync_id,
                frontier: target,
            });
        }
    }

    /// The core found one of this device's own transactions late (8.4): new keys (7.9).
    pub(crate) fn own_transaction_late(&mut self) {
        self.needs_new_keys(NewKeysReason::Late);
    }

    /// Restores the chains of own batches: the last of each device id is its chain, and every
    /// one kept gives the hash and last write of that own batch.
    pub(super) fn restore_chains(&mut self, chains: Vec<OwnChain>) {
        for chain in chains {
            if chain.number > 0 {
                self.snapshots.own.insert(
                    (chain.device_id, chain.number),
                    (chain.hash, chain.last_write),
                );
            }
            if self
                .chains
                .get(&chain.device_id)
                .is_some_and(|kept| kept.number >= chain.number)
            {
                continue;
            }
            self.fetched.insert(chain.device_id, chain.number);
            self.processed.insert(chain.device_id, chain.number);
            self.chains.insert(chain.device_id, chain);
        }
    }

    /// Restores what the device stored of snapshots (after a restart): the headers, the
    /// snapshot it started from, the frontier it compacted to, and its own batches' hashes.
    pub(super) fn resume_snapshots(
        &mut self,
        headers: &[KeptHeader],
        started_from: Option<(SnapshotId, BTreeMap<DeviceId, u64>)>,
        compacted: BTreeMap<DeviceId, FrontierBatch>,
    ) {
        for kept in headers {
            let Ok(header) = SnapshotHeader::decode(&kept.header) else {
                continue;
            };
            let signed = self
                .list
                .public_keys(&header.body().signer)
                .is_some_and(|keys| header.verify(keys).is_ok());
            if signed
                && header.body().sync_id == self.sync_id
                && self.header(&header.hash()).is_none()
            {
                if kept.counted {
                    self.snapshots.counted.insert(header.hash());
                }
                self.snapshots.known.push(header);
            }
        }
        if let Some((id, vector)) = started_from {
            // Only the header taken in is kept under its id (see `snapshot_loaded`); if more are,
            // none is trusted, and the device asks the relay again.
            let keys: Vec<Hash> = self
                .snapshots
                .known
                .iter()
                .filter(|header| header.body().snapshot_id == id)
                .map(SnapshotHeader::hash)
                .collect();
            if let [key] = keys[..] {
                self.start_from(key, &vector);
            }
        }
        self.snapshots.compacted = compacted;
    }

    /// The frontier numbers the snapshot this device started from names, so the batch vector
    /// starts there at a restart.
    pub(super) fn started_numbers(&self) -> BTreeMap<DeviceId, u64> {
        self.snapshots
            .started
            .as_ref()
            .map(|started| {
                started
                    .frontier
                    .iter()
                    .map(|(id, (n, _))| (*id, *n))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The current snapshot's id, for the status: the relay's heads, or the one read.
    pub(super) fn current_snapshot(&self) -> Option<SnapshotId> {
        self.snapshots
            .current
            .or_else(|| self.relay.as_ref().and_then(|relay| relay.snapshot))
    }
}

#[cfg(test)]
mod tests;

/// Whether `frontier` is at or above `other` for every id `other` names.
fn reaches(frontier: &Frontier, other: &Frontier) -> bool {
    other
        .iter()
        .all(|(id, (n, _))| frontier.get(id).is_some_and(|(at, _)| at >= n))
}

/// Whether `frontier` covers `compacted`: it names, for every id compacted, a batch at least as
/// high.
fn covers(frontier: &Frontier, compacted: &BTreeMap<DeviceId, FrontierBatch>) -> bool {
    compacted
        .iter()
        .all(|(id, batch)| frontier.get(id).is_some_and(|(n, _)| *n >= batch.number))
}
