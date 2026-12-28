//! The relay's deletion pass (`spec/sync.md` sections 6.7, 8.4 and 10.3): the batches a
//! snapshot covers, once it has been current for the grace period; snapshots no longer
//! current, with their blobs, after the same period; the batches a removed device stored above
//! its cut-off, 90 days after the cut-off was last set or moved; attachment content a current
//! device asked to delete, after its own grace period; and blobs left unfinished.
//! Each database keeps in the store when it next has something to delete, so a pass reads only
//! the databases due.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_sync::device_list::{Hash, SyncId};
use cairndb_sync::snapshot::SnapshotHeader;

use crate::access::Access;
use crate::relay::{Refusal, Relay, internal};
use crate::settings::{BEYOND_CUTOFF_KEPT, CLOCK_JUMP, MINUTE};
use crate::store::RelayStore;
use crate::transaction::failed;

/// How often [`Relay::tick`] looks for deletions due.
pub(crate) const SWEEP_INTERVAL: u64 = 60 * MINUTE;
/// The databases one pass goes through; the rest wait for the next tick.
const SWEEP_DATABASES: usize = 16;
/// The unfinished blobs one pass deletes; the rest wait for the next tick.
const SWEEP_BLOBS: usize = 1_000;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// Deletes what is due at `now`, at most once every [`SWEEP_INTERVAL`] unless work is
    /// left: up to 1,000 blobs unfinished for their lifetime, then, for up to 16 databases
    /// whose deletions are due, what is due in each, one transaction per database and at most
    /// [`Settings::deletion_batches`](crate::Settings::deletion_batches) batches and marked
    /// attachment blobs in each. A
    /// store failure leaves the work for a later pass.
    ///
    /// The store keeps when the last pass ran. While `now` is more than a day past it, the
    /// pass is held back, every hour, so that a clock set wrong deletes nothing early, until
    /// [`Settings::accept_clock`](crate::Settings::accept_clock) accepts the clock at start;
    /// [`Relay::take_held_deletions`] tells the server, to warn. A store that never ran a pass
    /// has nothing to delete yet, and records the time.
    pub(crate) fn sweep(&mut self, now: u64) {
        if now < self.next_sweep {
            return;
        }
        self.next_sweep = now.saturating_add(SWEEP_INTERVAL);
        self.sweep_left = false;
        let Ok(last) = self.store.last_sweep() else {
            return;
        };
        if let Some(last) = last
            && now > last.saturating_add(CLOCK_JUMP)
            && !self.settings.accept_clock
        {
            self.held = Some(now - last);
            return;
        }
        // Once accepted, the time is the last pass's, and the check holds again.
        self.settings.accept_clock = false;
        let unfinished = now.saturating_sub(self.settings.unfinished_blob_lifetime);
        // In a transaction, so that a blob never loses its parts and keeps its row.
        let Ok(count) = self.atomically(|relay| {
            relay.store.set_last_sweep(now).map_err(failed)?;
            relay
                .store
                .delete_unfinished_blobs_until(unfinished, SWEEP_BLOBS)
                .map_err(failed)
        }) else {
            return;
        };
        let mut more = count == SWEEP_BLOBS;
        let Ok(due) = self.store.sweeps_due(now, SWEEP_DATABASES) else {
            return;
        };
        let is_full = due.len() == SWEEP_DATABASES;
        // One that fails is tried again in an hour, so that it holds up neither the others of this
        // pass nor those that wait for the next.
        for sync_id in due {
            let left = self.atomically(|relay| {
                relay
                    .sweep_database(&sync_id, now)
                    .map_err(|refusal| refusal.code)
            });
            let went_on = left.is_ok()
                || self
                    .atomically(|relay| {
                        let later = now.saturating_add(SWEEP_INTERVAL);
                        relay
                            .store
                            .set_sweep_at(&sync_id, Some(later))
                            .map_err(failed)
                    })
                    .is_ok();
            more |= left == Ok(true) || (is_full && went_on);
        }
        if more {
            self.next_sweep = now;
            self.sweep_left = true;
        }
    }

    /// Notes that the database has something to delete at `at`, unless something is due
    /// sooner.
    pub(crate) fn sweep_by(&mut self, sync_id: &SyncId, at: u64) -> Result<(), Refusal> {
        let due = self.store.sweep_at(sync_id).map_err(internal)?;
        if due.is_none_or(|due| at < due) {
            self.store
                .set_sweep_at(sync_id, Some(at))
                .map_err(internal)?;
        }
        Ok(())
    }

    /// Deletes what is due at `now` in one database, up to [`SWEEP_BATCHES`] batches, and
    /// keeps when the next deletion is due: `now` again when batches due are left, which it
    /// returns as true.
    fn sweep_database(&mut self, sync_id: &SyncId, now: u64) -> Result<bool, Refusal> {
        let grace = self.settings.snapshot_grace;
        let mut next = None;
        let mut budget = self.settings.deletion_batches;
        let deleted = self.store.deleted(sync_id).map_err(internal)?;
        let mut kept = Vec::new();
        let mut gone = Vec::new();
        let snapshots = self.store.snapshots(sync_id).map_err(internal)?;
        // With none current, the last one stays: see `snapshot_to_start_from`.
        let last = snapshots.len().saturating_sub(1);
        for (at, snapshot) in snapshots.into_iter().enumerate() {
            let due = snapshot
                .replaced
                .unwrap_or(snapshot.made)
                .saturating_add(grace);
            if snapshot.replaced.is_some() {
                if at == last {
                    kept.push(snapshot.header);
                } else if due <= now {
                    gone.push(snapshot.header);
                } else {
                    sooner(&mut next, due);
                    kept.push(snapshot.header);
                }
                continue;
            }
            // The current snapshot: the batches it covers that are still stored.
            if let Ok(header) = SnapshotHeader::decode(&snapshot.header) {
                let covered: Vec<_> = header
                    .body()
                    .frontier
                    .iter()
                    .filter(|(id, (number, _))| deleted.get(*id).copied().unwrap_or(0) < *number)
                    .map(|(id, (number, _))| (*id, *number))
                    .collect();
                if !covered.is_empty() && due > now {
                    sooner(&mut next, due);
                } else {
                    for (id, number) in covered {
                        budget -= self
                            .store
                            .delete_batches_through(sync_id, &id, number, budget)
                            .map_err(internal)?;
                        if budget == 0 {
                            break;
                        }
                    }
                }
            }
            kept.push(snapshot.header);
        }
        let named: BTreeSet<Hash> = kept
            .iter()
            .filter_map(|h| SnapshotHeader::decode(h).ok())
            .map(|h| h.body().address)
            .collect();
        // A blob goes with its header only if it is snapshot content no kept header names:
        // never an attachment, whatever a header says.
        for header in gone {
            if let Ok(decoded) = SnapshotHeader::decode(&header) {
                let address = decoded.body().address;
                let content = self
                    .store
                    .blob(sync_id, &address)
                    .map_err(internal)?
                    .is_some_and(|blob| blob.snapshot);
                if content && !named.contains(&address) {
                    self.store
                        .delete_blob(sync_id, &address)
                        .map_err(internal)?;
                }
            }
            self.store
                .delete_snapshot(sync_id, &header)
                .map_err(internal)?;
        }
        if budget > 0 {
            budget -= self.delete_marked(sync_id, &named, now, &mut next, budget)?;
        }
        if budget > 0 {
            budget -= self.delete_beyond_cutoffs(sync_id, now, &mut next, budget)?;
        }
        // With the budget spent, batches due may be left: the next tick goes on.
        let more = budget == 0;
        if more {
            next = Some(now);
        }
        self.store.set_sweep_at(sync_id, next).map_err(internal)?;
        Ok(more)
    }

    /// Deletes the attachment content whose first mark still standing is older than the
    /// grace period (4.1). A mark stands while its device is current: the marks of a removed
    /// device are dropped when its removal is stored, and checked again here. Content a kept
    /// snapshot header names stays. Deletes at most `budget` blobs, each counted as one
    /// batch, and returns how many; keeps in `next` when a mark is due later.
    fn delete_marked(
        &mut self,
        sync_id: &SyncId,
        named: &BTreeSet<Hash>,
        now: u64,
        next: &mut Option<u64>,
        budget: usize,
    ) -> Result<usize, Refusal> {
        let marks = self.store.blob_marks(sync_id).map_err(internal)?;
        if marks.is_empty() {
            return Ok(0);
        }
        let mut deleted = 0;
        let grace = self.settings.attachment_grace;
        let state = self.database(sync_id)?.list.state();
        let mut first: BTreeMap<Hash, u64> = BTreeMap::new();
        for mark in marks.iter().filter(|m| state.is_current(&m.device)) {
            let at = first.entry(mark.address).or_insert(mark.at);
            *at = (*at).min(mark.at);
        }
        for (address, at) in first {
            let due = at.saturating_add(grace);
            if named.contains(&address) {
                continue;
            }
            if due > now {
                sooner(next, due);
            } else if deleted < budget {
                self.store
                    .delete_blob(sync_id, &address)
                    .map_err(internal)?;
                deleted += 1;
            } else {
                // The budget is spent; the caller sweeps again at once.
                break;
            }
        }
        Ok(deleted)
    }

    /// Deletes up to `budget` of the batches removed devices stored above their cut-offs, 90
    /// days after the cut-off was last set or moved, by the list as it is now: a reset since
    /// may have moved a cut-off or brought a device back. Keeps in `next` when more is due;
    /// returns how many it deleted.
    fn delete_beyond_cutoffs(
        &mut self,
        sync_id: &SyncId,
        now: u64,
        next: &mut Option<u64>,
        budget: usize,
    ) -> Result<usize, Refusal> {
        let heads = self.store.batch_heads(sync_id).map_err(internal)?;
        let db = self.database(sync_id)?;
        let state = db.list.state();
        let mut beyond = Vec::new();
        for device in state.removed() {
            for id in state.known_device_ids().get(device).into_iter().flatten() {
                let Some(&(cutoff, changed)) = db.cutoffs().get(id) else {
                    continue;
                };
                if heads.get(id).is_some_and(|head| *head > cutoff) {
                    let due = changed.saturating_add(BEYOND_CUTOFF_KEPT);
                    if due <= now {
                        beyond.push((*id, cutoff));
                    } else {
                        sooner(next, due);
                    }
                }
            }
        }
        let mut deleted = 0;
        for (id, cutoff) in beyond {
            if deleted == budget {
                break;
            }
            deleted += self
                .store
                .delete_batches_above(sync_id, &id, cutoff, budget - deleted)
                .map_err(internal)?;
        }
        Ok(deleted)
    }
}

/// Keeps the sooner of `next` and `at` in `next`.
fn sooner(next: &mut Option<u64>, at: u64) {
    *next = Some(next.map_or(at, |next| next.min(at)));
}
