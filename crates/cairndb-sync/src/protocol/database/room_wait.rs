//! The wait before what the relay had no room for (`quotaExceeded`) goes again (`spec/sync.md`
//! section 7.5, "No room").

/// The longest wait.
pub(super) const LONGEST_WAIT: u64 = 60 * 60 * 1000;

/// `retryLater` the first time, then twice as long each time, up to an hour. It starts anew once
/// the relay has room, or the app asks for a try.
#[derive(Debug, Default)]
pub(super) struct RoomWait {
    /// When the wait ends, or ended.
    again_at: u64,
    /// Whether it is under way.
    is_running: bool,
    /// How often in a row the relay had no room.
    times: u32,
}

impl RoomWait {
    /// The relay had no room at `now`. Returns when the wait ends: one under way goes on.
    pub(super) fn refused(&mut self, now: u64, retry_later: u64) -> u64 {
        if !self.is_running || self.again_at <= now {
            let factor = 1u64.checked_shl(self.times).unwrap_or(u64::MAX);
            let wait = retry_later.saturating_mul(factor);
            self.again_at = now.saturating_add(wait.min(LONGEST_WAIT.max(retry_later)));
            self.times = self.times.saturating_add(1);
            self.is_running = true;
        }
        self.again_at
    }

    /// The relay had room, or the app asks for a try: no wait, and the next one is the first.
    pub(super) fn start_anew(&mut self) {
        *self = Self::default();
    }

    /// Whether the last wait ended the longest wait ago, or longer.
    pub(super) fn ended_long_ago(&self, now: u64) -> bool {
        now >= self.again_at.saturating_add(LONGEST_WAIT)
    }

    /// When the wait under way ends.
    pub(super) fn ends_at(&self) -> Option<u64> {
        self.is_running.then_some(self.again_at)
    }

    /// The time for the status: when the wait ends, or, while the try after it has no answer, when
    /// it ended.
    pub(super) fn shown_at(&self) -> Option<u64> {
        (self.times > 0).then_some(self.again_at)
    }

    /// Ends the wait if its time has come, and says so.
    pub(super) fn tick(&mut self, now: u64) -> bool {
        let ends = self.is_running && now >= self.again_at;
        self.is_running &= !ends;
        ends
    }
}
