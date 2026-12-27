//! Grants the relay has no room for (`spec/sync.md` section 7.5, "No room"): they are kept with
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
    /// The relay stored `stored` of the grants sent and refused `refused` of them for lack of room,
    /// which wait now ([`RoomWait`]).
    pub(super) fn keep_refused_grants(&mut self, refused: Vec<Vec<u8>>, stored: usize, now: u64) {
        let waiting = &mut self.refused_grants;
        if refused.is_empty() {
            if stored > 0 && waiting.is_empty() {
                waiting.wait.start_anew();
            }
            return;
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
        waiting.wait.refused(now, self.options.retry_later);
        // This is the last error now (`room_error`).
        self.error = None;
    }

    pub(super) fn refused_grants_wake_at(&self) -> Option<u64> {
        self.refused_grants.wait.ends_at()
    }

    /// The time for the status, while they wait or are on their way again. A grant that waits for
    /// the entry adding its device does not count: the relay did not say that it has no room.
    pub(super) fn refused_grants_shown_at(&self) -> Option<u64> {
        let shown_at = self.refused_grants.wait.shown_at()?;
        let on_their_way = || {
            let to_add = self.devices_to_add(&[]);
            self.outbox_grants.iter().any(|grant| {
                GrantHeader::read(grant).is_ok_and(|header| !to_add.contains(&header.recipient))
            })
        };
        let waits =
            !self.refused_grants.is_empty() || !self.outbox_grants.is_empty() && on_their_way();
        waits.then_some(shown_at)
    }

    /// Sends them again once their time has come.
    pub(super) fn refused_grants_tick(&mut self, now: u64) {
        if self.refused_grants.wait.tick(now) {
            self.send_refused_grants();
        }
    }

    /// The app asks for sync itself.
    pub(super) fn refused_grants_go_at_once(&mut self) {
        self.refused_grants.wait.start_anew();
        self.send_refused_grants();
    }

    /// Puts them back in the outbox, but for those to a device removed since.
    fn send_refused_grants(&mut self) {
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
