//! What is stable, for the snapshot rules and the caller (`spec/sync.md` sections 8.2 and
//! 8.3, and 7.10 "Deleting content"): the batches a device holds for those rules, the stable
//! batches told to the caller as last write numbers, and the compaction gate.

use std::collections::BTreeMap;

use super::super::DatabaseSync;
use super::Writes;
use crate::batch::{HeldBatches, Link};
use crate::device_list::{DeviceId, Fingerprint, Hash};
use crate::protocol::events::{Action, FrontierBatch};
use crate::report::Stability;

/// The batches a device holds for the snapshot rules: those taken in, its own (from the chains
/// recorded), and those named by the snapshot it started from.
pub(super) struct Holding<'a> {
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
        self.sync.started_link(*device_id, number)
    }
}

impl DatabaseSync {
    pub(super) fn holding(&self) -> Holding<'_> {
        Holding { sync: self }
    }

    /// The frontier batch of `device_id` in the snapshot this device started from, with its
    /// number, while that snapshot is not broken: the device holds it, though it never took it
    /// in (8.4, "Counts"). Its writes are those the content held of that id.
    pub(in crate::protocol::database) fn started_batch(
        &self,
        device_id: DeviceId,
    ) -> Option<(u64, Link)> {
        let started = self.snapshots.started.as_ref().filter(|s| !s.broken)?;
        let &(number, hash) = started.frontier.get(&device_id)?;
        let last_write = started.writes.get(&device_id).copied()?;
        let link = Link {
            hash,
            previous: [0; 32],
            first_write: 0,
            last_write,
            quarantined: false,
        };
        Some((number, link))
    }

    /// Whether a cut-off names a batch below the frontier of the snapshot this device started
    /// from, which it never held: it cannot tell which of that device's writes stay, so it takes
    /// in none, and shows fewer records than the others for good (6.6).
    pub(in crate::protocol::database) fn starts_above_a_cutoff(&self) -> bool {
        self.list.state().cutoffs().iter().any(|(id, cutoff)| {
            cutoff.number > 0
                && !self.own_ids.contains(id)
                && self
                    .started_batch(*id)
                    .is_some_and(|(number, _)| cutoff.number < number)
                && self.received_link(*id, cutoff.number).is_none()
                && self.own_batch_named(*id, cutoff).is_none()
        })
    }

    /// The signer of the snapshot this device started from, while it is not broken.
    pub(in crate::protocol::database) fn started_signer(&self) -> Option<Fingerprint> {
        self.snapshots
            .started
            .as_ref()
            .filter(|s| !s.broken)
            .map(|s| s.signer)
    }

    /// Batch `number` of `device_id` as the snapshot this device started from names it.
    fn started_link(&self, device_id: DeviceId, number: u64) -> Option<Link> {
        self.started_batch(device_id)
            .filter(|(at, _)| *at == number && number > 0)
            .map(|(_, link)| link)
    }

    /// Batch `number` of `device_id` as received: held, or else named by the frontier of the
    /// snapshot this device started from (8.4, "Counts"). For cut-offs these count alike
    /// (6.6, 7.7 step 2, 7.8 step 3).
    pub(in crate::protocol::database) fn received_link(
        &self,
        device_id: DeviceId,
        number: u64,
    ) -> Option<Link> {
        self.held
            .get(&(device_id, number))
            .copied()
            .or_else(|| self.started_link(device_id, number))
    }

    /// The hash of batch `number` of `device_id` among the batches held for the snapshot rules.
    pub(in crate::protocol::database) fn held_hash(
        &self,
        device_id: DeviceId,
        number: u64,
    ) -> Option<Hash> {
        self.holding()
            .link(&device_id, number)
            .map(|link| link.hash)
    }

    /// Tells the caller when the stable batches, as last write numbers, or whether a current
    /// device's latest settled report shows transactions quarantined, changed (7.10,
    /// "Deleting content"). Only a current device deletes content.
    pub(super) fn tell_stable(
        &mut self,
        stability: &Stability<Fingerprint, DeviceId>,
        out: &mut Vec<Action>,
    ) {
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
    pub(super) fn compaction_gate(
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
}
