//! The first, plain implementation of the device list's rules (`spec/sync.md` 6.3 to 6.5), kept for
//! the tests as a reference: it computes the state of an entry's ancestors in full for every entry,
//! and keeps a set of ancestors per entry. The tests check that [`Graph`](super::graph::Graph),
//! which keeps state per entry instead, gives the same refusals and the same state.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::graph::{Action, Node, Refusal, Signer};
use super::state::{Cutoff, Epoch, State};

const MAX_PARENTS: usize = 256;

/// The authorised entries, each with its ancestors, and the state of all of them.
#[derive(Debug, Default)]
pub(crate) struct Reference {
    held: Vec<Held>,
    index: HashMap<Hash, usize>,
    all: Bits,
    state: State,
}

#[derive(Debug)]
struct Held {
    node: Node,
    /// Every entry it comes after (strict ancestors), by index. Ancestors are always held
    /// before an entry, so their indexes are lower.
    ancestors: Bits,
    /// The devices added by its ancestors, void or not (for a `reset`, the devices it knows).
    known_before: BTreeSet<Fingerprint>,
}

impl Reference {
    /// The state of every entry held, as of the last [`Reference::refresh`].
    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// Computes the state of every entry held again, once after a run of inserts.
    pub(crate) fn refresh(&mut self) {
        self.state = self.compute(&self.all);
    }

    /// The state of the held entries at `members`, which must hold every ancestor of each.
    pub(crate) fn state_of(&self, members: &[usize]) -> State {
        let mut bits = Bits::default();
        for &i in members {
            bits.insert(i);
        }
        self.compute(&bits)
    }

    /// Takes back the entry held last.
    pub(crate) fn pop(&mut self) {
        let held = self.held.pop().expect("an entry is held");
        self.index.remove(&held.node.hash);
        self.all.remove(self.held.len());
    }

    /// Adds `node` if it is authorised in the state of its ancestors (6.3). The state of everything
    /// held is computed again by [`Reference::refresh`]. Every parent must be held.
    /// `identity_grant_passes` says whether its identity grant passed the checks of 6.3, for an
    /// entry that starts an epoch.
    pub(crate) fn insert(
        &mut self,
        node: Node,
        identity_grant_passes: bool,
    ) -> Result<(), Refusal> {
        let parents: Vec<usize> = node
            .parents
            .iter()
            .map(|parent| self.index[parent])
            .collect();
        let mut ancestors = Bits::default();
        for &parent in &parents {
            ancestors.insert(parent);
            ancestors.union_with(&self.held[parent].ancestors);
        }
        let before = self.compute(&ancestors);
        self.authorise(&node, &parents, &before, identity_grant_passes)?;

        let at = self.held.len();
        self.index.insert(node.hash, at);
        self.held.push(Held {
            node,
            ancestors,
            known_before: before.ever_added,
        });
        self.all.insert(at);
        Ok(())
    }

    /// Section 6.3: whether `node` is authorised in `state`, the state of its ancestors.
    fn authorise(
        &self,
        node: &Node,
        parents: &[usize],
        state: &State,
        identity_grant_passes: bool,
    ) -> Result<(), Refusal> {
        let invalid = Err(Refusal::InvalidEntry);
        let mut distinct = parents.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() != parents.len() || parents.len() > MAX_PARENTS {
            return invalid;
        }
        // Parents are heads of the set the signer held: none comes before another (6.1).
        if parents
            .iter()
            .any(|&p| parents.iter().any(|&q| self.held[q].ancestors.contains(p)))
        {
            return invalid;
        }
        let highest_parent = parents.iter().map(|&p| self.held[p].node.number).max();
        if Some(node.number) != highest_parent.unwrap_or(0).checked_add(1) {
            return invalid;
        }

        let epoch = if let Action::Create { .. } = node.action {
            // The one `create` of the database, by the identity, first in its list.
            let has_create = self
                .held
                .iter()
                .any(|held| matches!(held.node.action, Action::Create { .. }));
            if !parents.is_empty() || node.signer != Signer::Identity || has_create {
                return invalid;
            }
            Some(1)
        } else {
            if parents.is_empty() {
                return invalid;
            }
            if let Signer::Device(signer) = node.signer {
                if matches!(node.action, Action::Reset { .. }) {
                    return invalid;
                }
                if !state.current.contains(&signer) {
                    return Err(Refusal::DeviceRemoved);
                }
            }
            let Some(next_epoch) = state.highest_epoch.checked_add(1) else {
                return invalid;
            };
            match &node.action {
                Action::Create { .. } => unreachable!("handled above"),
                Action::AddDevice { device, ids } => {
                    // A removed device comes back only by a reset that keeps it.
                    if state.current.contains(device)
                        || state.removed.contains(device)
                        || ids.len() != 1
                    {
                        return invalid;
                    }
                    None
                }
                Action::RemoveDevice {
                    device,
                    cutoffs,
                    epoch,
                } => {
                    let leaving = node.signer == Signer::Device(*device);
                    let want = if leaving { None } else { Some(next_epoch) };
                    if !state.current.contains(device)
                        || !names_exactly(cutoffs, state.known_ids.get(device))
                        || *epoch != want
                    {
                        return invalid;
                    }
                    *epoch
                }
                Action::Rotate { epoch } => {
                    if *epoch != next_epoch {
                        return invalid;
                    }
                    Some(*epoch)
                }
                Action::Reset {
                    keep,
                    cutoffs,
                    epoch,
                } => {
                    let gone: BTreeSet<DeviceId> = state
                        .ever_added
                        .difference(keep)
                        .filter_map(|device| state.known_ids.get(device))
                        .flatten()
                        .copied()
                        .collect();
                    if keep.is_empty()
                        || !keep.is_subset(&state.ever_added)
                        || !names_exactly(cutoffs, Some(&gone))
                        || *epoch != next_epoch
                    {
                        return invalid;
                    }
                    Some(*epoch)
                }
            }
        };
        // An entry that starts an epoch carries the identity's grant of it.
        if epoch.is_some() && !identity_grant_passes {
            return invalid;
        }
        Ok(())
    }

