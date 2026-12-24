//! Snapshots in the protocol (`spec/sync.md` sections 8.2 to 8.4): the relay's current snapshot
//! fetched and checked, which snapshots count and the late transactions they make, making and
//! putting a snapshot (when enough became stable, when the relay needs one, when a device's
//! compacted frontier is no longer covered), joining from one after `snapshotRequired`, and
//! what is stable, the batches held for its rules and the compaction gate (in `stability`).
//!
//! The content of a snapshot and compaction itself are the core's: the machine asks for them
//! with [`Action::MakeSnapshot`], [`Action::LoadSnapshot`] and [`Action::CompactTo`], and tells
//! the core which snapshots make transactions late with [`Action::Late`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::RandomSource;

use super::{DatabaseSync, Requested};
use crate::batch::{Gatherer, HeldBatches, Link, OwnChain};
use crate::device_list::{DeviceId, Entry, Fingerprint, Hash, Kind};
use crate::error::Error;
use crate::protocol::codes::{ErrorCode, Handling};
use crate::protocol::events::{
    Action, ContentKey, FrontierBatch, KeptHeader, NewKeysReason, NotLoaded,
};
use crate::protocol::message::{Body, DatabaseHeads, Value};
use crate::protocol::status::Notice;
use crate::report::Stability;
use crate::snapshot::{
    ContentForm, Frontier, FrontierHeld, FrontierInputs, HeaderBody, SnapshotHeader, SnapshotId,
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
#[allow(clippy::struct_excessive_bools)]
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
    made: Option<(Making, [u8; 32], u64, ContentForm)>,
    /// A signed header to put, and whether its `putSnapshot` went.
    putting: Option<(SnapshotHeader, bool)>,
    /// `snapshotRequired` came for batches asked for.
    required: Option<Required>,
    /// Whether this device, joining, takes the snapshot by its own choice.
    choice: Choice,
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
    /// Until when it waits for them, at the longest; 0 while its header is not here.
    required_until: u64,
    /// The headers (by body hash) that have counted on this device, kept with the caller: only
    /// they keep late transactions quarantined for a compacted frontier (8.3).
    counted: BTreeSet<Hash>,
    /// Snapshots already reported for a hash that differs.
    forks_noticed: BTreeSet<Hash>,
    /// Snapshots this device does not take: their content was refused, or this device is not
    /// joining. `snapshotRequired` naming one fetches nothing more.
    not_taken: BTreeSet<SnapshotId>,
    /// Snapshots whose content came, whole or in part, and was not taken in. Kept in memory only.
    failed: BTreeMap<SnapshotId, FailedLoad>,
    /// Contents downloaded since a batch last came, taken in or not, and when one was last asked for: a relay that
    /// names one after the other, and gives no batch, is asked for the next later each time.
    /// Kept in memory only.
    loads: (u32, u64),
    /// When the one before was asked for: it counts again when no byte of the last one came.
    load_before: u64,
    /// The relay answered the last `fetchBatches` with `snapshotRequired`.
    behind: bool,
    /// Another device waits for a snapshot, and none can be made here: the core set aside writes
    /// of an own batch that every frontier must reach, or the content is too large.
    cannot_make: bool,
    /// The frontier the relay refused as below what it deleted: it is not offered again.
    pub(super) too_low: Frontier,
    /// The relay refused a header with `listChanged` since one was last stored.
    signed_again: bool,
    /// The epoch of a snapshot this device wants and holds no key for.
    pub(super) no_key: Option<u32>,
    /// The frontier the core compacted to (8.3).
    pub(super) compacted: BTreeMap<DeviceId, FrontierBatch>,
    /// Transactions and sealed bytes of the batches held, taken in or sealed in this run, for
    /// "When" (8.4); a batch held from before counts its writes.
    sizes: BTreeMap<(DeviceId, u64), (u64, u64)>,
    /// This device's own batches: hash and last write, from the chains recorded.
    pub(super) own: BTreeMap<(DeviceId, u64), (Hash, u64)>,
    /// After a snapshot was not made, "When" counts from its frontier.
    tried: BTreeMap<DeviceId, u64>,
    /// The frontier of the last snapshot not made as it was too large; empty if none was. The
    /// next is tried once as much more is stable as makes a snapshot worth it, a duty too: each
    /// try reads the whole database.
    too_large: BTreeMap<DeviceId, u64>,
    /// When this device's turn to make a snapshot comes ([`TURN`]); 0 while it waits for none.
    turn_at: u64,
    /// Whether making, the compaction gate and the duties are to be looked at again.
    pub(super) check_due: bool,
    /// Not before this time are batches fetched again (`snapshotRequired` with no snapshot).
    batches_after: u64,
    /// What the core holds quarantined for `schemaMismatch` (8.3).
    pub(super) schema_mismatch: u64,
    /// What [`Action::Stable`] last said.
    told_stable: Option<(Writes, bool)>,
}

/// About what one write takes in a sealed batch, for a batch whose size is not known.
const WRITE_BYTES: u64 = 50;

/// How much longer each current device waits than the one before it in the order of
/// fingerprints, before it makes a snapshot nobody needs yet: else all would make one at the
/// same moment, and the relay keeps one.
const TURN: u64 = 30_000;
/// The longest any device waits for its turn, however many come before it: one whose app is
/// open for a few minutes at a time makes a snapshot too.
const LONGEST_TURN: u64 = 5 * 60 * 1000;

/// The longest wait after a content that came was not taken in, and after wrong bytes.
const LONGEST_WAIT: u64 = 3_600_000;
const LONGEST_WAIT_WRONG_BYTES: u64 = 24 * 3_600_000;

/// A snapshot whose content came, whole or in part, and was not taken in.
#[derive(Clone, Copy, Debug)]
struct FailedLoad {
    /// How often.
    times: u32,
    /// Until when `snapshotRequired` naming it fetches nothing.
    until: u64,
    /// Why the last time.
    reason: NotLoaded,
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

/// A joining device's choice of the current snapshot over the batches, while the relay may
/// still have them all. It is made once in a run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Choice {
    /// Not made.
    #[default]
    Open,
    /// The snapshot `required` holds is chosen: whatever keeps the device from it, the device
    /// fetches the batches instead.
    Chosen,
    /// Over: the snapshot was taken, or could not be, or the relay required one.
    Over,
}

/// What `snapshotRequired` named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Required {
    /// The current snapshot, to fetch and judge.
    Snapshot(SnapshotId),
    /// One judged and taken: loading.
    Loading,
}

impl DatabaseSync {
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

