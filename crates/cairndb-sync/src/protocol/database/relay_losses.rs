//! What the relay had and no longer has (`spec/sync.md` section 7.5, "A relay that lost data"),
//! as after its operator put back an older backup: the device list's entries go again, and the
//! status says that batches are gone.

use std::collections::BTreeMap;

use super::DatabaseSync;
use super::room_wait::RoomWait;
use crate::device_list::{DeviceId, Hash};
use crate::protocol::events::Action;
use crate::protocol::message::DatabaseHeads;

/// The status's `error` while the relay lacks batches or entries that it had.
pub(super) const RELAY_LOST_DATA: &str = "relayLostData";

/// The same, when a removal or a reset is among them.
pub(super) const RELAY_LOST_REMOVAL: &str = "relayLostRemoval";

/// What the relay's last heads lack of what it had.
#[derive(Debug, Default)]
pub(super) struct RelayLosses {
    /// The device ids of which it lacks batches that this device holds.
    batches: BTreeMap<DeviceId, LostBatches>,
    /// The device ids where it has another batch at the number of one it lost, and the lowest such
    /// number: how far it is says nothing about them. Until a restart.
    taken: BTreeMap<DeviceId, u64>,
    /// The wait before the entries go once more. It grows with each time, so a relay that says
    /// again and again that it lacks them does not get them without pause.
    entries: RoomWait,
}

/// The last batch number of a device id.
#[derive(Clone, Copy, Debug)]
struct LostBatches {
    /// That the relay names now.
    has: u64,
    /// That it had.
    had: u64,
}

impl RelayLosses {
    /// The relay has the batches of `id` again.
    pub(super) fn found(&mut self, id: &DeviceId) {
        self.batches.remove(id);
    }

    /// The relay has another batch at `number` of `id`: the lost one never comes back.
    pub(super) fn slot_taken(&mut self, id: DeviceId, number: u64) {
        let lowest = self.taken.entry(id).or_insert(number);
        *lowest = (*lowest).min(number);
    }

    /// Whether the relay has another batch where it lost one of `id`.
    pub(super) fn is_slot_taken(&self, id: &DeviceId) -> bool {
        self.taken.contains_key(id)
    }

    pub(super) fn wakes_at(&self) -> Option<u64> {
        self.entries.ends_at()
    }

    /// The app asks for an exchange: the entries go at once.
    pub(super) fn sync_now(&mut self) {
        self.entries.start_anew();
    }
}

impl DatabaseSync {
    /// Compares the relay's new `heads` with the batches that it stored for this device or gave
    /// it. Its messages come in order, so an honest relay that lost nothing names no less.
    pub(super) fn note_lost_batches(&mut self, heads: &DatabaseHeads) {
        let ids = self.chains.keys().chain(self.processed.keys());
        self.losses.batches = ids
            .map(|id| {
                let has = heads.batch_heads.get(id).copied().unwrap_or(0);
                let had = self.stored_or_given(id);
                (*id, LostBatches { has, had })
            })
            .filter(|(_, lost)| lost.has < lost.had)
            .collect();
        self.again_heads(heads);
    }

    /// The last batch of `id` that the relay stored for this device or gave it.
    fn stored_or_given(&self, id: &DeviceId) -> u64 {
        if let Some(chain) = self.chains.get(id) {
            let waits = self.own_from(*id, 0).into_iter().min();
            waits.map_or(chain.number, |first| first - 1)
        } else {
            self.processed.get(id).copied().unwrap_or(0)
        }
    }

    /// The last of those that counts: up to a cut-off.
    pub(super) fn last_stored(&self, id: &DeviceId) -> u64 {
        self.up_to_cutoff(id, self.stored_or_given(id))
    }

    fn up_to_cutoff(&self, id: &DeviceId, number: u64) -> u64 {
        let cutoff = self.list.state().cutoffs().get(id);
        cutoff.map_or(number, |cutoff| cutoff.number.min(number))
    }

