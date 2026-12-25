//! Ids left to another copy of the files (`spec/storage.md` section 4.5) whose keys this device
//! removed: that is how the person says that the other copy is gone, so what no batch holds of
//! their writes may go on under this device's new keys (`spec/sync.md` section 7.9).

use std::collections::BTreeMap;

use super::DatabaseSync;
use crate::device_list::{DeviceId, Fingerprint, Hash, Kind, device_id};
use crate::protocol::events::Action;

/// An id left to another copy of the files whose keys this device removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftId {
    /// The id.
    pub device_id: DeviceId,
    /// Whether nothing the relay said speaks against moving its writes: it shows no batch of the
    /// id that this device lacks, and no other copy of this file may have the same removal.
    pub may_move: bool,
    /// The ids of the devices that the removed keys added since the copy was made. Each may be
    /// the other copy, under new keys.
    pub added: Vec<DeviceId>,
}

impl DatabaseSync {
    /// The highest number of an entry of the device list, for
    /// [`SyncState::left_ids`](crate::protocol::SyncState::left_ids).
    #[must_use]
    pub fn list_number(&self) -> u64 {
        let numbers = self.list.entries().map(|entry| entry.body().number);
        numbers.max().unwrap_or(0)
    }

    /// Those of `left` ([`SyncState::left_ids`](crate::protocol::SyncState::left_ids)) that are
    /// not decided and whose keys one of the entries `own_removals`
    /// ([`SyncState::own_removals`](crate::protocol::SyncState::own_removals)) removed. The relay
    /// takes a removal only from a device that has seen every other entry, so of two copies that
    /// remove the same keys, only one gets this answer. None before the relay stored the removal,
    /// nor before this device took in all that the relay has.
    #[must_use]
    pub fn left_to_decide(
        &self,
        left: &BTreeMap<DeviceId, u64>,
        own_removals: &[Hash],
    ) -> Vec<LeftId> {
        if left.values().all(|number| *number == 0) || !self.has_all_for_left_ids() {
            return Vec::new();
        }
        let undecided = left.iter().filter(|(_, number)| **number > 0);
        undecided
            .filter_map(|(id, &number)| self.left_id(*id, number, own_removals))
            .collect()
    }

    fn has_all_for_left_ids(&self) -> bool {
        self.relay.is_some()
            && !self.heads_due
            && !self.in_flight
            && self.pending_down() == 0
            && self.pending.is_empty()
            && self.is_current_device()
            && self.outbox_entries.is_empty()
            && self.reports.core_known
            && self.lifecycle.is_settled()
    }

    pub(super) fn left_id(
        &self,
        id: DeviceId,
        number: u64,
        own_removals: &[Hash],
    ) -> Option<LeftId> {
        // Of a number given up, the app was told then, with all that follows.
        if !self.list.state().cutoffs().contains_key(&id) || self.stopped_at(&id).is_some() {
            return None;
        }
        let mut known = self.list.state().known_device_ids().iter();
        let device = *known.find(|(_, ids)| ids.contains(&id))?.0;
        let mut removers = Vec::new();
        let mut only_here = true;
        for entry in self.list.entries() {
            if matches!(&entry.body().kind, Kind::RemoveDevice { device: gone, .. } if *gone == device)
            {
                if own_removals.contains(&entry.hash()) {
                    removers.push(entry.body().signer);
                } else {
                    // Another device's: its cut-off may count what this one cannot see.
                    only_here = false;
                }
            }
        }
        // A copy of this file has the same removal, and the keys that signed it.
        let is_copied = |signer: &Fingerprint| {
            let known = self.list.state().known_device_ids().get(signer);
            known.is_none_or(|ids| ids.iter().any(|id| self.copied_ids.contains_key(id)))
        };
        let there = self.relay.as_ref().map(|relay| &relay.batch_heads);
        let there = there.and_then(|heads| heads.get(&id)).copied().unwrap_or(0);
        (!removers.is_empty()).then(|| LeftId {
            device_id: id,
            may_move: only_here
                && !removers.iter().any(is_copied)
                && there <= self.last_held(id, u64::MAX).number,
            added: self.added_by_since(&device, number),
        })
    }

    /// The ids of the devices, but for this one, that `signer` added in an entry above `number`.
    fn added_by_since(&self, signer: &Fingerprint, number: u64) -> Vec<DeviceId> {
        let entries = self.list.entries().map(crate::device_list::Entry::body);
        let entries = entries.filter(|body| body.signer == *signer && body.number > number);
        entries
            .filter_map(|body| match &body.kind {
                Kind::AddDevice { device_keys } => Some(device_keys.fingerprint()),
                _ => None,
            })
            .filter(|added| !self.is_own_key(added))
            .map(|added| device_id(&self.sync_id, &added))
            .collect()
    }

    /// The writes of `device_id`, an id left to another copy, stay under it, where they count
    /// nowhere: the app is told, as of one batch.
    pub(crate) fn left_stays(&mut self, device_id: &DeviceId, out: &mut Vec<Action>) {
        self.left_out_own(device_id, 1, out);
    }
}
