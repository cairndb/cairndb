//! The wait before what the relay had no room for (`quotaExceeded`) goes again (`spec/sync.md`
//! section 7.5, "No room").

/// The longest wait.
const LONGEST_WAIT: u64 = 60 * 60 * 1000;

/// `retryLater` the first time, then twice as long each time, up to an hour. Room found starts
/// it anew.
#[derive(Debug, Default)]
pub(super) struct RoomWait {
    /// When it ends; 0 while nothing waits.
    again_at: u64,
    /// How often in a row the relay had no room.
    times: u32,
}

impl RoomWait {
    /// The relay had no room. Returns when the wait ends: one under way goes on.
    pub(super) fn refused(&mut self, now: u64, retry_later: u64) -> u64 {
        if self.again_at == 0 {
            let factor = 1u64.checked_shl(self.times).unwrap_or(u64::MAX);
            let wait = retry_later.saturating_mul(factor);
            self.again_at = now.saturating_add(wait.min(LONGEST_WAIT.max(retry_later)));
            self.times = self.times.saturating_add(1);
        }
        self.again_at
    }

    /// The relay had room.
    pub(super) fn room_found(&mut self) {
        self.times = 0;
    }

    /// Whether the relay had no room the last time.
    pub(super) fn was_refused(&self) -> bool {
        self.times > 0
    }

    pub(super) fn ends_at(&self) -> Option<u64> {
        (self.again_at > 0).then_some(self.again_at)
    }

    pub(super) fn has_ended(&self, now: u64) -> bool {
        self.ends_at().is_some_and(|at| now >= at)
    }

    /// Ends it now.
    pub(super) fn end(&mut self) {
        self.again_at = 0;
    }
}
