//! Own batches the relay has no room for (`spec/sync.md` section 7.5, "No room"): they go again
//! later, and nothing else waits for them but what this device writes meanwhile.

use std::collections::BTreeSet;

use super::room_wait::RoomWait;
use super::{DatabaseSync, StatusError};
use crate::device_list::DeviceId;
use crate::protocol::codes::ErrorCode;

/// The own device ids with a batch refused with `quotaExceeded`, until the relay stores a batch.
/// None of their batches goes while the wait is under way. In memory only: a new start of the app
/// tries at once.
#[derive(Debug, Default)]
pub(super) struct RefusedBatches {
    ids: BTreeSet<DeviceId>,
    wait: RoomWait,
}

impl RefusedBatches {
    /// Whether the relay had no room for a batch of `id`, also while it is asked again.
    pub(super) fn contains(&self, id: &DeviceId) -> bool {
        self.ids.contains(id)
    }

    /// Whether the batches of `id` wait now.
    pub(super) fn holds_back(&self, id: &DeviceId) -> bool {
        self.wait.ends_at().is_some() && self.contains(id)
    }

    /// Whether the next batch only asks if there is room now: it goes alone, so that a try costs
    /// little traffic while there is none.
    pub(super) fn asks_for_room(&self) -> bool {
        !self.ids.is_empty()
    }

    pub(super) fn forget(&mut self, id: &DeviceId) {
        self.ids.remove(id);
    }

    /// The relay stored a batch.
    pub(super) fn room_found(&mut self) {
        self.ids.clear();
        self.wait.start_anew();
    }
}

impl DatabaseSync {
    /// The relay has no room for a batch of `id`.
    pub(super) fn batch_has_no_room(&mut self, id: DeviceId, now: u64) {
        self.refused_batches.ids.insert(id);
        let retry_later = self.options.retry_later;
        self.refused_batches.wait.refused(now, retry_later);
        // This is the last error now ([`Self::room_error`]).
        self.error = None;
    }

    /// The relay refused a `putBatches` of the batches `sent` as a whole for lack of room.
    pub(crate) fn put_has_no_room(&mut self, sent: &[(DeviceId, u64)], now: u64) {
        self.batches_lost();
        for (id, _) in sent {
            self.batch_has_no_room(*id, now);
        }
    }

    fn batches_wait_for_room(&self) -> bool {
        !self
            .refused_batches
            .ids
            .is_disjoint(&self.waiting_own_ids())
            || self
                .again
                .device_id()
                .is_some_and(|id| self.refused_batches.contains(&id))
    }

    /// When the batches refused go again; none while no batch waits for that.
    pub(super) fn refused_batches_wake_at(&self) -> Option<u64> {
        let ends_at = self.refused_batches.wait.ends_at();
        ends_at.filter(|_| self.batches_wait_for_room())
    }

    pub(super) fn refused_batches_tick(&mut self, now: u64) {
        self.refused_batches.wait.tick(now);
    }

    /// The app asks for sync itself: all that the relay had no room for goes at once. If there
    /// still is none, the waits after that start anew, so that an app that asks often does not
    /// lengthen them.
    pub(super) fn ask_for_room(&mut self) {
        // The relay's refusal to create the database.
        let code = self.error.and_then(|error| error.code);
        if code == Some(ErrorCode::QuotaExceeded) {
            self.error = None;
        }
        self.refused_batches.wait.start_anew();
        self.refused_grants_go_at_once();
        self.snapshot_goes_at_once();
    }

    /// While something waits for room on the relay, the error for the status: that it does, and
    /// when it goes again. A new connection does not end it. It is worked out from what waits, so
    /// it goes once nothing does.
    pub(super) fn room_error(&self) -> Option<StatusError> {
        let batches = self.refused_batches.wait.shown_at();
        let waits = [
            batches.filter(|_| self.batches_wait_for_room()),
            self.refused_grants_shown_at(),
            self.snapshot_room_shown_at(),
        ];
        let code = ErrorCode::QuotaExceeded;
        let again_at = waits.into_iter().flatten().min()?;
        Some(StatusError {
            name: code.name(),
            code: Some(code),
            retry_at: Some(again_at),
        })
    }
}

#[cfg(test)]
mod tests;
