//! Batches under this device's own ids that it did not make (`spec/sync.md` section 7.9): the
//! whole machine was copied, or another copy of the files on this machine sent first, and both
//! use the same keys. The core still holds this device's own writes under the same numbers, so
//! such a batch goes in only once new keys have moved them.

use std::collections::BTreeSet;

use super::receive::Taking;
use super::{DatabaseSync, Session};
use crate::batch::{Header, Link, OwnChain};
use crate::device_list::DeviceId;
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::status::Notice;

/// How many exchanges the next batch to compare is waited for.
const COMPARE_EXCHANGES: u8 = 3;

/// How long the relay must have no further batch of an id, in milliseconds, before what this
/// device holds beyond the last one compared moves: the other copy may be sending the rest.
pub(super) const COMPARE_QUIET: u64 = 30_000;

/// What is known of the batches that the relay has under an own id, above those this device
/// knows it made there. Both copies may have held some of what they carry before the machine was
/// copied, so they are compared one after another, up to the first that differs, before new keys
/// move this device's own writes. `first` is the lowest: from there on they are fetched again
/// once this device has new keys.
#[derive(Debug)]
pub(super) enum Stray {
    /// The caller was asked about this one ([`Action::CompareOwn`]).
    Asked {
        first: u64,
        /// Its number.
        number: u64,
        /// The batch, sealed.
        object: Vec<u8>,
        link: Link,
    },
    /// This device holds all that those before `next` carry. That one is fetched.
    Comparing {
        first: u64,
        next: u64,
        /// How many exchanges ended without it.
        exchanges: u8,
        /// The batch before it, when known: the next one names it as `previous`.
        end: Option<OwnChain>,
        /// The relay has no further one: until when one is waited for.
        quiet_until: Option<u64>,
    },
    /// Another copy made them, and nothing more is to compare.
    KeptBack { first: u64 },
}

impl Stray {
    pub(super) fn comparing(first: u64, next: u64, end: Option<OwnChain>) -> Self {
        Self::Comparing {
            first,
            next,
            exchanges: 0,
            end,
            quiet_until: None,
        }
    }
}

/// Whether the batch of `link` comes right after `end`, by hash and by write number.
fn follows(end: &OwnChain, link: &Link) -> bool {
    link.previous == end.hash && end.last_write.checked_add(1) == Some(link.first_write)
}

impl DatabaseSync {
    /// Whether the relay's batch `number` of `device_id` is under an id of this device's keys,
    /// above every batch it knows it made there. Of an id of earlier keys, only while the core
    /// holds writes under it that are in no batch: afterwards its batches are taken in as any
    /// other device's. Not under an id left to another copy, whose batches go in like that too.
    pub(super) fn is_stray(&self, device_id: &DeviceId, number: u64) -> bool {
        let chain = self.chains.get(device_id);
        if self.copied_ids.contains_key(device_id) || chain.is_some_and(|c| number <= c.number) {
            return false;
        }
        self.own_ids.contains(device_id)
            || self.strays.contains_key(device_id)
            || chain.is_some() && self.awaits_answers(device_id)
            || chain.is_some() && self.has_writes_in_no_batch(device_id)
    }

    /// Whether own batches under `device_id` wait for the relay's answer. The other copy may have
    /// one at the same number, before any that this device would find by fetching.
    pub(super) fn awaits_answers(&self, device_id: &DeviceId) -> bool {
        !self.own_from(*device_id, 0).is_empty()
    }

    /// An own batch of `device_id` was answered. After the last one, what the relay has above them
    /// is asked for again.
    pub(super) fn stray_after_answers(&mut self, device_id: &DeviceId) {
        if !self.awaits_answers(device_id) && self.refused.remove(device_id) {
            self.batches_due = true;
        }
    }

    /// Whether batches of another copy are still compared with what the core holds. The caller
    /// gives no new keys before: what both copies held would move, and count twice.
    #[must_use]
    pub fn is_comparing(&self) -> bool {
        let mut strays = self.strays.values();
        strays.any(|stray| !matches!(stray, Stray::KeptBack { .. }))
    }

