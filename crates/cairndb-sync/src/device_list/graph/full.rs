//! The state of a set of entries computed in full (`spec/sync.md` 6.4, 6.5), step by step as
//! the spec gives them: for the first entry of a branch or a merge that no kept state reaches,
//! for a reset, and when the app asks for the state after such entries.

use std::collections::{BTreeMap, BTreeSet};

use super::{Action, Graph, Marks, Signer, restates};
use crate::device_list::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use crate::device_list::state::{self, Cutoff, Epoch, State};

impl Graph {
    /// Sections 6.4 and 6.5: the state of `members`, a set of held entries that holds every
    /// ancestor of each of its entries. Indexes go up in the order entries were held, which
    /// never decides anything: every set below is ordered by device or hash.
    #[allow(clippy::too_many_lines)] // the steps of 6.4, kept in the spec's order
    pub(super) fn compute(&self, members: &Members) -> State {
        let nodes = &members.list;
        let node = |i: usize| &self.held[i].node;
        let mut marks = Marks::default();

        // What each reset saw (itself included), and the devices known in its state.
        let resets: Vec<ResetView> = nodes
            .iter()
            .copied()
            .filter(|&n| matches!(node(n).action, Action::Reset { .. }))
            .map(|at| {
                marks.see(&self.held, &[at], 0);
                let mut saw = Bits::default();
                let mut known = BTreeSet::new();
                for &n in nodes.iter().filter(|&&n| marks.has(n)) {
                    saw.insert(n);
                    known.extend(node(n).action.added());
                }
                // Indexes go up from ancestors to descendants, so one pass finds the entries
                // that saw the reset.
                let mut seen_by = Bits::default();
                seen_by.insert(at);
                for &n in nodes.iter().filter(|&&n| n > at) {
                    if self.held[n].parents.iter().any(|&p| seen_by.contains(p)) {
                        seen_by.insert(n);
                    }
                }
                ResetView {
                    at,
                    saw,
                    seen_by,
                    known,
                }
            })
            .collect();
        let keeps = |z: usize, device: &Fingerprint| node(z).action.keeps(device);

        // 1. Superseded: removals and resets that a later reset saw.
        let superseded: BTreeSet<usize> = nodes
            .iter()
            .copied()
            .filter(|&n| {
                matches!(
                    node(n).action,
                    Action::RemoveDevice { .. } | Action::Reset { .. }
                ) && resets.iter().any(|z| z.at != n && z.saw.contains(n))
            })
            .collect();

        // 2. Void by a reset: an entry that a reset did not see, of a device the reset knows
        // and does not keep, unless a reset that saw that one and keeps the device saw the
        // entry or was seen by it; and an entry of a device none of whose adds that it saw
        // stands after this step, unless a reset it saw keeps the device. Ancestors come first,
        // so one pass in index order.
        let brought_back = |z: &ResetView, device: &Fingerprint, n: usize| {
            resets.iter().any(|later| {
                later.at != z.at
                    && later.saw.contains(z.at)
                    && keeps(later.at, device)
                    && (later.saw.contains(n) || later.seen_by.contains(n))
            })
        };
        let mut adds: BTreeMap<Fingerprint, Vec<usize>> = BTreeMap::new();
        for &n in nodes {
            if let Some(device) = node(n).action.added() {
                adds.entry(*device).or_default().push(n);
            }
        }
        let mut void = BTreeSet::new();
        if !resets.is_empty() {
            // For each device added more than once, whether each entry saw an add of it that is
            // not void, carried forward from the parents: an add's fate is settled before any
            // entry above it is looked at, as entries are held parents first.
            // Only devices that sign an entry are asked about.
            let signers: BTreeSet<Fingerprint> = nodes
                .iter()
                .filter_map(|&n| match node(n).signer {
                    Signer::Device(signer) => Some(signer),
                    Signer::Identity => None,
                })
                .collect();
            let mut saw_live: BTreeMap<Fingerprint, Bits> = adds
                .iter()
                .filter(|(device, its)| its.len() > 1 && signers.contains(*device))
                .map(|(device, _)| (*device, Bits::default()))
                .collect();
            for &n in nodes {
                for (device, saw) in &mut saw_live {
                    let seen = self.held[n].parents.iter().any(|&p| {
                        saw.contains(p)
                            || (node(p).action.added() == Some(device) && !void.contains(&p))
                    });
                    if seen {
                        saw.insert(n);
                    }
                }
                let Signer::Device(signer) = node(n).signer else {
                    continue;
                };
                let dropped = resets.iter().any(|z| {
                    !z.saw.contains(n)
                        && z.known.contains(&signer)
                        && !keeps(z.at, &signer)
                        && !brought_back(z, &signer, n)
                });
                let kept = || {
                    resets
                        .iter()
                        .any(|z| keeps(z.at, &signer) && z.seen_by.contains(n))
                };
                let unfounded = || match saw_live.get(&signer) {
                    Some(saw) => !saw.contains(n),
                    // An entry is authorised only if an add of its signer is among its
                    // ancestors: with one add in the set, it is that one.
                    None => adds
                        .get(&signer)
                        .is_none_or(|its| its.iter().all(|&a| a >= n || void.contains(&a))),
                };
                if dropped || (unfounded() && !kept()) {
                    void.insert(n);
                }
            }
        }
        // The devices whose entries that saw every reset are void: those some reset drops that
        // no reset that saw it keeps.
        let doomed: BTreeSet<Fingerprint> = resets
            .iter()
            .flat_map(|z| {
                z.known.iter().filter(|device| {
                    !keeps(z.at, device)
                        && !resets.iter().any(|later| {
                            later.at != z.at && later.saw.contains(z.at) && keeps(later.at, device)
                        })
                })
            })
            .copied()
            .collect();

        // 3. Removal points.
        let mut points: BTreeMap<Fingerprint, BTreeSet<usize>> = BTreeMap::new();
        for &n in nodes {
            if let Action::RemoveDevice { device, .. } = node(n).action
                && !void.contains(&n)
                && !superseded.contains(&n)
            {
                points.entry(device).or_default().insert(n);
            }
        }
        for z in resets.iter().filter(|z| !superseded.contains(&z.at)) {
            for device in &z.known {
                if !keeps(z.at, device) {
                    points.entry(*device).or_default().insert(z.at);
                }
            }
        }

        // 4. Standing. A reset that keeps a device founds its entries as an add does.
        let mut founders = adds.clone();
        for z in &resets {
            for device in &z.known {
                if keeps(z.at, device) {
                    founders.entry(*device).or_default().push(z.at);
                }
            }
        }
        for its in founders.values_mut() {
            its.sort_unstable();
        }
        let stands = self.standing(nodes, &void, &points, &founders, &mut marks);

        // 5. Removed devices: those with a removal point, and those that an add not void by a
        // reset adds but no add that stands does, and no reset keeps. (A device whose every add
        // is void by a reset, and that no reset keeps, is neither current nor removed.)
        let mut ever_added = BTreeSet::new();
        let mut known_ids: BTreeMap<Fingerprint, BTreeSet<DeviceId>> = BTreeMap::new();
        let mut added = BTreeSet::new();
        let mut claimed = BTreeSet::new();
        for &n in nodes {
            if let Action::Reset { keep, .. } = &node(n).action {
                added.extend(keep.iter().copied());
            }
            if let Action::Create { device, ids } | Action::AddDevice { device, ids } =
                &node(n).action
            {
                ever_added.insert(*device);
                known_ids.entry(*device).or_default().extend(ids);
                if stands[n] {
                    added.insert(*device);
                }
                if !void.contains(&n) {
                    claimed.insert(*device);
                }
            }
        }
        let removed: BTreeSet<Fingerprint> = ever_added
            .iter()
            .copied()
            .filter(|device| {
                points.contains_key(device) || (claimed.contains(device) && !added.contains(device))
            })
            .collect();

        // 6. Void: an entry that does not stand, but a removal void only if by a reset.
        for &n in nodes {
            if !stands[n] && !matches!(node(n).action, Action::RemoveDevice { .. }) {
                void.insert(n);
            }
        }
        let live = |n: &usize| !void.contains(n);

        // 7. Current devices and their device ids.
        let current: BTreeSet<Fingerprint> = added.difference(&removed).copied().collect();
        let ids = current
            .iter()
            .map(|device| {
                let ids = known_ids.get(device).into_iter().flatten().copied();
                (*device, ids.collect())
            })
            .collect();

        // 8. Cut-offs: the lowest number any removal point of the device names, with the
        // hashes that trusted points (resets, and removals that stand) name at that number;
        // `[0, null]` if none does.
        let trusted = |p: usize| matches!(node(p).action, Action::Reset { .. }) || stands[p];
        let untrusted: BTreeSet<Hash> = points
            .values()
            .flatten()
            .filter(|&&p| !trusted(p))
            .map(|&p| node(p).hash)
            .collect();
        let no_points = BTreeSet::new();
        let unfounded = removed
            .difference(&added)
            .flat_map(|device| known_ids.get(device).into_iter().flatten().copied())
            .collect();
        let mut cutoffs = BTreeMap::new();
        for device in &removed {
            for id in known_ids.get(device).into_iter().flatten() {
                let named: Vec<(usize, LastBatch)> = points
                    .get(device)
                    .unwrap_or(&no_points)
                    .iter()
                    .filter_map(|&p| Some((p, *cutoffs_named(&node(p).action)?.get(id)?)))
                    .collect();
                let lowest = named
                    .iter()
                    .map(|(_, batch)| batch.number)
                    .min()
                    .unwrap_or(0);
                let hashes: BTreeSet<Hash> = named
                    .iter()
                    .filter(|(p, batch)| batch.number == lowest && trusted(*p))
                    .filter_map(|(_, batch)| batch.hash)
                    .collect();
                let number = if hashes.is_empty() { 0 } else { lowest };
                cutoffs.insert(
                    *id,
                    Cutoff {
                        number,
                        hashes: hashes.into_iter().collect(),
                    },
                );
            }
        }

        // 9. Reset advised.
        let reset_advised = !untrusted.is_empty() || cutoffs.values().any(Cutoff::is_disputed);

        // 10. Epoch (6.5): the safe epoch entry of the highest epoch with the lowest hash.
        let epoch_of = |n: usize| node(n).action.epoch();
        let highest_epoch = nodes.iter().filter_map(|&n| epoch_of(n)).max().unwrap_or(0);
        let epoch_entries: Vec<usize> = nodes
            .iter()
            .copied()
            .filter(|n| live(n) && epoch_of(*n).is_some())
            .collect();
        let removal_points: BTreeSet<usize> = resets
            .iter()
            .map(|z| z.at)
            .filter(|z| !superseded.contains(z))
            .chain(points.values().flatten().copied())
            .collect();
        let lowest_point = removal_points.iter().map(|&p| node(p).number).min();
        let top = epoch_entries.iter().filter_map(|&n| epoch_of(n)).max();
        let mut candidates: Vec<usize> = epoch_entries
            .iter()
            .copied()
            .filter(|&n| epoch_of(n) == top)
            .collect();
        candidates.sort_unstable_by_key(|&n| node(n).hash);
        let points: Vec<usize> = removal_points.iter().copied().collect();
        let safe = if candidates.len() > points.len().div_ceil(64) {
            // Many entries tie: one pass for each 64 removal points, not one walk for each.
            let mut saw_all = vec![true; candidates.len()];
            self.carry(
                &points,
                &candidates,
                Direction::Forward,
                |j, block, word| {
                    let size = (points.len() - block * 64).min(64);
                    saw_all[j] &= word == u64::MAX >> (64 - size);
                },
            );
            candidates
                .iter()
                .zip(saw_all)
                .find(|(_, all)| *all)
                .map(|(&n, _)| n)
        } else {
            candidates.into_iter().find(|&n| {
                marks.see(&self.held, &[n], lowest_point.unwrap_or(0));
                removal_points.iter().all(|&p| marks.has(p))
            })
        };
        let epoch = safe.map(|n| Epoch {
            number: top.unwrap_or(0),
            entry: node(n).hash,
        });

        // What the app is told about devices a removed device added in entries a removal saw,
        // and who added whom in live entries, which moving the state on reads (`step.rs`).
        let mut added_by_removed: BTreeMap<Fingerprint, BTreeSet<Fingerprint>> = BTreeMap::new();
        let mut added_live_by: BTreeMap<Fingerprint, BTreeSet<Fingerprint>> = BTreeMap::new();
        let mut adders: BTreeMap<Fingerprint, BTreeSet<Fingerprint>> = BTreeMap::new();
        for &n in nodes.iter().filter(|n| live(n)) {
            if let (Action::AddDevice { device, .. }, Signer::Device(signer)) =
                (&node(n).action, node(n).signer)
            {
                added_live_by.entry(signer).or_default().insert(*device);
                adders.entry(*device).or_default().insert(signer);
                if removed.contains(&signer) && current.contains(device) {
                    added_by_removed.entry(signer).or_default().insert(*device);
                }
            }
        }

        // 11. Heads, sorted by hash.
        let mut has_child = Bits::default();
        for &n in nodes {
            for &parent in &self.held[n].parents {
                has_child.insert(parent);
            }
        }
        let heads: BTreeSet<Hash> = nodes
            .iter()
            .filter(|&&n| !has_child.contains(n))
            .map(|&n| node(n).hash)
            .collect();

        State {
            needs_rotation: epoch.is_none() && !epoch_entries.is_empty(),
            needs_reset: current.is_empty() && !nodes.is_empty(),
            reset_advised,
            void: void.iter().map(|&n| node(n).hash).collect(),
            superseded: superseded.iter().map(|&n| node(n).hash).collect(),
            current,
            removed,
            ids,
            cutoffs,
            unfounded,
            untrusted,
            epoch,
            added_by_removed,
            heads,
            ever_added,
            known_ids,
            highest_epoch,
            doomed,
            added_live_by,
            adders,
            size: nodes.len(),
            removals: nodes.iter().filter(|&&n| restates(&node(n).action)).count(),
            top_epoch: top.unwrap_or(0),
            members: {
                let mut members = state::Members::default();
                for &n in nodes {
                    members.insert(n);
                }
                members
            },
        }
    }

