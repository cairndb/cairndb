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
                ResetView { at, saw, known }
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

        // 2. Void by a reset that did not see the entry, knows its signer and does not keep
        // it, unless a reset that saw both keeps it.
        let mut void = BTreeSet::new();
        if !resets.is_empty() {
            for &n in nodes {
                let Signer::Device(signer) = node(n).signer else {
                    continue;
                };
                let voided = resets.iter().any(|z| {
                    !z.saw.contains(n)
                        && z.known.contains(&signer)
                        && !keeps(z.at, &signer)
                        && !resets.iter().any(|later| {
                            later.at != z.at
                                && later.saw.contains(z.at)
                                && later.saw.contains(n)
                                && keeps(later.at, &signer)
                        })
                });
                if voided {
                    void.insert(n);
                }
            }
        }
        let doomed: BTreeSet<Fingerprint> = resets
            .iter()
            .flat_map(|z| z.known.iter().filter(|device| !keeps(z.at, device)))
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

        // Whether some removal point of an entry's signer saw the entry, for signers with
        // removal points: what steps 4, 6 and 8 ask.
        let mut by_signer: BTreeMap<Fingerprint, Vec<usize>> = BTreeMap::new();
        for &n in nodes {
            if let Signer::Device(signer) = node(n).signer {
                by_signer.entry(signer).or_default().push(n);
            }
        }
        let mut seen_by_removal = vec![false; self.held.len()];
        for (device, its) in &points {
            let entries = by_signer.get(device);
            self.see_removals(entries, its, &mut marks, &mut seen_by_removal);
        }

        // 4. Cascade: a device whose every add that is not void was signed by a removed device
        // unseen by its removals is removed with them. A device is looked at again when one of
        // the devices that added it gets removal points.
        let mut adds: BTreeMap<Fingerprint, Vec<usize>> = BTreeMap::new();
        let mut added_by: BTreeMap<Fingerprint, BTreeSet<Fingerprint>> = BTreeMap::new();
        for &n in nodes.iter().filter(|n| !void.contains(n)) {
            if let Some(device) = node(n).action.added() {
                adds.entry(*device).or_default().push(n);
                if let Signer::Device(signer) = node(n).signer {
                    added_by.entry(signer).or_default().insert(*device);
                }
            }
        }
        let mut work: Vec<Fingerprint> = adds.keys().copied().collect();
        while let Some(device) = work.pop() {
            if points.contains_key(&device) {
                continue;
            }
            let unseen = |n: usize| match (&node(n).action, node(n).signer) {
                (Action::AddDevice { .. }, Signer::Device(signer)) => {
                    points.contains_key(&signer) && !seen_by_removal[n]
                }
                _ => false,
            };
            let its = &adds[&device];
            if !its.iter().all(|&n| unseen(n)) {
                continue;
            }
            let inherited: BTreeSet<usize> = its
                .iter()
                .filter_map(|&n| match node(n).signer {
                    Signer::Device(signer) => points.get(&signer),
                    Signer::Identity => None,
                })
                .flatten()
                .copied()
                .collect();
            let entries = by_signer.get(&device);
            self.see_removals(entries, &inherited, &mut marks, &mut seen_by_removal);
            points.insert(device, inherited);
            let added = added_by.get(&device).into_iter().flatten();
            work.extend(added.filter(|added| !points.contains_key(*added)));
        }

        // 5. Removed devices.
        let removed: BTreeSet<Fingerprint> = points.keys().copied().collect();

        // 6. Void by a removal: a removed device's entries, but its removals, that none of its
        // removal points saw.
        for &n in nodes {
            if let Signer::Device(signer) = node(n).signer
                && !matches!(node(n).action, Action::RemoveDevice { .. })
                && removed.contains(&signer)
                && !seen_by_removal[n]
            {
                void.insert(n);
            }
        }
        let live = |n: &usize| !void.contains(n);

        // 7. Current devices and their device ids.
        let mut ever_added = BTreeSet::new();
        let mut known_ids: BTreeMap<Fingerprint, BTreeSet<DeviceId>> = BTreeMap::new();
        let mut added = BTreeSet::new();
        for &n in nodes {
            if let Action::Create { device, ids } | Action::AddDevice { device, ids } =
                &node(n).action
            {
                ever_added.insert(*device);
                known_ids.entry(*device).or_default().extend(ids);
                if live(&n) {
                    added.insert(*device);
                }
            }
        }
        let current: BTreeSet<Fingerprint> = added.difference(&removed).copied().collect();
        let ids = current
            .iter()
            .map(|device| {
                let ids = known_ids.get(device).into_iter().flatten().copied();
                (*device, ids.collect())
            })
            .collect();

        // 8. Cut-offs, from trusted removal points, the lowest number counting.
        let trusted = |p: usize| match node(p).signer {
            _ if matches!(node(p).action, Action::Reset { .. }) => true,
            Signer::Identity => true,
            Signer::Device(signer) => !removed.contains(&signer) || seen_by_removal[p],
        };
        let untrusted: BTreeSet<Hash> = points
            .values()
            .flatten()
            .filter(|&&p| !trusted(p))
            .map(|&p| node(p).hash)
            .collect();
        let mut cutoffs = BTreeMap::new();
        for device in &removed {
            for id in known_ids.get(device).into_iter().flatten() {
                let named: Vec<LastBatch> = points[device]
                    .iter()
                    .filter(|&&p| trusted(p))
                    .filter_map(|&p| cutoffs_named(&node(p).action)?.get(id).copied())
                    .collect();
                let number = named.iter().map(|batch| batch.number).min().unwrap_or(0);
                let hashes: BTreeSet<Hash> = named
                    .iter()
                    .filter(|batch| batch.number == number)
                    .filter_map(|batch| batch.hash)
                    .collect();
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
        let safe = candidates.into_iter().find(|&n| {
            marks.see(&self.held, &[n], lowest_point.unwrap_or(0));
            removal_points.iter().all(|&p| marks.has(p))
        });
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

    /// Notes, for each of a device's `entries`, whether one of its removal `points` saw it.
    fn see_removals(
        &self,
        entries: Option<&Vec<usize>>,
        points: &BTreeSet<usize>,
        marks: &mut Marks,
        seen: &mut [bool],
    ) {
        let Some(entries) = entries else {
            return;
        };
        let floor = entries.iter().map(|&n| self.held[n].node.number).min();
        let from: Vec<usize> = points.iter().copied().collect();
        marks.see(&self.held, &from, floor.unwrap_or(0));
        for &n in entries {
            seen[n] = marks.has(n);
        }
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

/// A reset, the entries it saw, and the devices known in its state.
struct ResetView {
    at: usize,
    saw: Bits,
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