    /// The relay's batch `number` of `device_id`, a stray that passed its checks. The caller
    /// compares it, and says whether this device made it after all: it may have forgotten its
    /// batches to start again from a snapshot (8.4).
    pub(super) fn ask_whose(
        &mut self,
        device_id: DeviceId,
        number: u64,
        object: Vec<u8>,
        link: Link,
        transactions: Vec<Vec<u8>>,
        out: &mut Vec<Action>,
    ) -> Taking {
        if self.awaits_answers(&device_id) {
            return Taking::Refused;
        }
        let (first, end) = match self.strays.get(&device_id) {
            None => (number, self.end_before(device_id, number)),
            Some(Stray::Comparing {
                first, next, end, ..
            }) if *next == number => (*first, *end),
            Some(_) => return Taking::Refused,
        };
        let asked = Stray::Asked {
            first,
            number,
            object,
            link,
        };
        self.strays.insert(device_id, asked);
        out.push(Action::CompareOwn {
            sync_id: self.sync_id,
            device_id,
            number,
            is_first: number == first,
            follows: end.is_some_and(|end| follows(&end, &link)),
            transactions,
        });
        Taking::Refused
    }

    /// The batch before `number` of `device_id`, an id of this device's keys, when it is known.
    fn end_before(&self, device_id: DeviceId, number: u64) -> Option<OwnChain> {
        let before = number.checked_sub(1)?;
        if before == 0 {
            return Some(OwnChain::new(device_id));
        }
        let chain = self.chains.get(&device_id).copied();
        chain.filter(|chain| chain.number == before).or_else(|| {
            let link = self.held.get(&(device_id, before))?;
            Some(OwnChain {
                device_id,
                number: before,
                hash: link.hash,
                last_write: link.last_write,
            })
        })
    }

    /// Whether a batch that comes right after this device's own ones of `device_id` names the last
    /// of them, as every other device asks of it. One that follows none passes.
    pub(super) fn follows_own(&self, device_id: DeviceId, number: u64, link: &Link) -> bool {
        self.chains
            .get(&device_id)
            .is_none_or(|chain| chain.number.checked_add(1) != Some(number) || follows(chain, link))
    }

    /// The caller's answer to [`Action::CompareOwn`]. A batch this device made is taken in. For
    /// any other it asks for new keys at once, since another copy uses the ones it has, and goes
    /// on to the next while the core holds all that they carry.
    pub(crate) fn own_compared(
        &mut self,
        device_id: DeviceId,
        number: u64,
        made_here: bool,
        holds_all: bool,
        out: &mut Vec<Action>,
    ) {
        let (first, object, link) = match self.strays.remove(&device_id) {
            Some(Stray::Asked {
                first,
                number: at,
                object,
                link,
            }) if at == number => (first, object, link),
            other => {
                self.strays.extend(other.map(|stray| (device_id, stray)));
                return;
            }
        };
        self.refused.remove(&device_id);
        self.batches_due = true;
        if made_here {
            if let Ok(header) = Header::read(&object) {
                self.take_checked(object, &header, true, out);
                self.hand_taken_in(out);
            }
            return;
        }
        if number == first {
            self.notice(Notice::Equivocation { device_id, number });
        }
        self.needs_newer_keys(NewKeysReason::Equivocation);
        out.append(&mut self.queued);
        let stray = if holds_all {
            self.advance_fetched(device_id, number);
            let brought = self.brought.entry(device_id).or_insert(0);
            *brought = (*brought).max(link.last_write);
            let end = OwnChain {
                device_id,
                number,
                hash: link.hash,
                last_write: link.last_write,
            };
            Stray::comparing(first, number.saturating_add(1), Some(end))
        } else {
            Stray::KeptBack { first }
        };
        self.strays.insert(device_id, stray);
        self.end_comparing_at_head();
    }

    /// The relay's batches of `device_id`, an id of this device's keys, from `number` on are
    /// another copy's: they are fetched and compared, before this device's writes there move.
    pub(super) fn compare_from(&mut self, device_id: DeviceId, number: u64) {
        self.fetch_from(device_id, number);
        // Refused while this device's own waited for an answer: now it is to be judged.
        self.refused.remove(&device_id);
        self.batches_due = true;
        if self.copied_ids.contains_key(&device_id) {
            return;
        }
        let stray = Stray::comparing(number, number, self.end_before(device_id, number));
        self.strays.insert(device_id, stray);
        self.end_comparing_at_head();
    }

