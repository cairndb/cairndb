//! The device list entries that the relay lacks (`spec/sync.md` section 7.5, "Order" and "A relay
//! that lost data"), and the order in which it can take them.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use super::DatabaseSync;
use crate::device_list::{Entry, Hash, Kind};
use crate::protocol::events::Action;

/// The hashes of the entries held that the relay's heads do not cover, kept until those heads or
/// the list change: the app may ask for the status often.
#[derive(Debug, Default)]
pub(super) struct LackingEntries(RefCell<Option<Lacking>>);

#[derive(Debug)]
struct Lacking {
    list_heads: BTreeSet<Hash>,
    relay_heads: Vec<Hash>,
    hashes: BTreeSet<Hash>,
}

/// A removal or a reset, which the relay takes only when it holds exactly what that has seen.
struct Removal {
    /// Its signer has not sent it yet, and nothing that the relay had is built on it. Refused, it
    /// is made again on the newest list, so it goes after those that nobody can make again.
    can_be_made_again: bool,
    /// It, and every entry it has seen.
    seen: BTreeSet<Hash>,
    hash: Hash,
}

fn removes_devices(entry: &Entry) -> bool {
    matches!(
        entry.body().kind,
        Kind::RemoveDevice { .. } | Kind::Reset { .. }
    )
}

impl DatabaseSync {
    /// The relay answered `unknownDevice`, `unknownEpoch` or `unknownParent`, or its heads show
    /// it: it lacks an entry this device holds. Every such entry goes into the outbox, unless it
    /// is there already.
    pub(super) fn send_entries_relay_lacks(&mut self, out: &mut Vec<Action>) {
        if self.lacking_and_not_queued().is_empty() {
            // The relay's heads may be older than what it holds: they are asked for again.
            self.heads_due = true;
            return;
        }
        self.queue_lacking_entries();
        self.keep_outbox(out);
    }

    /// Before the outbox goes: a removal that the relay lost and can still take goes with it, and
    /// before each entry that it has not seen. After one of those the relay takes it no more.
    pub(super) fn lost_removals_go_first(&mut self) {
        let lacking = self.lacking_and_not_queued();
        let mut lost = lacking.iter().filter(|hash| self.is_removal(hash));
        if lost.any(|hash| self.is_takeable(&self.with_ancestors([*hash]))) {
            self.queue_lacking_entries();
        }
    }

    /// Whether the relay lacks an entry held here that is not on its way.
    pub(super) fn relay_lacks_entries(&self) -> bool {
        !self.lacking_and_not_queued().is_empty()
    }

    /// The entries that the relay had, or that others made, and that it lacks now, also those on
    /// their way or refused. None while the relay names a head that this device lacks, as that may
    /// be built on them.
    pub(super) fn entries_relay_lost(&self) -> BTreeSet<Hash> {
        let mut lost = self.entries_relay_lacks();
        let knows_heads = self.relay.as_ref().is_some_and(|relay| {
            let mut heads = relay.entry_heads.iter();
            heads.all(|hash| self.list.entry(hash).is_some())
        });
        if lost.is_empty() || !knows_heads {
            return BTreeSet::new();
        }
        for (hash, _) in self.queued_entries() {
            if !self.passed_on.contains(&hash) {
                lost.remove(&hash);
            }
        }
        lost
    }

    /// Whether the entry `hash`, held here, is a removal or a reset.
    pub(super) fn is_removal(&self, hash: &Hash) -> bool {
        self.list.entry(hash).is_some_and(removes_devices)
    }

    /// The entries held that are neither one of the relay's last heads nor an ancestor of one.
    /// None while the relay's heads are not known.
    fn entries_relay_lacks(&self) -> BTreeSet<Hash> {
        let Some(relay) = &self.relay else {
            return BTreeSet::new();
        };
        let list_heads = self.list.state().heads();
        let mut kept = self.lacking.0.borrow_mut();
        if let Some(lacking) = &*kept
            && lacking.list_heads == *list_heads
            && lacking.relay_heads == relay.entry_heads
        {
            return lacking.hashes.clone();
        }
        let covered = self.with_ancestors(relay.entry_heads.iter().copied());
        let lacking = self.list.hashes().filter(|hash| !covered.contains(*hash));
        let hashes: BTreeSet<Hash> = lacking.copied().collect();
        *kept = Some(Lacking {
            list_heads: list_heads.clone(),
            relay_heads: relay.entry_heads.clone(),
            hashes: hashes.clone(),
        });
        hashes
    }

