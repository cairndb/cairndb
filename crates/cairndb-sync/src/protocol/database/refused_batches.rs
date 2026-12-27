//! Own batches the relay has no room for (`spec/sync.md` section 7.5, "No room"): they go again
//! later, and nothing else waits for them but what this device writes meanwhile.

use std::collections::BTreeSet;

use super::room_wait::RoomWait;
use super::{DatabaseSync, StatusError};
use crate::device_list::DeviceId;
use crate::protocol::codes::ErrorCode;

/// The own device ids with a batch refused with `quotaExceeded`: none of their batches goes
/// before the wait ends. In memory only: a new start of the app tries at once.
#[derive(Debug, Default)]
pub(super) struct RefusedBatches {
    ids: BTreeSet<DeviceId>,
    wait: RoomWait,
}

impl RefusedBatches {
    pub(super) fn holds_back(&self, id: &DeviceId) -> bool {
        self.ids.contains(id)
    }

    /// Whether the next batch only asks if there is room now: it goes alone, so that a try costs
    /// little traffic while there is none.
    pub(super) fn asks_for_room(&self) -> bool {
        self.wait.was_refused()
    }

    /// The batches may go again now.
    fn end_wait(&mut self) {
        self.ids.clear();
        self.wait.end();
    }
}

impl DatabaseSync {
    /// The relay has no room for a batch of `id`.
    pub(super) fn batch_has_no_room(&mut self, id: DeviceId, now: u64) {
        self.refused_batches.ids.insert(id);
        let again_at = self
            .refused_batches
            .wait
            .refused(now, self.options.retry_later);
        let code = ErrorCode::QuotaExceeded;
        self.set_error(code.name(), Some(code), Some(again_at));
    }

    /// The relay refused a `putBatches` of the batches `sent` as a whole for lack of room.
    pub(crate) fn put_has_no_room(&mut self, sent: &[(DeviceId, u64)], now: u64) {
        self.batches_lost();
        for (id, _) in sent {
            self.batch_has_no_room(*id, now);
        }
    }

    /// The relay stored an own batch: the next one it has no room for waits `retryLater` again.
    pub(super) fn batch_found_room(&mut self) {
        self.refused_batches.wait.room_found();
        if self.is_quota_error() {
            self.error = None;
        }
    }

    /// When the batches refused go again; none while no batch waits for that.
    pub(super) fn refused_batches_wake_at(&self) -> Option<u64> {
        let ids = &self.refused_batches.ids;
        let waits = !ids.is_empty() && !ids.is_disjoint(&self.waiting_own_ids());
        self.refused_batches.wait.ends_at().filter(|_| waits)
    }

    pub(super) fn refused_batches_tick(&mut self, now: u64) {
        if self.refused_batches.wait.has_ended(now) {
            self.refused_batches.end_wait();
        }
    }

    /// The app asks for sync itself: all that the relay had no room for goes at once. The waits
    /// after it are as long as if it had not.
    pub(super) fn ask_for_room(&mut self) {
        if self.is_quota_error() {
            self.error = None;
        }
        self.refused_batches.end_wait();
        self.send_refused_grants();
    }

    /// The error for the status: while something waits for room on the relay, that it does and
    /// when it goes again, unless another error came since. A new connection does not hide it.
    pub(super) fn shown_error(&self) -> Option<StatusError> {
        let waits = [
            self.refused_batches_wake_at(),
            self.refused_grants_wake_at(),
        ];
        let again_at = waits.into_iter().flatten().min();
        if again_at.is_none() || !(self.error.is_none() || self.is_quota_error()) {
            return self.error;
        }
        let code = ErrorCode::QuotaExceeded;
        Some(StatusError {
            name: code.name(),
            code: Some(code),
            retry_at: again_at,
        })
    }

    fn is_quota_error(&self) -> bool {
        let code = self.error.and_then(|error| error.code);
        code == Some(ErrorCode::QuotaExceeded)
    }
}

#[cfg(test)]
mod tests;
