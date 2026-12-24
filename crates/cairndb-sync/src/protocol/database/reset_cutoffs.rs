//! What a reset names as the last batch of each device it does not keep (`spec/sync.md` 7.8
//! step 4), and how it proves that before it is signed.
//!
//! A thief's removal can cut off far more honest work than a device sets aside (6.6). While a
//! reset waits, the batches beyond that are fetched, checked and let go again: only the last one's
//! [`Link`] stays, in memory. Once the reset names them, every device fetches them as usual.

use std::collections::{BTreeMap, BTreeSet};

use super::DatabaseSync;
use crate::batch::{Header, Link, Received, take_in};
use crate::device_list::{DeviceId, Fingerprint, Hash, Kind, LastBatch};
use crate::protocol::change::ChangeKind;

/// No batch at all.
const NOTHING: LastBatch = LastBatch {
    number: 0,
    hash: None,
};

/// Batches of one device id that were proven and not kept, each naming the one before it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Proven {
    /// The batch before the first of them: held, or none.
    after: LastBatch,
    /// The last of them.
    number: u64,
    link: Link,
}

/// What the list says of the devices a reset drops.
pub(super) struct Points {
    /// The batches that the removals and resets that count name, of each device id.
    named: BTreeMap<DeviceId, Vec<LastBatch>>,
    /// The devices with an add that stands, or that a reset kept.
    stood: BTreeSet<Fingerprint>,
    /// The reset keeps no device but this one.
    alone: bool,
}

impl DatabaseSync {
    /// Reads the removals and resets that count for a reset that keeps `kept`: those of the devices
    /// it keeps, and of the identity. A device the reset drops may be a thief's, whose removals
    /// would set the person's work aside for good. That holds for this device's own earlier keys
    /// (7.9) too: a copy of its files has them.
    pub(super) fn points_that_count(&self, kept: &[Fingerprint]) -> Points {
        let state = self.list.state();
        let identity = self.list.identity();
        let mut points = Points {
            named: BTreeMap::new(),
            stood: BTreeSet::new(),
            alone: kept == [self.fingerprint],
        };
        for entry in self.list.entries() {
            let body = entry.body();
            let cutoffs = match &body.kind {
                Kind::RemoveDevice { cutoffs, .. } => cutoffs,
                Kind::Reset { keep, cutoffs, .. } => {
                    // A reset that keeps a device founds it as an add does (6.4 step 4).
                    points.stood.extend(keep);
                    cutoffs
                }
                Kind::Create { device_keys, .. } | Kind::AddDevice { device_keys } => {
                    if !state.void().contains(&entry.hash()) {
                        points.stood.insert(device_keys.fingerprint());
                    }
                    continue;
                }
                Kind::Rotate(_) => continue,
            };
            if body.signer != identity && !kept.contains(&body.signer) {
                continue;
            }
            let hash = entry.hash();
            let sets_aside = [state.void(), state.superseded(), state.untrusted()];
            if sets_aside.iter().any(|set| set.contains(&hash)) {
                continue;
            }
            for (id, batch) in cutoffs {
                points.named.entry(*id).or_default().push(*batch);
            }
        }
        points
    }

    /// The last batch of `id`, an id of `device`, that a reset names.
    ///
    /// Of the `points` that count, the lowest number is named again (several hashes there:
    /// disputed, so the batch held below it), but for a number that nobody holds (see
    /// [`DatabaseSync::last_that_is_left`]). If none names `id`, the reset names what this
    /// device proved, above the present cut-off too. A device none of whose adds stands, and
    /// that no reset keeps, keeps `[0, null]`, since nothing it wrote ever counted.
    pub(super) fn reset_cutoff(
        &self,
        device: &Fingerprint,
        id: &DeviceId,
        points: &Points,
    ) -> LastBatch {
        let Some(present) = self.list.state().cutoffs().get(id) else {
            return self.last_held(*id, u64::MAX);
        };
        let named = points.named.get(id).map_or(&[][..], Vec::as_slice);
        let Some(lowest) = named.iter().map(|batch| batch.number).min() else {
            if !points.stood.contains(device) {
                return NOTHING;
            }
            let last = self.last_proven(*id);
            // Where this device lacks batches of the relay that the cut-off names, the cut-off.
            return match present.hashes.as_slice() {
                [hash] if present.number > last.number && present.number <= self.there(id) => {
                    LastBatch {
                        number: present.number,
                        hash: Some(*hash),
                    }
                }
                _ => last,
            };
        };
        if points.alone
            && let Some(last) = self.last_that_is_left(id, lowest)
        {
            return last;
        }
        let mut hashes: Vec<Option<Hash>> = named
            .iter()
            .filter(|batch| batch.number == lowest)
            .map(|batch| batch.hash)
            .collect();
        hashes.sort_unstable();
        hashes.dedup();
        match hashes.as_slice() {
            [hash] => LastBatch {
                number: lowest,
                hash: *hash,
            },
            _ => self.last_held(*id, lowest.saturating_sub(1)),
        }
    }