    /// For each entry of a device with more than one founder (an add, or a reset that keeps the
    /// device), which of the device's founders it saw: one bit per founder, in the order of
    /// `founders` (the entries of a device added once and kept by no reset all saw its add, as
    /// it authorised them). Worked out per device by [`Graph::carry`], in time
    /// O(w ⌈min(m, c) / 64⌉) for a device with m founders and c entries, w entries apart; the
    /// answer takes m c / 64 words.
    fn founders_seen(
        &self,
        signed: &BTreeMap<Fingerprint, Vec<usize>>,
        founders: &BTreeMap<Fingerprint, Vec<usize>>,
    ) -> BTreeMap<usize, Vec<u64>> {
        let mut seen = BTreeMap::new();
        for (device, its) in signed {
            let Some(device_founders) = founders.get(device).filter(|a| a.len() > 1) else {
                continue;
            };
            let words = device_founders.len().div_ceil(64);
            let mut bits: Vec<Vec<u64>> = vec![vec![0_u64; words]; its.len()];
            if device_founders.len() <= its.len() {
                // From each block of founders forward to the entries.
                self.carry(
                    device_founders,
                    its,
                    Direction::Forward,
                    |j, block, word| {
                        bits[j][block] = word;
                    },
                );
            } else {
                // From each block of entries back to the founders.
                self.carry(
                    its,
                    device_founders,
                    Direction::Back,
                    |i, block, mut word| {
                        while word != 0 {
                            let j = block * 64 + word.trailing_zeros() as usize;
                            bits[j][i / 64] |= 1 << (i % 64);
                            word &= word - 1;
                        }
                    },
                );
            }
            for (&n, mut its_bits) in its.iter().zip(bits) {
                // An entry does not see itself as a founder.
                if let Ok(i) = device_founders.binary_search(&n) {
                    its_bits[i / 64] &= !(1 << (i % 64));
                }
                seen.insert(n, its_bits);
            }
        }
        seen
    }

