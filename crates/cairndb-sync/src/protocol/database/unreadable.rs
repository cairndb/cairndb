//! Batches that keep a device joining though everything else came (`spec/sync.md` section 7.3,
//! "Batches that fail their checks"): the relay gave bytes that fail the checks of
//! `spec/encryption.md` section 9.4, or transactions that wait for such a batch. Any current
//! device can have the relay store random bytes under a batch number. This device asks for them
//! again, takes the current snapshot if that covers them, and else goes on without them.

use std::collections::BTreeMap;

use super::DatabaseSync;
use crate::device_list::DeviceId;
use crate::protocol::message::Value;
use crate::snapshot::SnapshotId;

/// The least time between two exchanges that count, so that a fault that passes has the time to.
const ASK_AGAIN: u64 = 60 * 1000;
/// The exchanges after which this device goes on without a batch.
const EXCHANGES: u64 = 3;
/// The same for a removed device's batch at or below its cut-off. Work of other devices that saw it
/// is set aside without it. A device that holds that work makes a snapshot for one that joins,
/// at most 5 minutes later (8.4, "When").
const EXCHANGES_BELOW_CUTOFF: u64 = 10;

/// The batches that hold up a join, kept in memory only: a restart counts from the start.
#[derive(Debug, Default)]
pub(super) struct Unreadable {
    /// For each device id, the batch it stops at, and in how many exchanges it did.
    stops: BTreeMap<DeviceId, (u64, u64)>,
    /// When the relay is asked again; 0 while nothing holds the join up.
    ask_at: u64,
    /// Whether that time came since the last exchange that counted.
    due: bool,
    /// When an exchange ended while the core was at work: it counts once the core is done.
    ended: Option<u64>,
    /// The snapshot asked for last in place of such batches: each is tried once.
    tried: Option<SnapshotId>,
}

impl DatabaseSync {
    /// At the end of an exchange: counts each batch that the join stops at, and ends the join once
    /// nothing else is missing and each did often enough. The app was told of each batch
    /// refused, and this device goes on asking for them with every exchange.
    pub(super) fn count_unreadable_exchange(&mut self, now: u64) {
        let missing = self.missing_of_target();
        self.unreadable
            .stops
            .retain(|id, (at, _)| missing.get(id) == Some(at));
        if missing.is_empty() {
            self.unreadable = Unreadable::default();
        }
        if missing.is_empty() || !self.batches_allowed(now) {
            return;
        }
        if self.applying {
            self.unreadable.ended = Some(now);
            return;
        }
        if self.unreadable.ask_at == 0 || self.unreadable.due {
            let stopped = missing.iter().filter(|&(id, at)| self.stops_at(*id, *at));
            let stopped: Vec<(DeviceId, u64)> = stopped.map(|(id, at)| (*id, *at)).collect();
            for (id, at) in stopped {
                let (_, times) = self.unreadable.stops.entry(id).or_insert((at, 0));
                *times += 1;
            }
            self.unreadable.due = false;
            self.unreadable.ask_at = if self.unreadable.stops.is_empty() {
                0
            } else {
                now.saturating_add(ASK_AGAIN)
            };
        }
        if let Some(id) = self.snapshot_over(&missing) {
            self.unreadable.tried = Some(id);
            self.snapshot_required(&Value::Bytes(id.to_vec()), now);
        } else if self.holds_own_add() && missing.iter().all(|(id, at)| self.is_given_up(*id, *at))
        {
            self.unreadable = Unreadable::default();
            self.go_on_without_what_waits();
        }
    }

    /// The core is done with what it was handed: an exchange that ended before that counts now.
    pub(super) fn count_unreadable_applied(&mut self) {
        if !self.applying
            && let Some(ended) = self.unreadable.ended.take()
        {
            self.count_unreadable_exchange(ended);
        }
    }

    /// The current snapshot, if it covers a batch the join stops at and was not tried yet.
    fn snapshot_over(&self, missing: &BTreeMap<DeviceId, u64>) -> Option<SnapshotId> {
        let body = self.current_header()?.body();
        let covers = |(id, at): (&DeviceId, &u64)| {
            let covered = body.frontier.get(id).map_or(0, |(number, _)| *number);
            covered >= *at && self.times_stopped(*id) >= EXCHANGES && self.stops_at(*id, *at)
        };
        let is_new = self.unreadable.tried != Some(body.snapshot_id);
        (is_new && missing.iter().any(covers)).then_some(body.snapshot_id)
    }

    /// Whether this device goes on without batch `number` of `id` and those after it.
    fn is_given_up(&self, id: DeviceId, number: u64) -> bool {
        let is_removed = self.list.state().cutoffs().contains_key(&id);
        let exchanges = if is_removed {
            EXCHANGES_BELOW_CUTOFF
        } else {
            EXCHANGES
        };
        self.times_stopped(id) >= exchanges && self.stops_at(id, number)
    }

    fn times_stopped(&self, id: DeviceId) -> u64 {
        let stopped = self.unreadable.stops.get(&id);
        stopped.map_or(0, |(_, times)| *times)
    }

    /// Of each device id, the first batch below the target that is not processed; none when this
    /// device is not joining or does not know its target yet.
    fn missing_of_target(&self) -> BTreeMap<DeviceId, u64> {
        let Some(target) = self.target.as_ref().filter(|_| !self.is_recovering()) else {
            return BTreeMap::new();
        };
        let cutoffs = self.list.state().cutoffs();
        let missing = target.iter().filter_map(|(id, &there)| {
            let counts = cutoffs.get(id).map_or(there, |c| there.min(c.number));
            let processed = self.processed.get(id).copied().unwrap_or(0);
            (processed < counts).then_some((*id, processed + 1))
        });
        missing.collect()
    }

    /// Whether batch `number` of `id`, the first not processed, came and cannot be taken in: it
    /// failed its checks, its transactions wait for others, or, on a recovered device, which
    /// perhaps no other can give a key, it waits for one or found no room among those that do.
    /// Nothing after it can be taken in before it.
    fn stops_at(&self, id: DeviceId, number: u64) -> bool {
        let keyless = |batch: &super::WaitingBatch| {
            (batch.device_id, batch.number) == (id, number) && batch.key_of.is_some()
        };
        self.refused.contains(&id)
            || self.pending.contains_key(&(id, number))
            || self.is_recovered()
                && (self.no_room.contains_key(&id) || self.waiting.iter().any(keyless))
    }

    /// When the relay is asked again for the batches a join stops at.
    pub(super) fn unreadable_wakes_at(&self) -> Option<u64> {
        (self.unreadable.ask_at > 0 && self.target.is_some()).then_some(self.unreadable.ask_at)
    }

    /// The time to ask the relay again has passed: an exchange starts.
    pub(super) fn unreadable_tick(&mut self, now: u64) {
        if self.unreadable_wakes_at().is_some_and(|at| now >= at) {
            self.unreadable.ask_at = now.saturating_add(ASK_AGAIN);
            self.unreadable.due = true;
            self.ask_for_heads();
        }
    }
}