    /// Whether the relay lost batches of `id`. What is above a cut-off does not count, also when
    /// that came after the heads: the relay may delete it.
    pub(super) fn relay_lost_batches_of(&self, id: &DeviceId) -> bool {
        let lost = self.losses.batches.get(id);
        let taken = self.losses.taken.get(id);
        lost.is_some_and(|lost| lost.has < self.up_to_cutoff(id, lost.had))
            || taken.is_some_and(|number| *number <= self.last_stored(id))
    }

    pub(super) fn relay_lost_batches(&self) -> bool {
        let mut ids = self.losses.batches.keys().chain(self.losses.taken.keys());
        ids.any(|id| self.relay_lost_batches_of(id))
    }

    /// Whether the relay lacks batches of `id`, an id of this device's present keys.
    pub(super) fn is_lost_own_id(&self, id: &DeviceId) -> bool {
        self.own_ids.contains(id) && self.relay_lost_batches_of(id)
    }

    /// Whether the relay lacks batches that this device sealed with its present keys: new ones
    /// wait until it has those again. Batches of earlier keys hold nothing back.
    pub(super) fn waits_for_lost(&self) -> bool {
        self.own_ids.iter().any(|id| self.is_lost_own_id(id))
    }

    /// How many batches of this device's present keys the relay lacks.
    pub(super) fn own_batches_lost(&self) -> u64 {
        let ids = self.own_ids.iter().filter(|id| self.is_lost_own_id(id));
        let lost = ids.map(|id| {
            let there = self.relay_head(id).unwrap_or(0);
            self.last_stored(id).saturating_sub(there)
        });
        lost.fold(0, u64::saturating_add)
    }

    /// The relay stored or gave the entries `hashes` since its last heads.
    pub(super) fn relay_has_entries(&mut self, hashes: &[Hash]) {
        if let Some(relay) = &mut self.relay {
            relay.entry_heads.extend(hashes);
        }
    }

    /// Sends every entry that the relay lacks, once this device fetched those that it holds.
    /// Nothing else may show the relay that it lacks a removal, and it lets the removed device in
    /// until then.
    pub(super) fn send_lost_entries(&mut self, now: u64, out: &mut Vec<Action>) {
        let is_ready = self.list_fetched
            && !self.entries_due
            && !self.is_joining()
            && self.lifecycle.is_settled();
        if is_ready && self.relay_lacks_entries() && !self.entries_relay_lost().is_empty() {
            self.entries_go_again(now, out);
        }
    }

    /// Sends the entries the relay lacks, unless they went a while ago. Returns when they may go
    /// once more.
    pub(super) fn entries_go_again(&mut self, now: u64, out: &mut Vec<Action>) -> u64 {
        // The relay kept them since they last went, or this device was away.
        if self.losses.entries.ended_long_ago(now) {
            self.losses.entries.start_anew();
        }
        if self.losses.entries.ends_at().is_none_or(|at| at <= now) {
            self.send_entries_relay_lacks(out);
        }
        let retry_later = self.options.retry_later;
        self.losses.entries.refused(now, retry_later)
    }

    /// The error for what the relay still lacks after it went. A removal comes first: a device
    /// that the person removed may be let in.
    pub(super) fn lost_entries_error(&self) -> Option<&'static str> {
        self.losses.entries.shown_at()?;
        let lost = self.entries_relay_lost();
        if lost.iter().any(|hash| self.is_removal(hash)) {
            Some(RELAY_LOST_REMOVAL)
        } else {
            (!lost.is_empty()).then_some(RELAY_LOST_DATA)
        }
    }

    /// The relay is asked whether it has the entries now.
    pub(super) fn relay_losses_tick(&mut self, now: u64) {
        if self.losses.entries.tick(now) && self.relay_lacks_entries() {
            self.ask_for_heads();
        }
        self.again_tick(now);
    }
}