    /// For each of a device's entries `its`, whether every one of its removal `points` saw it
    /// (a point sees itself): by a walk back when there is one point, otherwise by
    /// [`Graph::carry`], in O(w ⌈min(c, q) / 64⌉) for c entries and q points, w entries apart.
    fn seen_by_every(
        &self,
        its: &[usize],
        points: &[usize],
        marks: &mut Marks,
    ) -> Vec<(usize, bool)> {
        let mut every = vec![true; its.len()];
        if let [point] = points {
            // One point: a walk back from it, through its ancestors only.
            let floor = its.iter().map(|&n| self.held[n].node.number).min();
            marks.see(&self.held, &[*point], floor.unwrap_or(0));
            for (j, every) in every.iter_mut().enumerate() {
                *every = marks.has(its[j]);
            }
        } else if points.is_empty() {
            // No removal: every entry is early.
        } else if its.len() <= points.len() {
            // From each block of entries forward to the points: the entries every point saw.
            let mut all = vec![u64::MAX; its.len().div_ceil(64)];
            self.carry(its, points, Direction::Forward, |_, block, word| {
                all[block] &= word;
            });
            for (j, every) in every.iter_mut().enumerate() {
                *every = all[j / 64] & (1 << (j % 64)) != 0;
            }
        } else {
            // From each block of points back to the entries: an entry every point of it saw.
            self.carry(points, its, Direction::Back, |j, block, word| {
                let size = (points.len() - block * 64).min(64);
                let full = u64::MAX >> (64 - size);
                every[j] &= word == full;
            });
        }
        its.iter().copied().zip(every).collect()
    }