    /// The last batch of `id` for a reset that keeps no other device, where nobody has shown the
    /// batch `named`: the last one proven. A thief's device that an earlier reset kept can have
    /// named a number that no batch has, and put bytes that mean nothing under any number below
    /// it, so what the relay's heads or a snapshot say is no reason to name it again. Or the relay
    /// holds the batch back: so the reset waits, and the person says that it is lost
    /// ([`DatabaseSync::unproven`]). A device that is kept might hold it, so then the number
    /// stays, and so it does while this device lacks what only a snapshot brings.
    fn last_that_is_left(&self, id: &DeviceId, named: u64) -> Option<LastBatch> {
        self.relay.as_ref()?;
        let last = self.last_proven(*id);
        let lacks = || self.lacks_deleted_batches_but(&self.ids_that_go());
        (last.number < named && !lacks()).then_some(last)
    }

    /// Whether a reset that would lower a cut-off can still prove more of what the relay shows
    /// below it, also with `anyway`: it names the last batch proven, so it waits, for two minutes
    /// at most after the last that came.
    pub(super) fn waits_to_lower(&self) -> bool {
        let Some((asked, goal)) = self.change.asked_and_goal() else {
            return false;
        };
        let state = self.list.state();
        let is_alone = !asked.keep.iter().any(|device| state.is_current(device));
        is_alone
            && self.unproven().iter().any(|(id, named)| {
                let there = self.there(id).min(*named);
                goal.contains_key(id)
                    && self.last_proven(*id).number < there
                    && !self.is_waited_for(id)
            })
    }

    /// Whether a cut-off that a reset by this device would raise lies below the snapshot it
    /// started from. It then holds more than the cut-off accepts, so it makes no snapshot, and a
    /// device that joins waits for the reset (8.4).
    pub(super) fn is_start_cut_off(&self) -> bool {
        let cutoffs = self.list.state().cutoffs();
        let mut below = cutoffs.iter().filter(|(id, cutoff)| {
            let started = self.started_batch(**id);
            !self.own_ids.contains(*id) && started.is_some_and(|(number, _)| cutoff.number < number)
        });
        let Some(first) = below.next() else {
            return false;
        };
        let points = self.points_that_count(&[self.fingerprint]);
        std::iter::once(first)
            .chain(below)
            .any(|(id, _)| !points.named.contains_key(id))
    }

    /// The cut-offs that a reset named above what the relay holds, for work that it deleted: only
    /// a snapshot can bring that to a device that lacks it (8.4).
    pub(super) fn named_and_gone(&self) -> BTreeMap<DeviceId, u64> {
        let cutoffs = self.list.state().cutoffs();
        if self.relay.is_none() || cutoffs.is_empty() {
            return BTreeMap::new();
        }
        let mut gone = BTreeMap::new();
        for entry in self.list.entries() {
            let Kind::Reset { cutoffs: named, .. } = &entry.body().kind else {
                continue;
            };
            for (id, last) in named {
                let stands = cutoffs.get(id).is_some_and(|c| c.number == last.number);
                if stands && last.number > self.there(id) {
                    gone.insert(*id, last.number);
                }
            }
        }
        gone
    }

    /// The last batch of `id` the relay holds, by its latest heads.
    fn there(&self, id: &DeviceId) -> u64 {
        let heads = self.relay.as_ref().map(|relay| &relay.batch_heads);
        heads.and_then(|heads| heads.get(id)).copied().unwrap_or(0)
    }

    /// The last batch of `id` proven with every batch before it, those set aside above its cut-off
    /// and those let go again included: each by the hash the batch after it names, from the last
    /// one taken in. One let go only while the relay holds it, since the devices kept, and those
    /// added later, have to fetch it. One held here counts though the relay deleted it: a snapshot
    /// of this device then brings it to the others.
    pub(super) fn last_proven(&self, id: DeviceId) -> LastBatch {
        let there = self.there(&id);
        let mut last = self.last_held(id, u64::MAX);
        let given_up = self.given_up(&id);
        while given_up.is_none_or(|from| last.number + 1 < from) {
            if let Some(proven) = self.change.proven.get(&id)
                && proven.after == last
                && proven.number <= there
            {
                last = LastBatch {
                    number: proven.number,
                    hash: Some(proven.link.hash),
                };
            } else if let Some(link) = self.held.get(&(id, last.number + 1))
                && link.previous == last.hash.unwrap_or([0; 32])
            {
                last = LastBatch {
                    number: last.number + 1,
                    hash: Some(link.hash),
                };
            } else {
                break;
            }
        }
        last
    }

    /// The removals that a reset keeping `kept` undoes: whose cut-offs it raises, as their signer
    /// is not kept. Each as the device removed, and the signer.
    pub(super) fn undone_by_reset(&self, kept: &[Fingerprint]) -> Vec<(Fingerprint, Fingerprint)> {
        let state = self.list.state();
        let points = self.points_that_count(kept);
        let sets_aside = [state.void(), state.superseded(), state.untrusted()];
        let mut undone = Vec::new();
        for entry in self.list.entries() {
            let body = entry.body();
            let Kind::RemoveDevice {
                device, cutoffs, ..
            } = &body.kind
            else {
                continue;
            };
            if kept.contains(&body.signer)
                || body.signer == self.list.identity()
                || sets_aside.iter().any(|set| set.contains(&entry.hash()))
            {
                continue;
            }
            let raises = cutoffs
                .iter()
                .any(|(id, last)| self.reset_cutoff(device, id, &points).number > last.number);
            if raises {
                undone.push((*device, body.signer));
            }
        }
        undone.sort_unstable();
        undone.dedup();
        undone
    }

