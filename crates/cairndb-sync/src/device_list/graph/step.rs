//! Moving a state on by one entry, and taking that back (`spec/sync.md` 6.4, 6.5).
//!
//! A state can be moved on by an entry `e`, not a reset, whose ancestors are all in its set,
//! in two cases where each step of 6.4 changes only through `e`:
//!
//! - `e` saw every entry of the set (the list grows at its end). No reset saw `e`, and `e` saw
//!   every reset, so it is void by a reset (step 2) exactly when some reset knows its signer and
//!   does not keep it, and no reset that saw that one keeps it (`doomed`). Its signer is
//!   current, so it has an add that stands among `e`'s ancestors and no removal point: `e`
//!   stands (step 4). An `addDevice` adds a device that is neither current nor removed, so no
//!   entry of that device stands or is a removal point yet, and it becomes current. A
//!   `removeDevice` that is not void is the first and only removal point of a current device,
//!   and saw every entry of that device: they all still stand. It stands, so it is trusted,
//!   and its cut-off is the device's. Nothing else changes: standing never depends on entries
//!   that did not see it but through removal points, and `e` is the only new one.
//! - `e` is neither a removal nor a reset, and saw every removal and reset of the set (the other
//!   entries it did not see are adds and rotations, on other branches). Then every removal
//!   point and reset is among `e`'s ancestors, so whether an entry of `e`'s ancestors stands is
//!   the same in the set as in `e`'s own state, and `e` stands as its signer is current there.
//!   No removal point changes, so neither do the cut-offs, trusted points or untrusted ones.
//!   It may add a device that an entry it did not see added too (then the device is current
//!   either way; it is not done if that device is removed), and its epoch may tie with or be
//!   below others.
//!
//! In both cases an epoch entry that is not void saw every removal point, so it is safe (6.5).

use std::collections::BTreeSet;

use super::{Action, Graph, Signer, restates};
use crate::device_list::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use crate::device_list::state::{Cutoff, Epoch, State};

/// What moving a state on by one entry changed, to take it back.
#[derive(Debug)]
pub(super) struct Undo {
    /// The entry.
    pub(super) at: usize,
    highest_epoch: u32,
    top_epoch: u32,
    epoch: Option<Epoch>,
    needs_rotation: bool,
    needs_reset: bool,
    heads_removed: Vec<Hash>,
    void: bool,
    add: Option<AddUndo>,
    removal: Option<RemovalUndo>,
}

#[derive(Debug)]
struct AddUndo {
    device: Fingerprint,
    newly_known: bool,
    new_ids: Vec<DeviceId>,
    newly_current: bool,
    /// Whether the device's ids were set, and what they were before.
    ids_set: bool,
    ids_before: Option<Vec<DeviceId>>,
    /// The device signer, whether it was newly among the device's adders, and the device among
    /// the signer's adds.
    by: Option<(Fingerprint, bool, bool)>,
}

#[derive(Debug)]
struct RemovalUndo {
    device: Fingerprint,
    ids: Option<Vec<DeviceId>>,
    cutoffs: Vec<DeviceId>,
    added_by_removed: bool,
    /// The removed devices whose `added_by_removed` the device left.
    left: Vec<Fingerprint>,
}