    /// Which entries of `to` each entry of `from` reaches: going `Forward`, whether it is the
    /// entry or one of its ancestors; going `Back`, whether it is the entry or one of its
    /// descendants. Calls `found(j, block, word)` for each entry `to[j]` and each block of 64
    /// entries of `from`, with bit `b` of `word` set when `from[block * 64 + b]` reaches it.
    /// One pass per block over the w entries between the lowest and the highest of both, so
    /// O(w ⌈f / 64⌉) for f entries in `from`, in O(w) memory. Entries are held parents first,
    /// so every path between two entries stays between them.
    fn carry(
        &self,
        from: &[usize],
        to: &[usize],
        direction: Direction,
        mut found: impl FnMut(usize, usize, u64),
    ) {
        if from.is_empty() || to.is_empty() {
            return;
        }
        let (Some(&lo), Some(&hi)) = (from.iter().chain(to).min(), from.iter().chain(to).max())
        else {
            return;
        };
        let mut bits = vec![0_u64; hi - lo + 1];
        for (block, sources) in from.chunks(64).enumerate() {
            bits.fill(0);
            for (b, &n) in sources.iter().enumerate() {
                bits[n - lo] |= 1 << b;
            }
            match direction {
                Direction::Forward => {
                    for i in lo..=hi {
                        for &parent in &self.held[i].parents {
                            if parent >= lo {
                                bits[i - lo] |= bits[parent - lo];
                            }
                        }
                    }
                }
                Direction::Back => {
                    for i in (lo..=hi).rev() {
                        for &parent in &self.held[i].parents {
                            if parent >= lo {
                                bits[parent - lo] |= bits[i - lo];
                            }
                        }
                    }
                }
            }
            for (j, &n) in to.iter().enumerate() {
                found(j, block, bits[n - lo]);
            }
        }
    }