    /// The device ids whose cut-off the reset asked for raises, with the last batch it has to prove
    /// of each: what the relay held when it was asked, less what it deleted since. And those whose
    /// cut-off it lowers, with the number named now. Only those of which something is not proven
    /// yet.
    pub(super) fn unproven(&self) -> BTreeMap<DeviceId, u64> {
        self.not_proven(|id, asked_for| match &self.relay {
            Some(_) => asked_for.min(self.there(id)),
            None => asked_for,
        })
    }

    /// The same, up to the highest batch of each id that this run ever saw the relay hold: what
    /// it deleted before the reset was asked for is lost, and the app is told.
    pub(super) fn not_proven_of_all_seen(&self) -> BTreeMap<DeviceId, u64> {
        self.not_proven(|id, asked_for| {
            let seen = self.change.seen.get(id).copied().unwrap_or(0);
            seen.max(asked_for)
        })
    }

    fn not_proven(&self, wanted: impl Fn(&DeviceId, u64) -> u64) -> BTreeMap<DeviceId, u64> {
        let Some((asked, goal)) = self.change.asked_and_goal() else {
            return BTreeMap::new();
        };
        if asked.kind != ChangeKind::Reset {
            return BTreeMap::new();
        }
        let state = self.list.state();
        let mut kept: Vec<Fingerprint> = asked.keep.clone();
        kept.retain(|device| state.is_current(device));
        kept.push(self.fingerprint);
        let mut lacking = Vec::new();
        let mut above = Vec::new();
        let alone = kept == [self.fingerprint];
        for (device, ids) in state.known_device_ids() {
            if kept.contains(device) {
                continue;
            }
            for id in ids {
                let Some(cutoff) = state.cutoffs().get(id) else {
                    continue;
                };
                let wanted = wanted(id, goal.get(id).copied().unwrap_or(0));
                let proven = self.last_proven(*id).number;
                if proven < wanted {
                    lacking.push((device, *id, wanted));
                }
                if alone && proven < cutoff.number {
                    above.push(*id);
                }
            }
        }
        if lacking.is_empty() && above.is_empty() {
            return BTreeMap::new();
        }
        let points = self.points_that_count(&kept);
        let lowered = above.into_iter().filter_map(|id| {
            let named = points.named.get(&id)?.iter().map(|batch| batch.number);
            let lowest = named.min()?;
            self.last_that_is_left(&id, lowest).map(|_| (id, lowest))
        });
        lacking
            .into_iter()
            .filter(|(device, id, _)| {
                points.stood.contains(*device) && !points.named.contains_key(id)
            })
            .map(|(_, id, wanted)| (id, wanted))
            .chain(lowered)
            .collect()
    }

    /// The device ids of [`DatabaseSync::unproven`] whose next batch is not kept, so that it is
    /// fetched only to prove it, each with the last batch proven.
    pub(super) fn to_prove(&self) -> BTreeMap<DeviceId, u64> {
        if self.lifecycle.is_identity_session() {
            return BTreeMap::new();
        }
        let unproven = self.unproven().into_keys();
        let last = unproven.map(|id| (id, self.last_proven(id).number));
        last.filter(|(id, last)| {
            let fetched = self.fetched.get(id).copied().unwrap_or(0);
            *last < self.there(id)
                && !self.refused.contains(id)
                && *last >= fetched
                && self.is_left_out(*id, last.saturating_add(1))
        })
        .collect()
    }

    /// Checks a batch that is not kept, and notes it as proven if it is the next one of its device
    /// id. Whether it was.
    pub(super) fn prove(&mut self, object: &[u8], header: &Header) -> bool {
        let id = header.device_id;
        // The next one after those let go: no need to walk the links held once more.
        let known = self.change.proven.get(&id).copied();
        let known = known.filter(|known| known.number.checked_add(1) == Some(header.number));
        let last = match known {
            Some(known) => LastBatch {
                number: known.number,
                hash: Some(known.link.hash),
            },
            None => self.last_proven(id),
        };
        if last.number.checked_add(1) != Some(header.number) {
            return false;
        }
        let before = match known {
            Some(known) => Some(known.link),
            None => self.received_link(id, last.number),
        };
        let before: BTreeMap<(DeviceId, u64), Link> = before
            .map(|link| ((id, last.number), link))
            .into_iter()
            .collect();
        let Ok(Received::Ready(taken)) = take_in(object, &self.keys, &self.list, &before) else {
            return false;
        };
        if taken.link.previous != last.hash.unwrap_or([0; 32]) {
            return false;
        }
        let proven = Proven {
            after: known.map_or(last, |known| known.after),
            number: header.number,
            link: taken.link,
        };
        self.change.proven.insert(id, proven);
        true
    }
}