impl Graph {
    /// Moves `state` on by the entry at `at`, whose ancestors are all in the state's set and
    /// which is not, and returns what to take back. Returns `None`, leaving the state as it was,
    /// when that cannot be done by this one entry (see the module's notes): then the state is
    /// computed in full.
    pub(super) fn step(&self, state: &mut State, at: usize) -> Option<Undo> {
        let held = &self.held[at];
        let node = &held.node;
        let saw_all = held.seen == state.size + 1;
        let restating = restates(&node.action);
        if matches!(node.action, Action::Reset { .. })
            || (!saw_all && (restating || held.removals_seen != state.removals))
        {
            return None;
        }
        let signer = match node.signer {
            Signer::Device(device) => Some(device),
            Signer::Identity => None,
        };
        let void = signer.is_some_and(|device| state.doomed.contains(&device));
        match &node.action {
            Action::Create { device, .. } | Action::AddDevice { device, .. }
                if state.removed.contains(device) =>
            {
                return None;
            }
            Action::RemoveDevice { device, .. } if !void => {
                let ids = state.known_ids.get(device).into_iter().flatten();
                if ids.into_iter().any(|id| state.cutoffs.contains_key(id)) {
                    // A removed device has one of its ids (only a `create` can list an id that
                    // is not derived from a device's keys): which cut-off shows then depends on
                    // the devices' order.
                    return None;
                }
            }
            _ => {}
        }

        let mut undo = Undo {
            at,
            highest_epoch: state.highest_epoch,
            top_epoch: state.top_epoch,
            epoch: state.epoch,
            needs_rotation: state.needs_rotation,
            needs_reset: state.needs_reset,
            heads_removed: Vec::new(),
            void,
            add: None,
            removal: None,
        };
        state.size += 1;
        state.removals += usize::from(restating);
        state.members.insert(at);
        let epoch = node.action.epoch();
        state.highest_epoch = state.highest_epoch.max(epoch.unwrap_or(0));
        for parent in &node.parents {
            if state.heads.remove(parent) {
                undo.heads_removed.push(*parent);
            }
        }
        state.heads.insert(node.hash);
        if void {
            state.void.insert(node.hash);
        }
        match &node.action {
            Action::Create { device, ids } | Action::AddDevice { device, ids } => {
                undo.add = Some(add(state, device, ids, signer, void));
            }
            Action::RemoveDevice {
                device, cutoffs, ..
            } if !void => {
                undo.removal = Some(remove(state, device, cutoffs));
            }
            _ => {}
        }
        if !void {
            if let Some(epoch) = epoch {
                // Safe (it saw every removal point): current if its epoch is the highest, and,
                // on a tie, if its hash is the lowest.
                let first = epoch > state.top_epoch
                    || (epoch == state.top_epoch
                        && state.epoch.is_none_or(|current| node.hash < current.entry));
                if first {
                    state.epoch = Some(Epoch {
                        number: epoch,
                        entry: node.hash,
                    });
                }
                state.top_epoch = state.top_epoch.max(epoch);
            } else if matches!(node.action, Action::RemoveDevice { .. }) {
                // A device leaving by itself: a removal point no epoch entry saw.
                state.epoch = None;
            }
        }
        state.needs_rotation = state.epoch.is_none() && state.top_epoch > 0;
        state.needs_reset = state.current.is_empty();
        Some(undo)
    }

    /// Takes back the last step of `state`.
    pub(super) fn unstep(&self, state: &mut State, undo: Undo) {
        let node = &self.held[undo.at].node;
        if let Some(removal) = undo.removal {
            unremove(state, removal);
        }
        if let Some(add) = undo.add {
            unadd(state, add);
        }
        if undo.void {
            state.void.remove(&node.hash);
        }
        state.heads.remove(&node.hash);
        state.heads.extend(undo.heads_removed);
        state.size -= 1;
        state.removals -= usize::from(restates(&node.action));
        state.members.remove(undo.at);
        state.highest_epoch = undo.highest_epoch;
        state.top_epoch = undo.top_epoch;
        state.epoch = undo.epoch;
        state.needs_rotation = undo.needs_rotation;
        state.needs_reset = undo.needs_reset;
    }
}