    /// Section 6.4 step 4: the entries that every removal point of their device saw (**early**),
    /// worked out per device by [`Graph::seen_by_every`].
    fn early(
        &self,
        signed: &BTreeMap<Fingerprint, Vec<usize>>,
        points: &BTreeMap<Fingerprint, BTreeSet<usize>>,
        marks: &mut Marks,
    ) -> Vec<bool> {
        let mut early = vec![false; self.held.len()];
        for (device, its) in signed {
            let device_points: Vec<usize> = points
                .get(device)
                .map(|p| p.iter().copied().collect())
                .unwrap_or_default();
            for (n, every) in self.seen_by_every(its, &device_points, marks) {
                early[n] = every;
            }
        }
        early
    }

    /// Section 6.4 step 4: which entries stand, the least set that holds every entry of the
    /// identity, and each other entry `e`, not void by a reset, whose signer `D` has a founder
    /// that stands (an add, or a reset that keeps `D`) among `e`'s ancestors, if every removal
    /// point of `D` but `e` saw `e` (`e` is **early**), or one that stands did (`e` is
    /// **witnessed**).
    ///
    /// Grown from the entries of the identity by a work list: when a founder stands, the entries of
    /// its device that saw it are looked at again; when a removal point stands, a walk back from it
    /// marks the entries of its device it saw, stopping where an earlier walk for that device went.
    /// Which entries are early, and which founders each entry saw, are worked out per device by
    /// [`Graph::carry`]. So for d devices with entries that may stand, each spread over at most n
    /// entries, the cost is O(d n ⌈x / 64⌉), where x is the most removal points, entries or
    /// founders the smaller side has for one device (a device removed at most 64 times, or added
    /// at most 64 times, costs O(n)); the memory is O(n + k m / 64) for k entries of devices with
    /// more than one founder, and at most m founders.
    fn standing(
        &self,
        nodes: &[usize],
        void: &BTreeSet<usize>,
        points: &BTreeMap<Fingerprint, BTreeSet<usize>>,
        founders: &BTreeMap<Fingerprint, Vec<usize>>,
        marks: &mut Marks,
    ) -> Vec<bool> {
        let node = |i: usize| &self.held[i].node;
        let size = self.held.len();
        // Each device's entries that may stand: not void by a reset.
        let mut signed: BTreeMap<Fingerprint, Vec<usize>> = BTreeMap::new();
        for &n in nodes {
            if let Signer::Device(signer) = node(n).signer
                && !void.contains(&n)
            {
                signed.entry(signer).or_default().push(n);
            }
        }
        let lowest = |its: &[usize]| its.iter().map(|&n| node(n).number).min().unwrap_or(0);
        let may_stand = |n: usize, device: &Fingerprint| {
            node(n).signer == Signer::Device(*device) && !void.contains(&n)
        };

        let early = self.early(&signed, points, marks);
        // The removal points of each device with entries that may stand, by point.
        let mut removes: BTreeMap<usize, Vec<Fingerprint>> = BTreeMap::new();
        for (device, its) in points {
            if signed.contains_key(device) {
                for &p in its {
                    removes.entry(p).or_default().push(*device);
                }
            }
        }
        // Per device, the entries that a removal point of it that stands saw, as far as walked:
        // each walk stops where an earlier one of the same device went.
        let mut walked: BTreeMap<Fingerprint, Bits> = BTreeMap::new();

        let founders_seen = self.founders_seen(&signed, founders);

        let mut stands = vec![false; size];
        let mut founded = vec![false; size];
        let mut witnessed = vec![false; size];
        let mut work: Vec<usize> = Vec::new();
        for &n in nodes {
            if node(n).signer == Signer::Identity {
                stands[n] = true;
                work.push(n);
            }
        }
        let empty = Vec::new();
        while let Some(s) = work.pop() {
            let mut look_at: Vec<usize> = Vec::new();
            let founds: Vec<&Fingerprint> = match &node(s).action {
                Action::Reset { keep, .. } => keep.iter().collect(),
                action => action.added().into_iter().collect(),
            };
            for device in founds {
                // Which founder of the device `s` is, if it has more than one.
                let position = founders
                    .get(device)
                    .filter(|its| its.len() > 1)
                    .and_then(|its| its.binary_search(&s).ok());
                for &n in signed.get(device).unwrap_or(&empty) {
                    let saw_it = position.is_none_or(|i| {
                        founders_seen
                            .get(&n)
                            .is_some_and(|bits| bits[i / 64] & (1 << (i % 64)) != 0)
                    });
                    if saw_it && !founded[n] {
                        founded[n] = true;
                        look_at.push(n);
                    }
                }
            }
            for device in removes.get(&s).into_iter().flatten() {
                let floor = lowest(&signed[device]);
                if points[device].len() == 1 {
                    // Its only removal point: walked from once.
                    marks.see(&self.held, &[s], floor);
                    for &n in &signed[device] {
                        if n != s && marks.has(n) && !witnessed[n] {
                            witnessed[n] = true;
                            look_at.push(n);
                        }
                    }
                    continue;
                }
                let walked = walked.entry(*device).or_default();
                if walked.contains(s) {
                    // A removal of it that stands saw `s`, so saw what `s` saw.
                    continue;
                }
                let mut stack: Vec<usize> = self.held[s].parents.clone();
                while let Some(i) = stack.pop() {
                    if self.held[i].node.number < floor || walked.contains(i) {
                        continue;
                    }
                    walked.insert(i);
                    if may_stand(i, device) && !witnessed[i] {
                        witnessed[i] = true;
                        look_at.push(i);
                    }
                    stack.extend(self.held[i].parents.iter().copied());
                }
            }
            for n in look_at {
                if !stands[n] && founded[n] && (early[n] || witnessed[n]) {
                    stands[n] = true;
                    work.push(n);
                }
            }
        }
        stands
    }

