//! What the relay had and no longer has (`spec/sync.md` section 7.5, "A relay that lost data"),
//! as after its operator put back an older backup: the device list's entries go again, and the
//! status says that batches are gone.

use std::collections::BTreeSet;

use super::DatabaseSync;
use super::room_wait::RoomWait;
use crate::device_list::{DeviceId, Hash};
use crate::protocol::events::Action;
use crate::protocol::message::DatabaseHeads;

/// What the relay's last heads lack of what it had.
#[derive(Debug, Default)]
pub(super) struct RelayLosses {
    /// The device ids of which it lacks batches that this device holds.
    batches: BTreeSet<DeviceId>,
    /// The wait before the entries go once more. It grows with each time, so a relay that says
    /// again and again that it lacks them does not get them without pause.
    entries: RoomWait,
}

impl RelayLosses {
    pub(super) fn any_batches(&self) -> bool {
        !self.batches.is_empty()
    }

    pub(super) fn has_batches_of(&self, id: &DeviceId) -> bool {
        self.batches.contains(id)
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
    /// it. Its messages come in order, so an honest relay that lost nothing names no less. What
    /// is above a cut-off does not count: the relay may delete it.
    pub(super) fn note_lost_batches(&mut self, heads: &DatabaseHeads) {
        let own = self.chains.iter().map(|(id, chain)| {
            let waits = self.own_from(*id, 0).into_iter().min();
            (*id, waits.map_or(chain.number, |first| first - 1))
        });
        let others = self.processed.iter();
        let others = others
            .filter(|(id, _)| !self.chains.contains_key(*id))
            .map(|(id, number)| (*id, *number));
        let cutoffs = self.list.state().cutoffs();
        self.losses.batches = own
            .chain(others)
            .filter(|(id, number)| {
                let counts = cutoffs.get(id).map_or(*number, |c| c.number.min(*number));
                heads.batch_heads.get(id).copied().unwrap_or(0) < counts
            })
            .map(|(id, _)| id)
            .collect();
    }

    /// Whether the relay lacks batches that this device sealed: it takes none of the later ones.
    pub(super) fn relay_lost_own_batches(&self) -> bool {
        let mut own = self.chains.keys();
        own.any(|id| self.losses.has_batches_of(id))
    }

    /// The relay stored or gave the entries `hashes` since its last heads.
    pub(super) fn relay_has_entries(&mut self, hashes: &[Hash]) {
        if let Some(relay) = &mut self.relay {
            relay.entry_heads.extend(hashes);
        }
    }

    /// Whether the relay lacks entries that this device holds. Not known while it names a head that
    /// this device lacks, as that may be built on them.
    fn relay_lost_entries(&self) -> bool {
        let relay = self.relay.as_ref();
        let knows_heads = relay.is_some_and(|relay| {
            let mut heads = relay.entry_heads.iter();
            heads.all(|hash| self.list.entry(hash).is_some())
        });
        knows_heads && self.relay_lacks_entries()
    }

    /// Sends every entry that the relay lacks, once this device fetched those that it holds.
    /// Nothing else may show the relay that it lacks a removal, and it lets the removed device in
    /// until then.
    pub(super) fn send_lost_entries(&mut self, now: u64, out: &mut Vec<Action>) {
        let is_ready = self.list_fetched
            && !self.entries_due
            && !self.is_joining()
            && self.lifecycle.is_settled();
        if is_ready && self.relay_lost_entries() {
            self.entries_go_again(now, out);
        }
    }

    /// Sends the entries the relay lacks, unless they went a while ago. Returns when they may go
    /// once more.
    pub(super) fn entries_go_again(&mut self, now: u64, out: &mut Vec<Action>) -> u64 {
        if self.losses.entries.ends_at().is_none_or(|at| at <= now) {
            self.send_entries_relay_lacks(out);
        }
        let retry_later = self.options.retry_later;
        self.losses.entries.refused(now, retry_later)
    }

    /// Whether the relay still lacks entries after they went.
    pub(super) fn lost_entries_wait(&self) -> bool {
        self.losses.entries.shown_at().is_some() && self.relay_lost_entries()
    }

    /// The relay is asked whether it has the entries now.
    pub(super) fn relay_losses_tick(&mut self, now: u64) {
        if self.losses.entries.tick(now) && self.relay_lost_entries() {
            self.ask_for_heads();
        }
    }
}
