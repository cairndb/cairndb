//! A snapshot that names more under an id of this device's keys than this device made, or other
//! batches (`spec/sync.md` section 7.9): the machine was copied or put back, the other copy went on,
//! and the relay deleted its batches. The content is compared with the core, and new keys follow.

use std::collections::{BTreeMap, BTreeSet};

use super::DatabaseSync;
use super::strays::Stray;
use crate::batch::OwnChain;
use crate::device_list::DeviceId;
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::status::Notice;
use crate::snapshot::{Frontier, SnapshotId};

impl DatabaseSync {
    /// The ids of this device's keys, or with own batches that wait for an answer, of which
    /// `frontier` names a batch that this device did not make. Not one left to another copy, which
    /// the core moves away from by itself, nor one compared up to there.
    pub(super) fn of_another_copy(&self, frontier: &Frontier) -> BTreeSet<DeviceId> {
        let waiting = self.waiting_own_ids();
        let ids = self.own_ids.iter().copied().chain(waiting);
        ids.filter(|id| !self.copied_ids.contains_key(id))
            .filter(|id| {
                let Some((number, hash)) = frontier.get(id) else {
                    return false;
                };
                if self.is_compared_beyond(id, *number) {
                    return false;
                }
                let sealed = self.chains.get(id).map_or(0, |chain| chain.number);
                let own = self.own_hash(*id, *number);
                *number > sealed || self.awaits_answers(id) && own.is_some_and(|own| own != *hash)
            })
            .collect()
    }

    /// Whether the core holds all that the other copy sent under `id` up to batch `number`.
    pub(super) fn is_compared_beyond(&self, id: &DeviceId, number: u64) -> bool {
        matches!(self.strays.get(id), Some(Stray::Comparing { next, .. }) if *next > number)
    }

    /// Whether one of `ids` is compared to its end, and waits for new keys.
    pub(super) fn waits_for_keys(&self, ids: &BTreeSet<DeviceId>) -> bool {
        let mut strays = ids.iter().filter_map(|id| self.strays.get(id));
        strays.any(|stray| matches!(stray, Stray::KeptBack { .. }))
    }

    /// Whether this device may take new keys for a snapshot. Its signer is another device, which
    /// could make one up: so this counts as a number given up, of which there are few in a day.
    pub(super) fn may_change_keys_for_a_snapshot(&mut self, now: u64) -> bool {
        self.target.is_none()
            && self.is_current_device()
            && (self.needs_equivocation_keys() || self.may_give_up_again(now))
    }

    /// The caller compared the content of snapshot `id`: for each id, the last write the content
    /// has and whether the core holds all of them. This device asks for new keys. Its own batches
    /// that wait for an answer are dropped: what others do not hold of them moves.
    pub(crate) fn snapshot_compared(
        &mut self,
        id: SnapshotId,
        compared: &BTreeMap<DeviceId, (u64, bool)>,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let Some(frontier) = self.end_snapshot_compare(id) else {
            return;
        };
        self.batches_due = true;
        // An answer may have come meanwhile.
        let ids = self.of_another_copy(&frontier);
        if ids.is_empty() {
            return;
        }
        if !self.needs_equivocation_keys() {
            self.count_forced_change(now, out);
        }
        self.needs_newer_keys(NewKeysReason::Equivocation);
        out.append(&mut self.queued);
        for device_id in ids {
            let Some(&(last_write, holds_all)) = compared.get(&device_id) else {
                continue;
            };
            let (number, hash) = frontier[&device_id];
            let sealed = self.chains.get(&device_id).map_or(0, |chain| chain.number);
            let waiting = self.own_from(device_id, 0).first().copied();
            let first = waiting.unwrap_or_else(|| sealed.saturating_add(1));
            self.notice(Notice::Equivocation {
                device_id,
                number: first,
            });
            if waiting.is_some() {
                self.drop_own_batches(device_id, first, out);
            }
            let stray = if holds_all {
                let next = number.saturating_add(1);
                let fetched = self.fetched.entry(device_id).or_insert(0);
                *fetched = (*fetched).max(number);
                let end = OwnChain {
                    device_id,
                    number,
                    hash,
                    last_write,
                };
                // Under new keys all is fetched again from `first` on: the relay names the snapshot
                // then, and this device starts from it. Until then it holds none of these batches,
                // and a removal of the old keys would name one before them.
                Stray::comparing(first, next, Some(end))
            } else {
                Stray::KeptBack { first }
            };
            self.strays.insert(device_id, stray);
        }
        self.end_comparing_at_head();
    }
}