    /// After a restart that came before the new keys: what the relay has under this device's ids
    /// is compared again.
    pub(super) fn resume_comparing(&mut self) {
        if !self.lifecycle.needs_keys_for(NewKeysReason::Equivocation) {
            return;
        }
        let earlier = self.chains.keys().copied();
        let earlier = earlier.filter(|id| self.has_writes_in_no_batch(id));
        let ids: BTreeSet<DeviceId> = self.own_ids.iter().copied().chain(earlier).collect();
        for device_id in ids {
            let chain = self.chains.get(&device_id).map_or(0, |chain| chain.number);
            self.compare_from(device_id, chain.saturating_add(1));
        }
    }

    /// The highest number of `device_id` that the relay said it has.
    pub(super) fn relay_head(&self, device_id: &DeviceId) -> Option<u64> {
        let relay = self.relay.as_ref()?;
        Some(relay.batch_heads.get(device_id).copied().unwrap_or(0))
    }

    /// Nothing is left to compare once the relay has no further batch and this device holds
    /// nothing beyond the last one.
    pub(super) fn end_comparing_at_head(&mut self) {
        let ids: Vec<DeviceId> = self.strays.keys().copied().collect();
        for device_id in ids {
            if let Some(&Stray::Comparing { first, next, .. }) = self.strays.get(&device_id)
                && self.relay_head(&device_id).is_some_and(|head| head < next)
                && !self.has_writes_in_no_batch(&device_id)
            {
                self.strays.insert(device_id, Stray::KeptBack { first });
            }
        }
    }

    /// The other copy sends what it holds in several requests: the relay's last batch of an id ends
    /// the comparing only once none has followed it for [`COMPARE_QUIET`].
    pub(super) fn compare_tick(&mut self, now: u64) {
        let may_end = self.session == Session::Open && !self.snapshot_waits();
        let relay = self.relay.as_ref();
        for (device_id, stray) in &mut self.strays {
            let Stray::Comparing {
                first,
                next,
                quiet_until,
                ..
            } = stray
            else {
                continue;
            };
            let head = relay.map(|relay| relay.batch_heads.get(device_id).copied().unwrap_or(0));
            if !may_end || head.is_none_or(|head| head >= *next) {
                *quiet_until = None;
            } else if now >= *quiet_until.get_or_insert(now.saturating_add(COMPARE_QUIET)) {
                *stray = Stray::KeptBack { first: *first };
            }
        }
    }

    pub(super) fn compare_wakes_at(&self) -> Option<u64> {
        let waits = self.strays.values().filter_map(|stray| match stray {
            Stray::Comparing { quiet_until, .. } => *quiet_until,
            _ => None,
        });
        waits.min()
    }

    /// An exchange ended. A batch that the relay has, and that did not come or does not open, is
    /// asked for in [`COMPARE_EXCHANGES`], and then no more: a relay must not keep this device
    /// without keys. While a snapshot is judged no batch can come.
    pub(super) fn end_compare_waits(&mut self) {
        if self.snapshot_waits() {
            return;
        }
        let mut waits = false;
        let relay = self.relay.as_ref();
        for (device_id, stray) in &mut self.strays {
            if let Stray::Comparing {
                first,
                next,
                exchanges,
                ..
            } = stray
            {
                let head = relay.and_then(|relay| relay.batch_heads.get(device_id));
                if head.is_none_or(|head| head < next) {
                    continue;
                }
                *exchanges += 1;
                if *exchanges >= COMPARE_EXCHANGES {
                    *stray = Stray::KeptBack { first: *first };
                } else {
                    waits = true;
                }
            }
        }
        self.heads_due |= waits && self.session == Session::Open;
    }

    /// New keys were given: once the caller has moved this device's own writes, the core can
    /// take in what was kept back.
    pub(super) fn fetch_kept_back(&mut self) {
        if !self.strays.is_empty() {
            self.end_batches_wait();
        }
        for (device_id, stray) in std::mem::take(&mut self.strays) {
            let (Stray::Asked { first, .. }
            | Stray::Comparing { first, .. }
            | Stray::KeptBack { first }) = stray;
            self.refused.remove(&device_id);
            self.fetch_from(device_id, first);
            self.batches_due = true;
        }
    }
}