fn add(
    state: &mut State,
    device: &Fingerprint,
    ids: &[DeviceId],
    signer: Option<Fingerprint>,
    void: bool,
) -> AddUndo {
    let newly_known = state.ever_added.insert(*device);
    let known = state.known_ids.entry(*device).or_default();
    let new_ids = ids.iter().copied().filter(|id| known.insert(*id)).collect();
    let mut undo = AddUndo {
        device: *device,
        newly_known,
        new_ids,
        newly_current: false,
        ids_set: false,
        ids_before: None,
        by: None,
    };
    if !void {
        undo.newly_current = state.current.insert(*device);
    }
    // A current device's ids are all those known of it.
    if state.current.contains(device) {
        let ids = known.iter().copied().collect();
        undo.ids_set = true;
        undo.ids_before = state.ids.insert(*device, ids);
    }
    if !void && let Some(signer) = signer {
        let by = state
            .added_live_by
            .entry(signer)
            .or_default()
            .insert(*device);
        let adder = state.adders.entry(*device).or_default().insert(signer);
        undo.by = Some((signer, by, adder));
    }
    undo
}

fn unadd(state: &mut State, undo: AddUndo) {
    let device = undo.device;
    if let Some((signer, by, adder)) = undo.by {
        if by {
            remove_from(&mut state.added_live_by, &signer, &device);
        }
        if adder {
            remove_from(&mut state.adders, &device, &signer);
        }
    }
    if undo.ids_set {
        match undo.ids_before {
            Some(ids) => state.ids.insert(device, ids),
            None => state.ids.remove(&device),
        };
    }
    if undo.newly_current {
        state.current.remove(&device);
    }
    if undo.newly_known {
        state.ever_added.remove(&device);
        state.known_ids.remove(&device);
    } else if let Some(known) = state.known_ids.get_mut(&device) {
        for id in &undo.new_ids {
            known.remove(id);
        }
    }
}

/// A removal that is not void, of a device that is current and has no cut-off yet.
fn remove(
    state: &mut State,
    device: &Fingerprint,
    named: &std::collections::BTreeMap<DeviceId, LastBatch>,
) -> RemovalUndo {
    let cutoffs: Vec<DeviceId> = state
        .known_ids
        .get(device)
        .into_iter()
        .flatten()
        .copied()
        .collect();
    state.current.remove(device);
    let ids = state.ids.remove(device);
    state.removed.insert(*device);
    for id in &cutoffs {
        let named = named.get(id).copied();
        let cutoff = Cutoff {
            number: named.map_or(0, |batch| batch.number),
            hashes: named.and_then(|batch| batch.hash).into_iter().collect(),
        };
        state.cutoffs.insert(*id, cutoff);
    }
    let mut added_by_removed = false;
    if let Some(added) = state.added_live_by.get(device) {
        let still: BTreeSet<Fingerprint> = added.intersection(&state.current).copied().collect();
        if !still.is_empty() {
            state.added_by_removed.insert(*device, still);
            added_by_removed = true;
        }
    }
    let mut left = Vec::new();
    for adder in state.adders.get(device).into_iter().flatten() {
        if let Some(added) = state.added_by_removed.get_mut(adder)
            && added.remove(device)
        {
            left.push(*adder);
            if added.is_empty() {
                state.added_by_removed.remove(adder);
            }
        }
    }
    RemovalUndo {
        device: *device,
        ids,
        cutoffs,
        added_by_removed,
        left,
    }
}

fn unremove(state: &mut State, undo: RemovalUndo) {
    let device = undo.device;
    for adder in undo.left {
        state
            .added_by_removed
            .entry(adder)
            .or_default()
            .insert(device);
    }
    if undo.added_by_removed {
        state.added_by_removed.remove(&device);
    }
    for id in &undo.cutoffs {
        state.cutoffs.remove(id);
    }
    state.removed.remove(&device);
    if let Some(ids) = undo.ids {
        state.ids.insert(device, ids);
    }
    state.current.insert(device);
}

/// Removes `item` from the set under `key`, and the key once its set is empty.
fn remove_from(
    map: &mut std::collections::BTreeMap<Fingerprint, BTreeSet<Fingerprint>>,
    key: &Fingerprint,
    item: &Fingerprint,
) {
    if let Some(set) = map.get_mut(key) {
        set.remove(item);
        if set.is_empty() {
            map.remove(key);
        }
    }
}