    /// The frontiers of the late rule: those of the snapshots that count and that no other of
    /// them covers; and, while no snapshot that counts covers the compacted frontier, those of
    /// the snapshots that covered it, so that the late transactions stay quarantined (8.3).
    fn late_frontiers(&self) -> Vec<Writes> {
        let counting = self.counting();
        let within = |low: &Writes, high: &Writes| {
            low.iter()
                .all(|(id, last)| high.get(id).is_some_and(|at| at >= last))
        };
        // One that another covers says nothing more: what is above the other saw both, and what
        // is within the other was not late for the device that made it.
        let covered = |writes: &Writes| {
            let mut others = counting.iter().map(|(_, other)| other);
            others.any(|other| other != writes && within(writes, other))
        };
        let mut frontiers: Vec<Writes> = counting
            .iter()
            .map(|(_, writes)| writes)
            .filter(|writes| !covered(writes))
            .cloned()
            .collect();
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
        if named.is_some() {
            self.snapshots.fetch_due |= named != self.snapshots.current;
        } else if !matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
            // Asked, the relay gives the last one there was, of use to a recovery only.
            self.snapshots.current = None;
            self.snapshots.current_key = None;
        }
    }

    /// A device that joins and has fetched nothing yet takes the current snapshot, then the
    /// batches after it: every batch from the start costs its signatures as well (7.3). Not with
    /// `compaction` on, where a content would bring its signer's `compacted` with it.
    pub(super) fn choose_snapshot(&mut self, named: Option<SnapshotId>) {
        if self.target.is_some()
            && self.snapshots.choice == Choice::Open
            && !self.options.compaction
            && self.snapshots.required.is_none()
            && self.fetched.values().all(|&number| number == 0)
            // A restart may have come with a part of a first batch in the core.
            && self.core_vector.values().all(|&write| write == 0)
            && let Some(id) = named
            && !self.snapshots.not_taken.contains(&id)
        {
            self.snapshots.choice = Choice::Chosen;
            self.require(id);
        }
    }

    /// Batches are asked for: no snapshot is chosen after that, since the core takes one only
    /// while it is empty.
    pub(super) fn batches_chosen(&mut self) {
        self.snapshots.choice = Choice::Over;
    }

    /// The relay refused `fetchSnapshot` for now: a chosen snapshot is given up, and one the
    /// relay requires is asked for again after the wait.
    pub(super) fn snapshot_not_fetched(&mut self) {
        if !self.end_choice() && matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
            self.snapshots.fetch_due = true;
        }
    }

    /// Fetches the snapshot `id` and judges it; batches wait for it.
    fn require(&mut self, id: SnapshotId) {
        self.batches_due = false;
        self.snapshots.required = Some(Required::Snapshot(id));
        self.snapshots.required_until = 0;
        self.snapshots.unread = None;
        self.snapshots.fetch_due = true;
    }

    /// A chosen snapshot cannot be taken: the batches are fetched at once. Whether there was one.
    fn end_choice(&mut self) -> bool {
        let chosen = self.snapshots.choice == Choice::Chosen;
        if chosen {
            self.snapshots.choice = Choice::Over;
            self.stop_waiting_for_heads();
        }
        chosen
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
        let size = (count(transactions), count(bytes));
        if self
            .snapshots
            .sizes
            .insert((device_id, number), size)
            .is_none()
        {
            let unreported = &mut self.reports.unreported;
            unreported.0 = unreported.0.saturating_add(size.0);
            unreported.1 = unreported.1.saturating_add(size.1);
        }
    }

    /// The connection closed: a `putSnapshot` or `fetchSnapshot` in flight is lost, and goes
    /// again.
    pub(super) fn snapshot_connection_closed(&mut self) {
        if let Some((_, sent)) = &mut self.snapshots.putting {
            *sent = false;
        }
        if matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
            self.snapshots.fetch_due = true;
            self.snapshots.required_until = 0;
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
                self.stop_waiting_for_heads();
            }
        } else {
            self.snapshots.required_waits = 0;
        }
    }

    /// The heads of the snapshot `snapshotRequired` named did not come: batches are fetched
    /// again.
    fn stop_waiting_for_heads(&mut self) {
        self.snapshots.required = None;
        self.snapshots.required_waits = 0;
        self.snapshots.required_until = 0;
        self.batches_due = true;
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

    /// The wait after a `snapshotRequired` that this device could not follow is over: batches
    /// are fetched again, and the relay says again what it needs.
    pub(crate) fn snapshot_tick(&mut self, now: u64) {
        if now >= self.snapshots.batches_after {
            self.end_batches_wait();
        }
        let until = self.snapshots.required_until;
        if until > 0 && now >= until {
            self.stop_waiting_for_heads();
        }
    }

    fn end_batches_wait(&mut self) {
        if std::mem::take(&mut self.snapshots.batches_after) > 0 {
            self.batches_due = true;
        }
    }

    /// Batches are not fetched before `retryLater`; the status says that the relay needs a
    /// snapshot taken first, and that it is tried again at `retry_at`, or then.
    fn batches_wait(&mut self, now: u64, retry_at: Option<u64>) {
        if self.end_choice() {
            return;
        }
        let after = now.saturating_add(self.options.retry_later);
        self.snapshots.batches_after = after;
        self.set_error(
            ErrorCode::SnapshotRequired.name(),
            Some(ErrorCode::SnapshotRequired),
            Some(retry_at.unwrap_or(after)),
        );
    }

    /// Whether batches wait after `snapshotRequired`: for its header, its content, or the time
    /// to ask again.
    pub(super) fn snapshot_waits(&self) -> bool {
        self.snapshots.batches_after > 0 || self.snapshots.required.is_some()
    }

    /// The app asks for an exchange now: batches are asked for, and the content of a snapshot
    /// is downloaded again unless the relay gave wrong bytes for it.
    pub(super) fn snapshot_sync_now(&mut self) {
        self.end_load_waits(|reason| reason != NotLoaded::WrongBytes);
        self.snapshots.loads.1 = 0;
        self.end_batches_wait();
    }

    /// A key came: it may open a content that none did.
    pub(super) fn snapshot_key_came(&mut self) {
        if self.end_load_waits(|reason| reason == NotLoaded::NoKey) {
            self.snapshots.loads.1 = 0;
            self.end_batches_wait();
        }
    }

    /// Ends the waits after a failure `ends` says, and whether there was one. The next waits
    /// are as long as if they had not ended.
    fn end_load_waits(&mut self, ends: impl Fn(NotLoaded) -> bool) -> bool {
        let mut ended = false;
        for failed in self.snapshots.failed.values_mut() {
            if ends(failed.reason) {
                failed.until = 0;
                ended = true;
            }
        }
        ended
    }

    /// When batches are fetched again after `snapshotRequired`, the wait for the heads of the
    /// snapshot it named ends, or this device's turn to make one comes.
    pub(super) fn snapshot_wakes_at(&self) -> Option<u64> {
        let waits = &self.snapshots;
        [waits.batches_after, waits.required_until, waits.turn_at]
            .into_iter()
            .filter(|&at| at > 0)
            .min()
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

    /// The relay's `snapshot`: its current header, or none. After `snapshotRequired`, a header
    /// that is not the one it named (another device put a newer one meanwhile), or that cannot
    /// be read, is no use: batches are asked for again later, and the relay says what it needs.
    /// For the entries the right one waits for, there is a time limit too.
    pub(crate) fn on_snapshot(&mut self, header: Option<Vec<u8>>, now: u64, out: &mut Vec<Action>) {
        let error = self.error;
        let read = self.take_snapshot(header, now, out);
        let Some(Required::Snapshot(id)) = self.snapshots.required else {
            return;
        };
        let after = now.saturating_add(self.options.retry_later);
        if self.snapshots.unread.is_some() || read == Some(id) {
            if self.snapshots.required_until == 0 {
                self.snapshots.required_until = after;
            }
            return;
        }
        self.snapshots.required = None;
        if read.is_some() {
            return self.batches_wait(now, None);
        }
        if self.end_choice() {
            self.error = error;
            return;
        }
        // The error says what is wrong with the header.
        self.snapshots.batches_after = after;
        if let Some(error) = &mut self.error {
            error.retry_at = Some(after);
        }
    }

    /// Takes in the relay's current header, and gives its snapshot's id if it could be read.
    fn take_snapshot(
        &mut self,
        header: Option<Vec<u8>>,
        now: u64,
        out: &mut Vec<Action>,
    ) -> Option<SnapshotId> {
        // What a header before this one waited for is of no use now.
        self.snapshots.unread = None;
        let Some(bytes) = header else {
            self.snapshots.current = None;
            self.snapshots.current_key = None;
            if matches!(self.snapshots.required, Some(Required::Snapshot(_))) {
                // The relay named a snapshot, then has none: as `snapshotRequired` with null.
                self.snapshots.required = None;
                self.no_snapshot_to_take(now);
            }
            return None;
        };
        let header = self.read_header(&bytes)?;
        self.snapshots.current = Some(header.body().snapshot_id);
        self.snapshots.current_key = Some(header.hash());
        // Heads it names that this device lacks are fetched first (8.4, "Counts").
        for head in &header.body().heads {
            if self.list.entry(head).is_none() {
                self.want_head(*head, header.body().signer);
            }
        }
        let id = header.body().snapshot_id;
        let frontier = header.body().frontier.clone();
        self.keep_header(header, out);
        self.give_late(false, out);
        // "When" counts from the current snapshot: sizes below it are not needed. Only a
        // current signer's snapshot prunes, so a removed device's keys cannot make this device
        // forget its own batches.
        if self.current_header().is_some() {
            self.prune_sizes(&frontier);
        }
        self.require_what_is_gone(id, &frontier);
        self.judge_when_ready(now, out);
        Some(id)
    }

    /// The current snapshot `id` has batches that a reset named and the relay no longer has: a
    /// device that lacks them starts from it, as the relay will not ask it to.
    fn require_what_is_gone(&mut self, id: SnapshotId, frontier: &Frontier) {
        let gone = self.named_and_gone();
        let is_lacking = gone.keys().any(|id| {
            let held = self.fetched.get(id).copied().unwrap_or(0);
            frontier.get(id).is_some_and(|(number, _)| *number > held)
        });
        if is_lacking
            && self.target.is_none()
            && self.snapshots.required.is_none()
            && self.is_current_device()
            && !self.snapshots.not_taken.contains(&id)
        {
            self.batches_due = false;
            self.snapshots.required = Some(Required::Snapshot(id));
            self.snapshots.required_until = 0;
        }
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
    /// is fetched and judged; with none, a current device that holds every batch the relay had
    /// must make one, and any other waits and asks again. The one this device started from is
    /// not fetched again: it lies below what the relay deleted, and would change nothing.
    pub(crate) fn snapshot_required(&mut self, value: &Value, now: u64) {
        self.batches_due = false;
        self.snapshots.choice = Choice::Over;
        self.snapshots.behind = true;
        match value {
            Value::Bytes(bytes) => {
                let Ok(id) = SnapshotId::try_from(bytes.as_slice()) else {
                    self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
                    return self.set_error("malformed", None, Some(self.snapshots.batches_after));
                };
                let started = self.snapshots.started.as_ref();
                if self.snapshots.not_taken.contains(&id)
                    || started.is_some_and(|started| started.id == id && !started.broken)
                {
                    return self.batches_wait(now, None);
                }
                let failed = self.snapshots.failed.get(&id).map_or(0, |f| f.until);
                let until = failed.max(self.next_load_at());
                if until > now {
                    self.batches_wait(now, Some(until));
                    // The wait may end before batches would be asked for again.
                    let after = &mut self.snapshots.batches_after;
                    *after = until.min(*after);
                    return;
                }
                self.require(id);
            }
            _ => self.no_snapshot_to_take(now),
        }
    }

    /// When the content of another snapshot may be asked for: at once if batches came since the
    /// last one, else after `retryLater`, then after twice as long each time, up to an hour.
    fn next_load_at(&self) -> u64 {
        let (loads, last) = self.snapshots.loads;
        if loads == 0 || last == 0 {
            return 0;
        }
        let retry_later = self.options.retry_later;
        let factor = 1u64.checked_shl(loads - 1).unwrap_or(u64::MAX);
        let wait = retry_later.saturating_mul(factor);
        last.saturating_add(wait.min(LONGEST_WAIT.max(retry_later)))
    }

    /// The relay gave batches: it needs no snapshot taken first, and if one was `new`, the
    /// snapshots taken before it were of use.
    pub(super) fn batches_given(&mut self, new: bool) {
        self.snapshots.behind = false;
        if new {
            self.snapshots.loads = (0, 0);
        }
    }

    /// Whether the relay had batches this device lacks and gives none of them: a snapshot made
    /// here would lie below what the relay deleted.
    fn lacks_deleted_batches(&self) -> bool {
        self.lacks_deleted_batches_but(&[])
    }

    /// The same, of other device ids than `ids`.
    pub(super) fn lacks_deleted_batches_but(&self, ids: &[DeviceId]) -> bool {
        self.snapshots.behind
            && self.frontier_ceiling().iter().any(|(id, head)| {
                let held = self.processed.get(id).max(self.fetched.get(id));
                held.is_none_or(|held| held < head) && *head > 0 && !ids.contains(id)
            })
    }

    /// The relay deleted batches this device asks for and has no snapshot to give.
    fn no_snapshot_to_take(&mut self, now: u64) {
        if self.is_current_device() && self.target.is_none() {
            self.snapshots.null_required = true;
            self.snapshots.check_due = true;
        }
        self.batches_wait(now, None);
    }

    /// Judges the snapshot `snapshotRequired` named, once its header is read (8.4, "Using
    /// one"): its signer must be current; a device takes it only if its
    /// frontier is at or below what it sealed for its own ids and every batch the frontier
    /// names that it holds has the frontier's hash (batches of other ids it holds beyond the
    /// frontier stay), and then starts again from it. Taken, its content is asked for.
    fn judge_required(&mut self, header_key: Hash, now: u64, out: &mut Vec<Action>) {
        self.snapshots.required_until = 0;
        let Some(header) = self.header(&header_key).cloned() else {
            return;
        };
        let body = header.body();
        let id = body.snapshot_id;
        let current = self.list.state().is_current(&body.signer);
        // The stream and the content it gives: both are held against the limits, as no byte of
        // either was seen.
        let largest = body.size.max(body.content.size);
        // One a joining device chose is opened in memory only where batches would take as much.
        let most = u64::try_from(self.options.catch_up_memory).unwrap_or(u64::MAX);
        if self.snapshots.choice == Choice::Chosen
            && (!current || largest > most || !body.content.compression.is_known())
        {
            self.end_choice();
            return;
        }
        // The relay names none as current: this is the last one it had, whose signer was removed,
        // or that reaches past a cut-off.
        let is_last = self
            .relay
            .as_ref()
            .is_some_and(|relay| relay.snapshot.is_none());
        if is_last && !(self.target.is_some() && self.is_recovered()) {
            // A device that is current makes another, or gives this one what it lacks.
            self.snapshots.required = None;
            self.no_snapshot_to_take(now);
            return;
        }
        let was_removed = self.list.state().removed().contains(&body.signer);
        if !(current || is_last && was_removed && !self.is_made_after_removal(&body.signer, body)) {
            self.notice(Notice::ForkSuspected {
                device: body.signer,
            });
            self.snapshots.required = None;
            self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
            return;
        }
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
        // Its content is opened in memory: one larger than the app allows is not taken. Nor is
        // one this version cannot decompress.
        let refused = if !body.content.compression.is_known() {
            Some(Error::UnsupportedSuite.name())
        } else if largest > self.options.max_snapshot_bytes {
            Some(Error::TooLarge.name())
        } else {
            None
        };
        if let Some(reason) = refused {
            if self.end_choice() {
                return;
            }
            self.not_taken(id, reason);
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
            self.snapshots.no_key = Some(body.epoch);
            self.want_grants_of(body.epoch);
            self.snapshots.required = None;
            if !self.end_choice() {
                self.snapshots.batches_after = now.saturating_add(self.options.retry_later);
            }
            return;
        }
        self.snapshots.load_before = std::mem::replace(&mut self.snapshots.loads.1, now);
        self.snapshots.required = Some(Required::Loading);
        let restart = self.target.is_none();
        self.snapshots.loading = Some((id, header_key, restart));
        if self.snapshots.choice == Choice::Chosen {
            out.push(Action::SnapshotTried {
                sync_id: self.sync_id,
            });
        }
        out.push(Action::LoadSnapshot {
            sync_id: self.sync_id,
            snapshot_id: id,
            address: body.address,
            size: body.size,
            content: body.content,
            keys,
            ids: body.frontier.keys().copied().collect(),
            compacted: self.options.compaction,
            restart,
        });
    }

    /// Whether the header itself shows that `signer` made it after an entry removed it: a head it
    /// names, or every entry that starts its epoch, comes after such an entry. One made later
    /// that names neither cannot be told from one made before.
    fn is_made_after_removal(&self, signer: &Fingerprint, body: &HeaderBody) -> bool {
        let state = self.list.state();
        let sets_aside = [state.void(), state.superseded(), state.untrusted()];
        // Whether `from`, or an entry it comes after, is one that `is` looks for.
        let comes_after = |from: Hash, is: &dyn Fn(&Entry) -> bool| {
            let mut left = vec![from];
            let mut seen = BTreeSet::new();
            while let Some(hash) = left.pop() {
                if let Some(entry) = self.list.entry(&hash).filter(|_| seen.insert(hash)) {
                    if is(entry) {
                        return true;
                    }
                    left.extend(&entry.body().parents);
                }
            }
            false
        };
        let adds = |entry: &Entry| match &entry.body().kind {
            Kind::Create { device_keys, .. } | Kind::AddDevice { device_keys } => {
                device_keys.fingerprint() == *signer
            }
            _ => false,
        };
        // A reset from before the signer was added did not keep it, but did not remove it.
        let removes = |entry: &Entry| {
            let removes = match &entry.body().kind {
                Kind::RemoveDevice { device, .. } => device == signer,
                Kind::Reset { keep, .. } => !keep.contains(signer),
                _ => false,
            };
            removes
                && !sets_aside.iter().any(|set| set.contains(&entry.hash()))
                && comes_after(entry.hash(), &adds)
        };
        let comes_after = |from: Hash| comes_after(from, &removes);
        let starts = |entry: &&Entry| entry.body().epoch() == Some(body.epoch);
        let mut starts = self.list.entries().filter(starts).peekable();
        body.heads.iter().any(|head| comes_after(*head))
            || starts.peek().is_some() && starts.all(|entry| comes_after(entry.hash()))
    }

    /// The caller took the snapshot's content in (8.4, "Using one"): the batch vector starts
    /// at its frontier, and the batches after it are fetched, each checked against the
    /// frontier's hash. A device that started again drops what it was handed and not sealed.
    pub(crate) fn snapshot_loaded(
        &mut self,
        id: SnapshotId,
        frontier: &Writes,
        version_vector: &BTreeMap<DeviceId, u64>,
        restarted: bool,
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
        self.snapshots.no_key = None;
        self.snapshots.required = None;
        self.snapshots.choice = Choice::Over;
        self.snapshots.failed.remove(&id);
        self.snapshots.loads.0 = self.snapshots.loads.0.saturating_add(1);
        if restart || restarted {
            // Started again: the own transactions handed and not sealed were made again on
            // top of the content, so the caller hands them anew.
            self.gatherer =
                Gatherer::new(self.options.gather()).expect("checked by `Connection::new`");
            self.unsealed.clear();
            self.reports.claim = None;
        }
        // Other headers of this id are not the one taken in, and are forgotten with the caller
        // too, so that at a restart the id names this header alone.
        self.snapshots
            .known
            .retain(|header| header.body().snapshot_id != id || header.hash() == key);
        self.keep_headers(out);
        self.start_from(key, frontier);
        if self.is_start_cut_off() {
            self.notice(Notice::ResetAdvised);
        }
        let signer = self.started_signer();
        if let Some(device) = signer.filter(|signer| !self.list.state().is_current(signer)) {
            self.notice(Notice::SnapshotOfRemovedDevice { device });
        }
        for (id, &n) in version_vector {
            let held = self.core_vector.entry(*id).or_insert(0);
            *held = (*held).max(n);
        }
        self.batches_due = true;
        self.reports.wanted = true;
        self.let_go_of_moved_batches(out);
        // The core took the content in whole: it hears of every cut-off again, which now count
        // the frontier batches held (6.6), and then again of the transactions it held back.
        self.accept_held(out);
        self.lift_cutoffs(&self.set_aside.keys().copied().collect(), out);
        self.give_cutoffs(true, out);
        self.give_late(true, out);
        self.hand_to_core(out);
    }

    /// Lets go of the own batches whose transactions the core moved to a new id as it started
    /// again from a content, or as a crash cut that off: other devices may hold them, late
    /// while the snapshot counts, so they are fetched as another device's are (8.4).
    pub(super) fn let_go_of_moved_batches(&mut self, out: &mut Vec<Action>) {
        let core = |sync: &Self, id: &DeviceId| sync.core_vector.get(id).copied().unwrap_or(0);
        let moved: Vec<DeviceId> = self
            .chains
            .values()
            .filter(|chain| chain.last_write > core(self, &chain.device_id))
            .map(|chain| chain.device_id)
            .collect();
        for id in moved {
            let held = core(self, &id);
            let own = self.snapshots.own.range((id, 0)..=(id, u64::MAX));
            let own = own.map(|(&(_, number), &(hash, last))| (number, hash, last));
            let started = self.snapshots.started.as_ref().and_then(|started| {
                let &(number, hash) = started.frontier.get(&id)?;
                Some((number, hash, *started.writes.get(&id)?))
            });
            let mut chain = OwnChain::new(id);
            let kept = own.chain(started).filter(|(_, _, last)| *last <= held);
            if let Some((number, hash, last_write)) = kept.max_by_key(|(number, ..)| *number) {
                (chain.number, chain.hash, chain.last_write) = (number, hash, last_write);
            }
            self.set_chain_back(chain, out);
            for vector in [&mut self.processed, &mut self.fetched] {
                vector.insert(id, chain.number);
            }
            self.batches_due = true;
        }
    }

    /// Starts the batch vector at the frontier of the header `key`, the content the core holds.
    /// The batches at or below it that wait for a key or an entry are let go of: the content
    /// holds their writes.
    fn start_from(&mut self, key: Hash, written: &Writes) {
        let Some(header) = self.header(&key) else {
            return;
        };
        let (id, signer) = (header.body().snapshot_id, header.body().signer);
        let frontier = header.body().frontier.clone();
        let writes = frontier
            .keys()
            .map(|id| (*id, written.get(id).copied().unwrap_or(0)))
            .collect();
        for (device_id, (number, _)) in &frontier {
            for vector in [&mut self.processed, &mut self.fetched] {
                let at = vector.entry(*device_id).or_insert(0);
                *at = (*at).max(*number);
            }
            // The batches after it that were processed already.
            while self
                .done
                .remove(&(*device_id, self.processed[device_id] + 1))
            {
                *self.processed.entry(*device_id).or_insert(0) += 1;
            }
        }
        self.waiting.retain(|batch| {
            let covered = frontier.get(&batch.device_id);
            covered.is_none_or(|(number, _)| batch.number > *number)
        });
        self.snapshots.started = Some(Started {
            id,
            key,
            signer,
            frontier,
            writes,
            broken: false,
        });
    }

    /// The caller could not take the snapshot in. If none of its content came, it is asked for
    /// again after `retryLater`; if some did, later each time, since each time costs a download.
    /// The relay is asked for batches all the while, and another snapshot it names is fetched at
    /// once. A content refused is never downloaded again, since its signer is at fault or this
    /// app is too old for it. The app is told of that, and of wrong bytes.
    pub(crate) fn snapshot_not_loaded(&mut self, id: SnapshotId, reason: NotLoaded, now: u64) {
        if self
            .snapshots
            .loading
            .is_some_and(|(loading, ..)| loading == id)
        {
            self.snapshots.loading = None;
            self.snapshots.required = None;
            if reason == NotLoaded::Unreached {
                self.snapshots.loads.1 = self.snapshots.load_before;
            } else {
                // It cost a download: the next one, of another snapshot too, waits longer.
                self.snapshots.loads.0 = self.snapshots.loads.0.saturating_add(1);
            }
            if reason == NotLoaded::NoKey {
                let known = self.snapshots.known.iter().map(SnapshotHeader::body);
                self.snapshots.no_key = known.rev().find(|b| b.snapshot_id == id).map(|b| b.epoch);
                if let Some(epoch) = self.snapshots.no_key {
                    self.want_grants_of(epoch);
                }
            }
            let longest = match reason {
                NotLoaded::Unreached => return self.batches_wait(now, None),
                NotLoaded::Refused => {
                    self.not_taken(id, "refused");
                    return self.batches_wait(now, None);
                }
                NotLoaded::BrokenOff | NotLoaded::Storage | NotLoaded::NoKey => LONGEST_WAIT,
                NotLoaded::WrongBytes => {
                    self.notice(Notice::SnapshotNotTaken {
                        snapshot_id: id,
                        reason: ErrorCode::AddressMismatch.name(),
                    });
                    LONGEST_WAIT_WRONG_BYTES
                }
            };
            let retry_later = self.options.retry_later;
            let times = self.snapshots.failed.get(&id).map_or(0, |f| f.times);
            let factor = 1u64.checked_shl(times).unwrap_or(u64::MAX);
            let wait = retry_later.saturating_mul(factor);
            let until = now.saturating_add(wait.min(longest.max(retry_later)));
            let failed = FailedLoad {
                times: times.saturating_add(1),
                until,
                reason,
            };
            self.snapshots.failed.insert(id, failed);
            self.batches_wait(now, Some(until));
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
        self.queued.push(Action::StartedBroken {
            sync_id: self.sync_id,
        });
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
        content: ContentForm,
        out: &mut Vec<Action>,
    ) {
        match self.snapshots.making.take_if(|making| making.id == id) {
            Some(making) => self.snapshots.made = Some((making, address, size, content)),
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
    /// again at the next exchange, or, if it was `too_large`, once enough more is stable.
    pub(crate) fn snapshot_not_made(&mut self, id: SnapshotId, too_large: bool) {
        if let Some(making) = self.snapshots.making.take_if(|making| making.id == id) {
            self.snapshots.tried = making
                .frontier
                .iter()
                .map(|(id, (n, _))| (*id, *n))
                .collect();
            if too_large {
                self.snapshots.too_large = self.snapshots.tried.clone();
                // Whether another device waits for it is looked at again: the status says so.
                self.snapshots.check_due = true;
            }
        }
    }

    /// The relay made this device's snapshot current.
    pub(crate) fn snapshot_stored(&mut self, out: &mut Vec<Action>) {
        let Some((header, _)) = self.snapshots.putting.take() else {
            return;
        };
        self.snapshots.current = Some(header.body().snapshot_id);
        self.snapshots.current_key = Some(header.hash());
        self.snapshots.signed_again = false;
        self.snapshots.null_required = false;
        self.snapshots.fork_floor = None;
        self.snapshots.tried.clear();
        self.snapshots.too_large.clear();
        self.prune_sizes(&header.body().frontier);
        self.keep_header(header, out);
        self.give_late(false, out);
        self.snapshots.check_due = true;
    }

    /// The relay refused this device's snapshot (8.4, "Upload"; section 13). After a retry
    /// code, a code to log in again, `unknownEpoch` or `unknownDevice`, the same header goes
    /// again (after `listChanged`, one signed anew over the same content) once the hold is over, or the login, or the entries the relay lacks (sent first).
    /// Otherwise it is dropped, with its content's blob: after `snapshotConflict` the current
    /// one is fetched, after `gap` the relay's heads, and a duty is tried again at the next
    /// exchange, with a frontier the relay holds. Other errors go on as for any request.
    ///
    /// `snapshotConflict` naming this header's own snapshot means an earlier send of it was
    /// stored and its reply lost: it is taken as stored, and its content kept.
    ///
    /// Whether the database waits as after any refused request, before it goes on.
    pub(crate) fn snapshot_refused(
        &mut self,
        code: ErrorCode,
        value: &Value,
        out: &mut Vec<Action>,
    ) -> bool {
        if code == ErrorCode::SnapshotConflict
            && let Some((header, _)) = &self.snapshots.putting
            && matches!(value, Value::Bytes(id) if id[..] == header.body().snapshot_id[..])
        {
            self.snapshot_stored(out);
            return false;
        }
        if code == ErrorCode::SnapshotConflict
            && let Some((header, _)) = &self.snapshots.putting
        {
            let current = match value {
                Value::Bytes(id) => SnapshotId::try_from(&id[..]).ok(),
                _ => None,
            };
            // No other snapshot came between: the relay deleted batches above this frontier.
            if header.body().previous == current {
                self.snapshots.too_low.clone_from(&header.body().frontier);
            }
        }
        let Some((header, _)) = self.snapshots.putting.take() else {
            return false;
        };
        if code == ErrorCode::ListChanged {
            // The header is signed again over the same content, once the newest list is here.
            let body = header.body();
            let making = Making {
                id: body.snapshot_id,
                frontier: body.frontier.clone(),
                epoch: body.epoch,
            };
            self.snapshots.made = Some((making, body.address, body.size, body.content));
            self.entries_due = true;
            return std::mem::replace(&mut self.snapshots.signed_again, true);
        }
        let lacks_entry = matches!(code, ErrorCode::UnknownEpoch | ErrorCode::UnknownDevice);
        if lacks_entry || matches!(code.handling(), Handling::Retry | Handling::Login) {
            self.snapshots.putting = Some((header, false));
            if lacks_entry {
                self.send_entries_relay_lacks(out);
            }
            return true;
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
        !matches!(
            code,
            ErrorCode::SnapshotConflict | ErrorCode::Gap | ErrorCode::BlobNotFound
        )
    }

    /// Signs the header of content made, and looks at making, the compaction gate and the
    /// duties when due.
    ///
    /// # Errors
    ///
    /// The random source's error; what was due stays due.
    pub(super) fn snapshot_prepare<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        let epoch_now = self.keys.current(&self.list).map(|(epoch, _)| epoch);
        if let Some((_, address, ..)) = self
            .snapshots
            .made
            .take_if(|(making, ..)| Some(making.epoch) != epoch_now)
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
        // Signed on the relay's list as it is here: not while entries are on their way.
        let may_sign = !self.entries_due && !self.in_flight;
        if may_sign && let Some((making, address, size, content)) = self.snapshots.made.take() {
            if self.is_above_a_cutoff(&making.frontier) {
                // A removal came since: the content holds what it cut off.
                self.drop_blob(address, out);
                self.snapshots.check_due = true;
                return Ok(());
            }
            let body = HeaderBody {
                sync_id: self.sync_id,
                snapshot_id: making.id,
                previous: self
                    .current_header()
                    .map(|header| header.body().snapshot_id),
                // As the relay holds it: it refuses a head it does not know.
                heads: self.heads_without_outbox(),
                frontier: making.frontier.clone(),
                epoch: making.epoch,
                address,
                size,
                content,
                signer: self.fingerprint,
            };
            match SnapshotHeader::sign(body, &self.device, random) {
                Ok(header) => self.snapshots.putting = Some((header, false)),
                Err(error) => {
                    self.snapshots.made = Some((making, address, size, content));
                    return Err(error);
                }
            }
        }
        let turn_came = self.snapshots.turn_at > 0 && now >= self.snapshots.turn_at;
        if !std::mem::take(&mut self.snapshots.check_due) && !turn_came {
            return Ok(());
        }
        let stability = self.stability_now();
        self.compaction_gate(&stability, out);
        self.tell_stable(&stability, out);
        if let Err(error) = self.make_snapshot_if_due(&stability, now, random, out) {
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
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        self.snapshots.cannot_make = false;
        // The wait goes on only if this look finds that a snapshot is still worth making.
        let turn_at = std::mem::take(&mut self.snapshots.turn_at);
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
        let waiting = self.waiting_for_a_snapshot();
        let Some(frontier) = self.next_frontier(stability, &waiting, &floor) else {
            self.snapshots.cannot_make =
                !waiting.is_empty() && self.reported_what_it_lacks(&waiting);
            return Ok(());
        };
        let numbers: BTreeMap<DeviceId, u64> =
            frontier.iter().map(|(id, (n, _))| (*id, *n)).collect();
        if frontier.is_empty() || (numbers == current_numbers && !must) {
            // Nothing beyond the current snapshot.
            return Ok(());
        }
        if frontier == self.snapshots.too_low {
            return Ok(());
        }
        let too_large = &self.snapshots.too_large;
        if !too_large.is_empty() && !self.is_worth_a_snapshot(too_large, &numbers) {
            self.snapshots.cannot_make = !waiting.is_empty();
            return Ok(());
        }
        if !must {
            let mut since = current_numbers;
            raise(&mut since, &self.snapshots.tried);
            if waiting.is_empty() && !self.is_worth_a_snapshot(&since, &numbers) {
                return Ok(());
            }
            let turn_at = if turn_at > 0 {
                turn_at
            } else {
                now.saturating_add(self.turn())
            };
            if now < turn_at {
                self.snapshots.turn_at = turn_at;
                return Ok(());
            }
        }
        let Some(writes) = frontier_writes(&frontier, &self.holding()) else {
            return Ok(());
        };
        let mut id = [0; 16];
        if let Err(error) = random.fill_random(&mut id) {
            // Its turn has come all the same: the next try does not wait again.
            self.snapshots.turn_at = turn_at;
            return Err(error);
        }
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

    /// The frontier of the next snapshot, no lower than `floor`, as if the devices `waiting`
    /// were not in the list; `None` while there is none.
    fn next_frontier(
        &self,
        stability: &Stability<Fingerprint, DeviceId>,
        waiting: &BTreeSet<Fingerprint>,
        floor: &BTreeMap<DeviceId, u64>,
    ) -> Option<Frontier> {
        let mut latest_settled = self.latest_settled_held();
        let mut own_ids = self.list.state().current_device_ids().clone();
        let mut stable = Cow::Borrowed(&stability.stable);
        if !waiting.is_empty() {
            own_ids.retain(|device, _| !waiting.contains(device));
            let (without, settled) = self.stability_without(waiting);
            stable = Cow::Owned(without.stable);
            latest_settled.extend(settled);
        }
        let inputs = FrontierInputs {
            stable: &stable,
            own_ids: &own_ids,
            latest_settled: &latest_settled,
            floor,
            ceiling: &self.frontier_ceiling(),
        };
        choose_frontier(&inputs, |id, low, high| self.highest_known(id, low, high))
    }

    /// Whether another device waits for a snapshot that an own batch, or its size, keeps this
    /// device from.
    pub(super) fn keeps_a_snapshot_back(&self) -> bool {
        self.snapshots.cannot_make
    }

    /// Whether the last settled report of this device, or of its earlier keys, names an own
    /// batch with writes the core set aside since: a frontier must reach the batch, and may not
    /// name it (8.4, "Content"). Settled as if the devices `waiting` were not in the list.
    fn reported_what_it_lacks(&self, waiting: &BTreeSet<Fingerprint>) -> bool {
        let mut settled = self.latest_settled_held();
        settled.extend(self.stability_without(waiting).1);
        let current = self.list.state().current_device_ids();
        let mut own = self.own_earlier_keys();
        own.push(self.fingerprint);
        own.iter().any(|device| {
            let (Some(ids), Some(held)) = (current.get(device), settled.get(device)) else {
                return false;
            };
            ids.iter().any(|id| {
                let reached = held.get(id).copied().unwrap_or(0);
                reached > 0 && self.highest_known(*id, reached, reached).is_none()
            })
        })
    }

    /// The devices that may go on only once there is a snapshot (8.4, "When"), so that waiting
    /// for their report would wait for good: the relay has none now, but may have had one,
    /// before a removal or a reset, and have deleted the batches it covered. They are those from
    /// which nothing came, neither a report of any batch nor a batch, and those whose last report
    /// is behind an earlier snapshot, one made beyond what was stable.
    fn waiting_for_a_snapshot(&self) -> BTreeSet<Fingerprint> {
        let state = self.list.state();
        let had_one = self.snapshots.null_required || state.highest_epoch() > 1;
        // What a reset named and the relay no longer has comes with a snapshot only.
        let gone = self.named_and_gone();
        let covered = self.current_header().is_some_and(|header| {
            let frontier = &header.body().frontier;
            gone.iter()
                .all(|(id, last)| frontier.get(id).is_some_and(|(n, _)| n >= last))
        });
        let Some(relay) = self
            .relay
            .as_ref()
            .filter(|relay| had_one && !self.has_a_snapshot(relay) || !gone.is_empty() && !covered)
        else {
            return BTreeSet::new();
        };
        let lacks = |ids: &[DeviceId], held: &BTreeMap<DeviceId, (u64, Hash)>| {
            gone.iter().any(|(id, &last)| {
                !ids.contains(id) && held.get(id).is_none_or(|&(held, _)| held < last)
            })
        };
        let waits = |device: &Fingerprint, ids: &[DeviceId]| match self
            .reports
            .latest(device)
            .filter(|report| !report.held.is_empty())
        {
            None => ids.iter().all(|id| !relay.batch_heads.contains_key(id)),
            Some(report) if lacks(ids, &report.held) => true,
            Some(report) => self.snapshots.known.iter().any(|header| {
                header.body().frontier.iter().any(|(id, &(n, _))| {
                    !ids.contains(id) && report.held.get(id).is_none_or(|&(held, _)| held < n)
                })
            }),
        };
        state
            .current_device_ids()
            .iter()
            .filter(|(device, ids)| **device != self.fingerprint && waits(device, ids))
            .map(|(device, _)| *device)
            .collect()
    }

    /// Whether the relay has a current snapshot, as far as this device knows. One whose signer
    /// was removed is current no more (8.4, "Upload"), though the relay sends no new heads to the
    /// device that sent it the removal.
    fn has_a_snapshot(&self, relay: &DatabaseHeads) -> bool {
        let gone = self
            .relay_current()
            .filter(|header| !self.list.state().is_current(&header.body().signer))
            .map(|header| header.body().snapshot_id);
        [relay.snapshot, self.snapshots.current]
            .into_iter()
            .flatten()
            .any(|id| Some(id) != gone)
    }

    /// How long this device leaves the others before it to make a snapshot.
    fn turn(&self) -> u64 {
        let state = self.list.state();
        let before = state
            .current_device_ids()
            .keys()
            .filter(|&device| *device < self.fingerprint)
            .count();
        turn_after(before)
    }

    /// Whether this device may make a snapshot now: current and settled, joined, and with no
    /// other snapshot under way. Not while a cut-off is disputed or its removal not trusted
    /// (6.4): the reset that settles it may name a lower one than the snapshot would. Nor while
    /// this device holds more than a cut-off accepts, from the snapshot it started from: the
    /// content would have writes that its frontier may not name.
    fn may_make_snapshot(&self) -> bool {
        self.snapshots.making.is_none()
            && self.snapshots.made.is_none()
            && self.snapshots.putting.is_none()
            && self.snapshots.required.is_none()
            && self.target.is_none()
            && self.is_current_device()
            && self.lifecycle.is_settled()
            && !self.lifecycle.is_new_keys_needed()
            && !self.list.state().reset_advised()
            && !self.is_start_cut_off()
            && !self.lacks_deleted_batches()
    }

    /// Whether `frontier` names a batch above a cut-off.
    fn is_above_a_cutoff(&self, frontier: &Frontier) -> bool {
        let cutoffs = self.list.state().cutoffs();
        frontier
            .iter()
            .any(|(id, (n, _))| cutoffs.get(id).is_some_and(|cutoff| *n > cutoff.number))
    }

    /// The highest batch a frontier may name for each id: what the relay holds, and for a
    /// removed device's ids no more than its cut-off, the batches above it being set aside. What a
    /// reset named counts though the relay deleted it.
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
        ceiling.extend(self.named_and_gone());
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
            .rev()
            .find(|(_, (_, last_write))| *last_write <= core)
            .map(|(&(_, n), &(hash, _))| (n, hash));
        let chain = self
            .chains
            .get(&id)
            .filter(|chain| (low..=high).contains(&chain.number) && chain.last_write <= core)
            .map(|chain| (chain.number, chain.hash));
        let started = self.snapshots.started.as_ref().and_then(|started| {
            started
                .frontier
                .get(&id)
                .filter(|(n, _)| (low..=high).contains(n) && !started.broken)
                .filter(|_| started.writes.get(&id).is_some_and(|last| *last <= core))
                .copied()
        });
        [held, own, chain, started]
            .into_iter()
            .flatten()
            .max_by_key(|(n, _)| *n)
    }

    /// Whether the batches above `from` and up to `to` are enough for a new snapshot (8.4,
    /// "When"): more than the options say, and at least as large as the current snapshot, so
    /// that all the snapshots a database ever makes cost no more than its batches. As many
    /// writes as the current one covers count as as large: a false size in its header, which
    /// nothing but the blob would show, then does not put off the next one for good.
    fn is_worth_a_snapshot(
        &self,
        from: &BTreeMap<DeviceId, u64>,
        to: &BTreeMap<DeviceId, u64>,
    ) -> bool {
        let (transactions, bytes) = self.sizes_between(from, to);
        let current = self.current_header().map_or(0, |header| header.body().size);
        let is_as_large = || {
            let covered = self
                .current_header()
                .map_or(0, |header| self.writes_at(&header.body().frontier));
            self.writes_between(from, to) >= covered
        };
        (bytes >= current || is_as_large())
            && (transactions > self.options.snapshot_transactions
                || bytes > self.options.snapshot_bytes)
    }

    /// The last write of batch `number` of `id`, another device's or an own one, if it is known.
    fn last_write_of(&self, id: DeviceId, number: u64) -> Option<u64> {
        let held = self.held.get(&(id, number)).map(|link| link.last_write);
        held.or_else(|| self.snapshots.own.get(&(id, number)).map(|(_, last)| *last))
            .or_else(|| {
                let started = self.snapshots.started.as_ref()?;
                let (at, _) = started.frontier.get(&id)?;
                (*at == number).then(|| started.writes.get(&id).copied())?
            })
    }

    /// The writes a frontier covers, of the batches this device knows the last write of.
    fn writes_at(&self, frontier: &Frontier) -> u64 {
        frontier
            .iter()
            .filter_map(|(id, (number, _))| self.last_write_of(*id, *number))
            .fold(0, u64::saturating_add)
    }

    /// The writes of the batches above `from` and up to `to`.
    fn writes_between(&self, from: &BTreeMap<DeviceId, u64>, to: &BTreeMap<DeviceId, u64>) -> u64 {
        to.iter()
            .map(|(id, &top)| {
                let low = from.get(id).copied().unwrap_or(0);
                let before = self.last_write_of(*id, low).unwrap_or(0);
                let last = self.last_write_of(*id, top).unwrap_or(before);
                last.saturating_sub(before)
            })
            .fold(0, u64::saturating_add)
    }

    /// The bytes a write is taken to need in a batch whose size is not known: as many as one
    /// has in the current snapshot, and no fewer than [`WRITE_BYTES`].
    fn bytes_of_a_write(&self) -> u64 {
        self.current_header().map_or(WRITE_BYTES, |header| {
            let body = header.body();
            body.size
                .checked_div(self.writes_at(&body.frontier))
                .unwrap_or(WRITE_BYTES)
                .max(WRITE_BYTES)
        })
    }

    /// The transactions and sealed bytes of the batches above `from` and up to `to`. The file
    /// keeps no size of a batch: one this run did not see is counted from its writes.
    fn sizes_between(
        &self,
        from: &BTreeMap<DeviceId, u64>,
        to: &BTreeMap<DeviceId, u64>,
    ) -> (u64, u64) {
        let mut total = (0_u64, 0_u64);
        let write_bytes = self.bytes_of_a_write();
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
                .chain(self.held.range(range.clone()).map(|(&(_, n), _)| n))
                .chain(self.snapshots.own.range(range).map(|(&(_, n), _)| n))
                .collect();
            for number in numbers {
                let (transactions, bytes) = self
                    .snapshots
                    .sizes
                    .get(&(*id, number))
                    .copied()
                    .or_else(|| {
                        let before = match self.held.get(&(*id, number)) {
                            Some(link) => link.first_write.saturating_sub(1),
                            None if number == 1 => 0,
                            None => self.last_write_of(*id, number - 1)?,
                        };
                        let last = self.last_write_of(*id, number)?;
                        let writes = last.saturating_sub(before);
                        let bytes = writes
                            .saturating_mul(write_bytes)
                            .max(self.options.padding_minimum);
                        Some((writes, bytes))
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
        started_broken: bool,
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
                if let Some(started) = &mut self.snapshots.started {
                    started.broken = started_broken;
                }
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

mod stability;
#[cfg(test)]
mod tests;

/// How long a device waits to make a snapshot after `before` others.
fn turn_after(before: usize) -> u64 {
    TURN.saturating_mul(u64::try_from(before).unwrap_or(u64::MAX))
        .min(LONGEST_TURN)
}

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
