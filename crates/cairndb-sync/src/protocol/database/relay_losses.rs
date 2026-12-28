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
        let own = self.chains.iter().map(|(id, chain)| {
            let waits = self.own_from(*id, 0).into_iter().min();
            (*id, waits.map_or(chain.number, |first| first - 1))
        });
        let others = self.processed.iter();
        let others = others
            .filter(|(id, _)| !self.chains.contains_key(*id))
            .map(|(id, number)| (*id, *number));
        self.losses.batches = own
            .chain(others)
            .map(|(id, had)| {
                let has = heads.batch_heads.get(&id).copied().unwrap_or(0);
                (id, LostBatches { has, had })
            })
            .filter(|(_, lost)| lost.has < lost.had)
            .collect();
    }

    /// Whether the relay lost batches of `id`. What is above a cut-off does not count, also when
    /// that came after the heads: the relay may delete it.
    pub(super) fn relay_lost_batches_of(&self, id: &DeviceId) -> bool {
        self.losses.batches.get(id).is_some_and(|lost| {
            let cutoff = self.list.state().cutoffs().get(id);
            lost.has < cutoff.map_or(lost.had, |cutoff| cutoff.number.min(lost.had))
        })
    }

    pub(super) fn relay_lost_batches(&self) -> bool {
        let mut ids = self.losses.batches.keys();
        ids.any(|id| self.relay_lost_batches_of(id))
    }

    /// Whether the relay lacks batches that this device sealed with its present keys: it takes none
    /// of the later ones. Those of earlier keys hold nothing back.
    pub(super) fn relay_lost_own_batches(&self) -> bool {
        self.own_ids.iter().any(|id| self.relay_lost_batches_of(id))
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
    }
}
