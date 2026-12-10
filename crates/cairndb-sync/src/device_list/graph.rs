//! The rules of the device list over its graph of entries: authorisation (`spec/sync.md` 6.3)
//! and the state of a set (6.4, 6.5). This part sees entries only as the facts the rules read
//! ([`Node`]): their signatures, keys and grants were checked before (see `list.rs`), so the
//! test vectors, whose signatures are placeholders, run it directly.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::state::{Cutoff, Epoch, State};

/// The most parents an entry may name.
const MAX_PARENTS: usize = 256;

/// An entry as the rules read it.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) hash: Hash,
    pub(crate) number: u64,
    pub(crate) parents: Vec<Hash>,
    pub(crate) signer: Signer,
    pub(crate) action: Action,
}

/// Who signed an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signer {
    Identity,
    Device(Fingerprint),
}

/// What an entry does. `create` starts epoch 1.
#[derive(Clone, Debug)]
pub(crate) enum Action {
    Create {
        device: Fingerprint,
        ids: Vec<DeviceId>,
    },
    AddDevice {
        device: Fingerprint,
        ids: Vec<DeviceId>,
    },
    RemoveDevice {
        device: Fingerprint,
        cutoffs: BTreeMap<DeviceId, LastBatch>,
        epoch: Option<u32>,
    },
    Rotate {
        epoch: u32,
    },
    Reset {
        keep: BTreeSet<Fingerprint>,
        cutoffs: BTreeMap<DeviceId, LastBatch>,
        epoch: u32,
    },
}

/// Why an entry is not authorised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// It breaks a rule of 6.3.
    InvalidEntry,
    /// Its signer is a device that is not current in the state of its ancestors.
    DeviceRemoved,
}

/// The authorised entries, each with its ancestors, and the state of all of them.
#[derive(Debug, Default)]
pub(crate) struct Graph {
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

impl Graph {
    /// Whether the entry with this hash is held.
    pub(crate) fn contains(&self, hash: &Hash) -> bool {
        self.index.contains_key(hash)
    }

    /// The state of every entry held, as of the last [`Graph::refresh`].
    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// Computes the state of every entry held again, once after a run of inserts.
    pub(crate) fn refresh(&mut self) {
        self.state = self.compute(&self.all);
    }

    /// Whether a `create` or `addDevice` among the ancestors of an entry with these parents
    /// (all held) adds `device`: whether the entry's signer could have keys there (6.2 step 3).
    pub(crate) fn known_before(&self, parents: &[Hash], device: &Fingerprint) -> bool {
        let mut ancestors = Bits::default();
        for parent in parents {
            let at = self.index[parent];
            ancestors.insert(at);
            ancestors.union_with(&self.held[at].ancestors);
        }
        ancestors.iter().any(|i| {
            matches!(&self.held[i].node.action,
                Action::Create { device: d, .. } | Action::AddDevice { device: d, .. } if d == device)
        })
    }

    /// Adds `node` if it is authorised in the state of its ancestors (6.3). The state of
    /// everything held is computed again by [`Graph::refresh`]. Every parent must be held. `identity_grant_passes` says whether its identity
    /// grant passed the checks of 6.3, for an entry that starts an epoch.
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

        // 2. Void by a reset that did not see the entry, knows its signer and does not keep
        // it, unless a reset that saw both keeps it.
        let mut void = BTreeSet::new();
        for &n in &nodes {
            let Signer::Device(signer) = node(n).signer else {
                continue;
            };
            let voided = resets.iter().any(|&z| {
                !saw(n, z)
                    && self.held[z].known_before.contains(&signer)
                    && !keeps(z, &signer)
                    && !resets.iter().any(|&later| {
                        self.held[later].ancestors.contains(z)
                            && saw(n, later)
                            && keeps(later, &signer)
                    })
            });
            if voided {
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

        // 4. Cascade: a device whose every add that is not void was signed by a removed device
        // unseen by its removals is removed with them.
        let mut adds: BTreeMap<Fingerprint, Vec<usize>> = BTreeMap::new();
        for &n in nodes.iter().filter(|n| !void.contains(n)) {
            if let Action::Create { device, .. } | Action::AddDevice { device, .. } = node(n).action
            {
                adds.entry(device).or_default().push(n);
            }
        }
        loop {
            let mut gained = Vec::new();
            for (device, its) in &adds {
                if points.contains_key(device) {
                    continue;
                }
                let unseen_by_removal = |n: usize| match (&node(n).action, node(n).signer) {
                    (Action::AddDevice { .. }, Signer::Device(signer)) => points
                        .get(&signer)
                        .is_some_and(|ps| !ps.iter().any(|&p| saw(n, p))),
                    _ => false,
                };
                if its.iter().all(|&n| unseen_by_removal(n)) {
                    let inherited: BTreeSet<usize> = its
                        .iter()
                        .filter_map(|&n| match node(n).signer {
                            Signer::Device(signer) => points.get(&signer),
                            Signer::Identity => None,
                        })
                        .flatten()
                        .copied()
                        .collect();
                    gained.push((*device, inherited));
                }
            }
            if gained.is_empty() {
                break;
            }
            points.extend(gained);
        }

        // 5. Removed devices.
        let removed: BTreeSet<Fingerprint> = points.keys().copied().collect();

        // 6. Void by a removal: a removed device's entries, but its removals, that none of its
        // removal points saw.
        for &n in &nodes {
            if let Signer::Device(signer) = node(n).signer
                && !matches!(node(n).action, Action::RemoveDevice { .. })
                && let Some(ps) = points.get(&signer)
                && !ps.iter().any(|&p| saw(n, p))
            {
                void.insert(n);
            }
        }
        let live = |n: &usize| !void.contains(n);

        // 7. Current devices and their device ids.
        let mut ever_added = BTreeSet::new();
        let mut known_ids: BTreeMap<Fingerprint, BTreeSet<DeviceId>> = BTreeMap::new();
        let mut added = BTreeSet::new();
        for &n in &nodes {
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
            Signer::Device(signer) => points
                .get(&signer)
                .is_none_or(|ps| ps.iter().any(|&q| saw(p, q))),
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
        let mut heads: Vec<Hash> = nodes
            .iter()
            .filter(|&&n| !has_child.contains(n))
            .map(|&n| node(n).hash)
            .collect();
        heads.sort_unstable();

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