    /// Sections 6.4 and 6.5: the state of `members`, a set of held entries that holds every
    /// ancestor of each of its entries. Indexes go up in the order entries were held, which
    /// never decides anything: every set below is ordered by device or hash.
    #[allow(clippy::too_many_lines)] // the steps of 6.4, kept in the spec's order
    fn compute(&self, members: &Bits) -> State {
        let nodes: Vec<usize> = members.iter().collect();
        let node = |i: usize| &self.held[i].node;
        let saw = |p: usize, e: usize| p == e || self.held[e].ancestors.contains(p);
        let resets: Vec<usize> = nodes
            .iter()
            .copied()
            .filter(|&n| matches!(node(n).action, Action::Reset { .. }))
            .collect();
        let keeps = |z: usize, device: &Fingerprint| match &node(z).action {
            Action::Reset { keep, .. } => keep.contains(device),
            _ => false,
        };

        // 1. Superseded: removals and resets that a later reset saw.
        let superseded: BTreeSet<usize> = nodes
            .iter()
            .copied()
            .filter(|&n| {
                matches!(
                    node(n).action,
                    Action::RemoveDevice { .. } | Action::Reset { .. }
                ) && resets.iter().any(|&z| self.held[z].ancestors.contains(n))
            })
            .collect();

        // 2. Void by a reset: an entry that a reset did not see, of a device the reset knows
        // and does not keep, unless a reset that saw that one and keeps the device saw the
        // entry or was seen by it; and an entry of a device whose every add it saw is void by a
        // reset, unless a reset it saw keeps the device. Ancestors come first, so one pass.
        let mut void = BTreeSet::new();
        for &n in &nodes {
            let Signer::Device(signer) = node(n).signer else {
                continue;
            };
            let dropped = resets.iter().any(|&z| {
                !saw(n, z)
                    && self.held[z].known_before.contains(&signer)
                    && !keeps(z, &signer)
                    && !resets.iter().any(|&later| {
                        self.held[later].ancestors.contains(z)
                            && (saw(n, later) || saw(later, n))
                            && keeps(later, &signer)
                    })
            });
            let unfounded = !resets.is_empty()
                && !nodes.iter().any(|&a| {
                    self.held[n].ancestors.contains(a)
                        && (node(a).action.added() == Some(&signer) && !void.contains(&a)
                            || keeps(a, &signer))
                });
            if dropped || unfounded {
                void.insert(n);
            }
        }

        // 3. Removal points.
        let mut points: BTreeMap<Fingerprint, BTreeSet<usize>> = BTreeMap::new();
        for &n in &nodes {
            if let Action::RemoveDevice { device, .. } = node(n).action
                && !void.contains(&n)
                && !superseded.contains(&n)
            {
                points.entry(device).or_default().insert(n);
            }
        }
        for &z in resets.iter().filter(|z| !superseded.contains(z)) {
            for device in &self.held[z].known_before {
                if !keeps(z, device) {
                    points.entry(*device).or_default().insert(z);
                }
            }
        }

        // 4. Standing: the least set of entries that holds every entry of the identity, and
        // each other entry `e` not void by a reset whose signer `D` has an add that stands, or a
        // reset that keeps it, among `e`'s ancestors, if every removal point of `D` but `e` saw
        // `e`, or one that stands did.
        let no_points = BTreeSet::new();
        let mut stands: BTreeSet<usize> = nodes
            .iter()
            .copied()
            .filter(|&n| node(n).signer == Signer::Identity)
            .collect();
        loop {
            let more: Vec<usize> = nodes
                .iter()
                .copied()
                .filter(|n| !stands.contains(n) && !void.contains(n))
                .filter(|&n| {
                    let Signer::Device(signer) = node(n).signer else {
                        return false;
                    };
                    let founded = nodes.iter().any(|&a| {
                        stands.contains(&a)
                            && (node(a).action.added() == Some(&signer) || keeps(a, &signer))
                            && self.held[n].ancestors.contains(a)
                    });
                    let others = points.get(&signer).unwrap_or(&no_points);
                    let mut others = others.iter().copied().filter(|&r| r != n);
                    let before = others.clone().all(|r| saw(n, r))
                        || others.any(|r| stands.contains(&r) && saw(n, r));
                    founded && before
                })
                .collect();
            if more.is_empty() {
                break;
            }
            stands.extend(more);
        }

        // 5. Removed devices: those with a removal point, and those that an add not void by a
        // reset adds but no add that stands does, and no reset keeps. (A device whose every add
        // is void by a reset, and that no reset keeps, is neither current nor removed.)
        let mut ever_added = BTreeSet::new();
        let mut known_ids: BTreeMap<Fingerprint, BTreeSet<DeviceId>> = BTreeMap::new();
        let mut added = BTreeSet::new();
        let mut claimed = BTreeSet::new();
        for &n in &nodes {
            if let Action::Reset { keep, .. } = &node(n).action {
                added.extend(keep.iter().copied());
            }
            if let Action::Create { device, ids } | Action::AddDevice { device, ids } =
                &node(n).action
            {
                ever_added.insert(*device);
                known_ids.entry(*device).or_default().extend(ids);
                if stands.contains(&n) {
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
        for &n in &nodes {
            if !stands.contains(&n) && !matches!(node(n).action, Action::RemoveDevice { .. }) {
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
        // hashes that trusted points (resets and removals that stand) name at that number;
        // `[0, null]` if none does.
        let trusted =
            |p: usize| matches!(node(p).action, Action::Reset { .. }) || stands.contains(&p);
        let untrusted: BTreeSet<Hash> = points
            .values()
            .flatten()
            .filter(|&&p| !trusted(p))
            .map(|&p| node(p).hash)
            .collect();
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
        let epoch_of = |n: usize| match &node(n).action {
            Action::Create { .. } => Some(1),
            Action::AddDevice { .. } => None,
            Action::RemoveDevice { epoch, .. } => *epoch,
            Action::Rotate { epoch } | Action::Reset { epoch, .. } => Some(*epoch),
        };
        let highest_epoch = nodes.iter().filter_map(|&n| epoch_of(n)).max().unwrap_or(0);
        let epoch_entries: Vec<usize> = nodes
            .iter()
            .copied()
            .filter(|n| live(n) && epoch_of(*n).is_some())
            .collect();
        let removal_points: BTreeSet<usize> = resets
            .iter()
            .copied()
            .filter(|z| !superseded.contains(z))
            .chain(points.values().flatten().copied())
            .collect();
        let top = epoch_entries.iter().filter_map(|&n| epoch_of(n)).max();
        let epoch = epoch_entries
            .iter()
            .copied()
            .filter(|&n| epoch_of(n) == top && removal_points.iter().all(|&p| saw(p, n)))
            .map(|n| node(n).hash)
            .min()
            .map(|entry| Epoch {
                number: top.unwrap_or(0),
                entry,
            });

        // What the app is told about devices a removed device added in entries a removal saw.
        let mut added_by_removed: BTreeMap<Fingerprint, BTreeSet<Fingerprint>> = BTreeMap::new();
        for &n in nodes.iter().filter(|n| live(n)) {
            if let (Action::AddDevice { device, .. }, Signer::Device(signer)) =
                (&node(n).action, node(n).signer)
                && removed.contains(&signer)
                && current.contains(device)
            {
                added_by_removed.entry(signer).or_default().insert(*device);
            }
        }

        // 11. Heads, sorted by hash.
        let mut has_child = Bits::default();
        for &n in &nodes {
            for parent in &node(n).parents {
                has_child.insert(self.index[parent]);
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
            ..State::default()
        }
    }
}

/// Whether `cutoffs` names exactly the device ids `ids`.
fn names_exactly(
    cutoffs: &BTreeMap<DeviceId, LastBatch>,
    ids: Option<&BTreeSet<DeviceId>>,
) -> bool {
    cutoffs.keys().eq(ids.into_iter().flatten())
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

    fn remove(&mut self, i: usize) {
        if let Some(word) = self.0.get_mut(i / 64) {
            *word &= !(1 << (i % 64));
        }
    }

    fn union_with(&mut self, other: &Self) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), 0);
        }
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word |= other;
        }
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(at, &word)| {
            (0..64)
                .filter(move |bit| word & (1 << bit) != 0)
                .map(move |bit| at * 64 + bit)
        })
    }
}