    fn lacking_and_not_queued(&self) -> BTreeSet<Hash> {
        let mut lacking = self.entries_relay_lacks();
        if !lacking.is_empty() {
            for (hash, _) in self.queued_entries() {
                lacking.remove(&hash);
            }
        }
        lacking
    }

    fn queued_entries(&self) -> BTreeMap<Hash, Entry> {
        let entries = self.outbox_entries.iter();
        entries
            .filter_map(|bytes| Entry::decode(bytes).ok())
            .map(|entry| (entry.hash(), entry))
            .collect()
    }

    fn queue_lacking_entries(&mut self) {
        let lacking = self.lacking_and_not_queued();
        let mut entries = self.queued_entries();
        for hash in &lacking {
            if let Some(entry) = self.list.entry(hash) {
                entries.insert(*hash, entry.clone());
            }
        }
        self.passed_on.extend(lacking);
        self.outbox_entries = self.in_an_order_the_relay_takes(entries).into();
    }

    /// `entries`, parents first, and each removal or reset right after the last entry it has seen:
    /// the relay takes it only while its parents are exactly the heads (6.7). An honest relay that
    /// held several took them one after the other, each having seen those before, so they go in
    /// that order. No order lets it take two of which neither saw the other, nor one that did not
    /// see everything the relay holds: those go too, and are refused.
    fn in_an_order_the_relay_takes(&self, mut entries: BTreeMap<Hash, Entry>) -> Vec<Vec<u8>> {
        let mut removals: Vec<Removal> = entries
            .iter()
            .filter(|(_, entry)| removes_devices(entry))
            .map(|(hash, _)| Removal {
                can_be_made_again: false,
                seen: self.with_ancestors([*hash]),
                hash: *hash,
            })
            .filter(|removal| self.is_takeable(&removal.seen))
            .collect();
        let had: Vec<BTreeSet<Hash>> = removals
            .iter()
            .filter(|removal| self.passed_on.contains(&removal.hash))
            .map(|removal| removal.seen.clone())
            .collect();
        for removal in &mut removals {
            removal.can_be_made_again = !had.iter().any(|seen| seen.contains(&removal.hash));
        }
        // One has seen more than each of those it saw.
        removals
            .sort_by_key(|removal| (removal.can_be_made_again, removal.seen.len(), removal.hash));
        let mut ordered = Vec::with_capacity(entries.len());
        let mut push = |mut next: Vec<(Hash, Entry)>| {
            next.sort_by_key(|(hash, entry)| (entry.body().number, *hash));
            ordered.extend(next.into_iter().map(|(_, entry)| entry.encode()));
        };
        for removal in &removals {
            let (seen, others) = entries
                .into_iter()
                .partition::<BTreeMap<_, _>, _>(|(hash, _)| removal.seen.contains(hash));
            entries = others;
            push(seen.into_iter().collect());
        }
        push(entries.into_iter().collect());
        ordered
    }

    /// Whether the relay can take a removal that has seen the entries `seen`, once it holds them
    /// all: it holds nothing else now.
    fn is_takeable(&self, seen: &BTreeSet<Hash>) -> bool {
        let relay = self.relay.as_ref();
        relay.is_none_or(|relay| relay.entry_heads.iter().all(|hash| seen.contains(hash)))
    }

    /// The entries `hashes`, and every entry held that one of them is built on.
    fn with_ancestors(&self, hashes: impl IntoIterator<Item = Hash>) -> BTreeSet<Hash> {
        let mut found = BTreeSet::new();
        let mut stack: Vec<Hash> = hashes.into_iter().collect();
        while let Some(hash) = stack.pop() {
            if found.insert(hash)
                && let Some(entry) = self.list.entry(&hash)
            {
                stack.extend(entry.body().parents.iter().copied());
            }
        }
        found
    }
}

#[cfg(test)]
mod tests;