    /// Every entry held.
    pub(super) fn everything(&self) -> Members {
        Members {
            list: (0..self.held.len()).collect(),
        }
    }

    /// The entries at `from` and their ancestors.
    pub(super) fn closure(&self, from: &[usize]) -> Members {
        let mut marks = Marks::default();
        marks.see(&self.held, from, 0);
        Members {
            list: (0..self.held.len()).filter(|&i| marks.has(i)).collect(),
        }
    }
}

/// A set of held entries that holds every ancestor of each of its entries, by index, in
/// increasing order (so ancestors first).
pub(super) struct Members {
    list: Vec<usize>,
}

/// A reset, the entries it saw, the entries that saw it, and the devices known in its state.
struct ResetView {
    at: usize,
    saw: Bits,
    seen_by: Bits,
    known: BTreeSet<Fingerprint>,
}

/// The cut-offs a removal or a reset names.
fn cutoffs_named(action: &Action) -> Option<&BTreeMap<DeviceId, LastBatch>> {
    match action {
        Action::RemoveDevice { cutoffs, .. } | Action::Reset { cutoffs, .. } => Some(cutoffs),
        _ => None,
    }
}

/// A set of entry indexes.
#[derive(Clone, Debug, Default)]
struct Bits(Vec<u64>);

impl Bits {
    fn contains(&self, i: usize) -> bool {
        self.0
            .get(i / 64)
            .is_some_and(|word| word & (1 << (i % 64)) != 0)
    }

    fn insert(&mut self, i: usize) {
        if self.0.len() <= i / 64 {
            self.0.resize(i / 64 + 1, 0);
        }
        self.0[i / 64] |= 1 << (i % 64);
    }
}

/// Which way [`Graph::carry`] goes: from entries to their descendants, or to their
/// ancestors.
#[derive(Clone, Copy)]
enum Direction {
    Forward,
    Back,
}
