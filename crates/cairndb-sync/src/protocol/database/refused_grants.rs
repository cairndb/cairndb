//! Grants the relay has no room for (`spec/sync.md` section 7.5, "Results"): they are kept with
//! the outbox and sent again later. Without them, a device could never read an epoch.

use std::collections::BTreeMap;

use cairndb_crypto::GrantHeader;

use super::DatabaseSync;
use super::room_wait::RoomWait;

/// The most kept of those that give one device the key of one epoch, the newest: a device that
/// says again that it lacks the key gets another, with the same key.
const KEPT_ALIKE: usize = 8;

/// The grants refused with `quotaExceeded`, which wait to be sent again. Nothing else waits for
/// them, neither entries nor other grants.
#[derive(Debug, Default)]
pub(super) struct RefusedGrants {
    grants: Vec<Vec<u8>>,
    wait: RoomWait,
}

impl RefusedGrants {
    pub(super) fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.grants.iter()
    }
}

impl DatabaseSync {
    /// The relay answered for `sent` grants and refused `refused` of them for lack of room, which
    /// wait now ([`RoomWait`]). Returns when they are sent again.
    pub(super) fn keep_refused_grants(
        &mut self,
        refused: Vec<Vec<u8>>,
        sent: usize,
        now: u64,
    ) -> Option<u64> {
        let waiting = &mut self.refused_grants;
        if refused.is_empty() {
            if sent > 0 && waiting.is_empty() {
                waiting.wait.room_found();
            }
            return None;
        }
        waiting.grants.extend(refused);
        let mut alike = BTreeMap::new();
        let mut newest: Vec<Vec<u8>> = std::mem::take(&mut waiting.grants);
        newest.reverse();
        newest.retain(|grant| {
            GrantHeader::read(grant).is_ok_and(|header| {
                let count = alike.entry((header.recipient, header.epoch)).or_insert(0);
                *count += 1;
                *count <= KEPT_ALIKE
            })
        });
        newest.reverse();
        waiting.grants = newest;
        Some(waiting.wait.refused(now, self.options.retry_later))
    }

    pub(super) fn refused_grants_wake_at(&self) -> Option<u64> {
        self.refused_grants.wait.ends_at()
    }

    /// The time to send them again has passed.
    pub(super) fn refused_grants_tick(&mut self, now: u64) {
        if self.refused_grants.wait.has_ended(now) {
            self.send_refused_grants();
        }
    }

    /// Puts them back in the outbox, but for those to a device removed since.
    pub(super) fn send_refused_grants(&mut self) {
        self.refused_grants.wait.end();
        let state = self.list.state();
        let grants = std::mem::take(&mut self.refused_grants.grants);
        self.outbox_grants
            .extend(grants.into_iter().filter(|grant| {
                GrantHeader::read(grant).is_ok_and(|header| state.is_current(&header.recipient))
            }));
        self.drop_grants_without_entry();
    }
}

#[cfg(test)]
mod tests;
