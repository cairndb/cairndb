//! What a removed device sent above its cut-off (`spec/sync.md` section 6.6): it is set aside,
//! up to a fixed amount for each device id and for all of them. The batches beyond, and all those
//! of an id that nothing in the list vouches for, are left out: not opened, not kept and not
//! asked for, until the list changes so that they no longer are.

use super::DatabaseSync;
use crate::device_list::DeviceId;
use crate::protocol::events::Action;
use crate::protocol::state::RemovedWork;

/// The most a device sets aside of one device id above one cut-off, as [`cost`] counts it; the
/// last batch may pass it. That is some 60,000 small edits: far more than honest work done
/// before a device learns that it was removed, and little on a phone's disk.
pub(super) const MAX_REMOVED_WORK: u64 = 16 << 20;

/// The most a device sets aside of all device ids of a database, each above its cut-off as it is
/// now; the last batch may pass it. A device removed with others it added has several ids.
pub(super) const MAX_REMOVED_WORK_OF_ALL: u64 = 64 << 20;

/// What the core keeps with each transaction set aside, about, in bytes.
const ROW: usize = 100;

/// What setting `transactions` aside costs: their bytes, and what is kept with each.
pub(super) fn cost(transactions: &[Vec<u8>]) -> usize {
    transactions.iter().map(|bytes| bytes.len() + ROW).sum()
}

impl DatabaseSync {
    /// Whether the batch is above a removed device's cut-off, where nothing counts. One that no
    /// key opens there is, as a rule, sealed under the key of an epoch the device began itself,
    /// which its removal made void: no fault to tell the app of.
    pub(super) fn is_above_cutoff(&self, device_id: DeviceId, number: u64) -> bool {
        self.cutoff_number(device_id).is_some_and(|n| number > n)
    }

    fn cutoff_number(&self, device_id: DeviceId) -> Option<u64> {
        let cutoffs = self.list.state().cutoffs();
        cutoffs.get(&device_id).map(|cutoff| cutoff.number)
    }

    /// Whether batch `number` is left out: it is above the cut-off, and nothing in the list
    /// vouches for its device, or as much work as a device keeps is set aside already, of its
    /// device id or of all.
    pub(super) fn is_left_out(&self, device_id: DeviceId, number: u64) -> bool {
        self.is_above_cutoff(device_id, number)
            && (self.list.state().unfounded().contains(&device_id)
                || self.work_set_aside(device_id) >= MAX_REMOVED_WORK
                || self.all_work_set_aside() >= MAX_REMOVED_WORK_OF_ALL)
    }

    /// Whether every batch of `device_id` still to fetch is left out.
    pub(super) fn is_rest_left_out(&self, device_id: DeviceId) -> bool {
        let fetched = self.fetched.get(&device_id).copied().unwrap_or(0);
        self.is_left_out(device_id, fetched.saturating_add(1))
    }

    /// What is set aside above the cut-off of `device_id` as it is now. What was above a higher
    /// one still is; what was above a lower one may not be, and no longer counts.
    fn work_set_aside(&self, device_id: DeviceId) -> u64 {
        self.removed_work
            .get(&device_id)
            .filter(|work| self.is_above_cutoff(device_id, work.cutoff.saturating_add(1)))
            .map_or(0, |work| work.bytes)
    }

    fn all_work_set_aside(&self) -> u64 {
        let ids = self.removed_work.keys();
        ids.map(|&id| self.work_set_aside(id))
            .fold(0, u64::saturating_add)
    }

    /// Batch `number` of `device_id`, of `transactions`, is about to be set aside: counted, if
    /// it is above the cut-off.
    pub(super) fn count_removed_work(
        &mut self,
        device_id: DeviceId,
        number: u64,
        transactions: &[Vec<u8>],
        out: &mut Vec<Action>,
    ) {
        let Some(cutoff) = self.cutoff_number(device_id).filter(|&n| number > n) else {
            return;
        };
        let bytes = u64::try_from(cost(transactions)).unwrap_or(u64::MAX);
        let work = RemovedWork {
            cutoff,
            bytes: self.work_set_aside(device_id).saturating_add(bytes),
        };
        self.removed_work.insert(device_id, work);
        out.push(Action::RemovedWork {
            sync_id: self.sync_id,
            device_id,
            work,
        });
    }
}
