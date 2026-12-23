//! The rules of the device list over its graph of entries: authorisation (`spec/sync.md` 6.3)
//! and the state of a set (6.4, 6.5). This part sees entries only as the facts the rules read
//! ([`Node`]): their signatures, keys and grants were checked before (see `list.rs`), so the
//! test vectors, whose signatures are placeholders, run it directly.
//!
//! **Cost.** Every entry is authorised in the state of its ancestors. The graph keeps the state
//! of everything held and a few states of recent branches, each with the changes its last
//! entries made and a bit per held entry saying which entries it has. It brings one of them to
//! the state an entry needs by taking back its last entries that the entry did not see and
//! adding, one at a time, those the entry saw that it lacks (`step.rs` says when one entry can
//! be added that way); then the entry moves it on, and the state of everything held takes the
//! entry too. A list that grows at its end, a few branches given in turn, and forks that merge
//! again cost about the same for every entry, however long the list. When no kept state can be
//! brought there, the state is computed in full (`full.rs`), in time about linear in the
//! entry's ancestors: for a reset; a removal on a fork, or an entry that did not see one; a
//! branch from far back; more branches given in turn than states are kept. A list made of such
//! entries costs time that grows with the square of its length (for 10,000 entries each on a
//! random old entry, 11 to 23 s in a release build on the machine this was written on; see
//! `scale.rs`). No set of ancestors is kept
//! per entry: whether one entry saw another is found by walking back through parents, no lower
//! than the earlier entry's number.

mod full;
mod step;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::mem;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::state::{Members, State};
use step::Undo;

/// The most parents an entry may name.
const MAX_PARENTS: usize = 256;

/// The most states of recent branches kept, besides the state of everything held.
const KEPT_STATES: usize = 8;

/// The most entries of a kept state that can be taken back.
const LOG_LENGTH: usize = 16;

/// The most entries one walk looks at to bring a kept state to the one an entry needs, before
/// it is computed in full instead.
const REACH_LIMIT: usize = 4096;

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

impl Action {
    /// The epoch the entry starts, if any.
    fn epoch(&self) -> Option<u32> {
        match self {
            Self::Create { .. } => Some(1),
            Self::AddDevice { .. } => None,
            Self::RemoveDevice { epoch, .. } => *epoch,
            Self::Rotate { epoch } | Self::Reset { epoch, .. } => Some(*epoch),
        }
    }

    /// The device a `create` or `addDevice` adds.
    pub(crate) fn added(&self) -> Option<&Fingerprint> {
        match self {
            Self::Create { device, .. } | Self::AddDevice { device, .. } => Some(device),
            _ => None,
        }
    }

    /// Whether this is a `reset` that keeps `device`.
    pub(crate) fn keeps(&self, device: &Fingerprint) -> bool {
        matches!(self, Self::Reset { keep, .. } if keep.contains(device))
    }
}

/// Whether an entry removes devices: a `removeDevice` or a `reset`.
fn restates(action: &Action) -> bool {
    matches!(action, Action::RemoveDevice { .. } | Action::Reset { .. })
}

/// Why an entry is not authorised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// It breaks a rule of 6.3.
    InvalidEntry,
    /// Its signer is a device that is not current in the state of its ancestors.
    DeviceRemoved,
}

/// The authorised entries, and the states kept of some sets of them.
#[derive(Debug, Default)]
pub(crate) struct Graph {
    /// In the order they were held: an entry's parents always come before it.
    held: Vec<Held>,
    index: HashMap<Hash, usize>,
    heads: BTreeSet<usize>,
    has_create: bool,
    /// The state of everything held, once computed or moved on, and the changes its last
    /// entries made. The log is empty while the state is not known.
    all: OnceLock<State>,
    all_log: VecDeque<Undo>,
    /// States of recent branches, most recent first.
    kept: Vec<Kept>,
    marks: Marks,
    other_marks: Marks,
    /// For entries [`Graph::may_grant`] asked about, the current devices and the highest epoch
    /// of the state of the entry and its ancestors: a held entry's ancestors never change, so
    /// neither does that state.
    at_entry: Mutex<HashMap<usize, Arc<AtEntry>>>,
}

/// What [`Graph::may_grant`] reads of the state of an entry and its ancestors.
#[derive(Debug)]
struct AtEntry {
    current: BTreeSet<Fingerprint>,
    highest_epoch: u32,
}

#[derive(Debug)]
struct Held {
    node: Node,
    parents: Vec<usize>,
    /// How many entries it saw: itself and its ancestors.
    seen: usize,
    /// How many removals and resets it saw.
    removals_seen: usize,
}

/// A state, and the changes its last entries made, to take them back.
#[derive(Debug)]
struct Kept {
    state: State,
    log: VecDeque<Undo>,
}

/// The state of an entry's ancestors, taken out of the graph while the entry is checked, and
/// where it came from. [`Graph::insert_after`] or [`Graph::put_back`] gives it back.
#[derive(Debug)]
pub(crate) struct Before {
    kept: Kept,
    from: Source,
}

#[derive(Debug)]
enum Source {
    /// The state of everything held, with these entries taken back, last first.
    All(Vec<usize>),
    /// A kept state, or one computed in full.
    Kept,
}

/// What [`Graph::reach`] did with a state.
enum Reach {
    /// It is the state asked for; these entries were taken back, last first.
    Reached(Vec<usize>),
    /// It could not be brought there, and is as it was.
    Unchanged,
    /// It could not be brought there, nor back.
    Lost,
}

impl Before {
    /// The state of the entry's ancestors.
    pub(crate) fn state(&self) -> &State {
        &self.kept.state
    }
}

impl Graph {
    /// Whether the entry with this hash is held.
    pub(crate) fn contains(&self, hash: &Hash) -> bool {
        self.index.contains_key(hash)
    }

    /// The state of every entry held.
    pub(crate) fn state(&self) -> &State {
        self.all.get_or_init(|| self.compute(&self.everything()))
    }

    /// Whether `maker`, a device, may grant `recipient` the key of `epoch`
    /// (`spec/encryption.md` section 8.3 step 4): it was current at an entry held that starts
    /// the epoch; or at an entry that added `recipient`, for an epoch that entry's state had
    /// started; or, when `missing` (the recipient lacks the epoch's key, so the grant may answer
    /// its `missing`), it is current now. `None` when the entry the check needs is not held (no
    /// entry that starts the epoch, or none that adds the recipient): the grant waits for it.
    pub(crate) fn may_grant(
        &self,
        maker: &Fingerprint,
        recipient: &Fingerprint,
        epoch: u32,
        missing: bool,
    ) -> Option<bool> {
        let at = |i: usize| self.at_entry(i);
        let starts: Vec<usize> = (0..self.held.len())
            .filter(|&i| self.held[i].node.action.epoch() == Some(epoch))
            .collect();
        if starts.is_empty() {
            return None;
        }
        // A maker no held entry added was never current: answered without computing a state
        // (grant headers are not signed, so a relay can name any maker).
        if !(0..self.held.len()).any(|i| self.held[i].node.action.added() == Some(maker)) {
            return Some(false);
        }
        if (missing && self.state().is_current(maker))
            || starts.iter().any(|&i| at(i).current.contains(maker))
        {
            return Some(true);
        }
        let adds: Vec<usize> = (0..self.held.len())
            .filter(|&i| self.held[i].node.action.added() == Some(recipient))
            .collect();
        if adds.is_empty() {
            // The entry the check needs is not held yet: the grant waits (8.3 step 4).
            return None;
        }
        Some(adds.into_iter().any(|i| {
            let state = at(i);
            epoch <= state.highest_epoch && state.current.contains(maker)
        }))
    }

    /// The current devices and highest epoch of the state of the entry at `i` and its
    /// ancestors, computed once.
    fn at_entry(&self, i: usize) -> Arc<AtEntry> {
        let mut cache = self.at_entry.lock().unwrap_or_else(PoisonError::into_inner);
        let at = cache.entry(i).or_insert_with(|| {
            let state = self.compute(&self.closure(&[i]));
            Arc::new(AtEntry {
                current: state.current,
                highest_epoch: state.highest_epoch,
            })
        });
        Arc::clone(at)
    }

    /// Whether a held entry starts `epoch`.
    pub(crate) fn starts_epoch(&self, epoch: u32) -> bool {
        self.held
            .iter()
            .any(|held| held.node.action.epoch() == Some(epoch))
    }

    /// The state of every entry held, computed in full, for the tests to compare with the state
    /// moved on entry by entry.
    #[cfg(test)]
    pub(crate) fn computed(&self) -> State {
        self.compute(&self.everything())
    }

    /// The state of the entries at `parents`, all held, and their ancestors, computed in full.
    #[cfg(test)]
    pub(crate) fn computed_before(&self, parents: &[Hash]) -> State {
        self.compute(&self.closure(&self.key(parents)))
    }

    /// Adds `node`, whose parents are all held, if it is authorised in the state of its
    /// ancestors (6.3). `identity_grant_passes` says whether its identity grant passed the
    /// checks of 6.3, for an entry that starts an epoch.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn insert(
        &mut self,
        node: Node,
        identity_grant_passes: bool,
    ) -> Result<(), Refusal> {
        let before = self.before(&node.parents);
        self.insert_after(before, node, identity_grant_passes)
    }

    /// Takes out the state of the ancestors of an entry with these parents, all held: the state
    /// it is checked and authorised in. Give it to [`Graph::insert_after`], or back with
    /// [`Graph::put_back`].
    pub(crate) fn before(&mut self, parents: &[Hash]) -> Before {
        let key = self.key(parents);
        if key.iter().eq(self.heads.iter()) {
            let state = self
                .all
                .take()
                .unwrap_or_else(|| self.compute(&self.everything()));
            let log = mem::take(&mut self.all_log);
            return Before {
                kept: Kept { state, log },
                from: Source::All(Vec::new()),
            };
        }
        let hashes: BTreeSet<Hash> = parents.iter().copied().collect();
        if let Some(at) = self.kept.iter().position(|k| k.state.heads == hashes) {
            return Before {
                kept: self.kept.remove(at),
                from: Source::Kept,
            };
        }
        if let Some(state) = self.all.take() {
            let log = mem::take(&mut self.all_log);
            let mut all = Kept { state, log };
            match self.reach(&mut all, &key) {
                Reach::Reached(back) => {
                    return Before {
                        kept: all,
                        from: Source::All(back),
                    };
                }
                Reach::Unchanged => {
                    self.all = OnceLock::from(all.state);
                    self.all_log = all.log;
                }
                Reach::Lost => {}
            }
        }
        let mut at = 0;
        while at < self.kept.len() {
            let mut kept = self.kept.remove(at);
            match self.reach(&mut kept, &key) {
                Reach::Reached(_) => {
                    return Before {
                        kept,
                        from: Source::Kept,
                    };
                }
                Reach::Unchanged => {
                    self.kept.insert(at, kept);
                    at += 1;
                }
                Reach::Lost => {}
            }
        }
        let state = self.compute(&self.closure(&key));
        Before {
            kept: Kept {
                state,
                log: VecDeque::new(),
            },
            from: Source::Kept,
        }
    }

    /// Gives back a state [`Graph::before`] took out, for an entry that was not kept.
    pub(crate) fn put_back(&mut self, before: Before) {
        let Before { mut kept, from } = before;
        match from {
            Source::All(back) => {
                if self.redo(&mut kept, &back) {
                    self.all = OnceLock::from(kept.state);
                    self.all_log = kept.log;
                }
            }
            Source::Kept => self.keep(kept),
        }
    }

    /// Adds `node` if it is authorised in `before`, the state of its ancestors that
    /// [`Graph::before`] took out for its parents (6.3). `identity_grant_passes` says whether its
    /// identity grant passed the checks of 6.3, for an entry that starts an epoch.
    pub(crate) fn insert_after(
        &mut self,
        before: Before,
        node: Node,
        identity_grant_passes: bool,
    ) -> Result<(), Refusal> {
        let parents: Vec<usize> = node
            .parents
            .iter()
            .map(|parent| self.index[parent])
            .collect();
        let checked = self
            .check_parents(&node, &parents, before.state())
            .and_then(|()| self.authorise(&node, before.state(), identity_grant_passes));
        if let Err(refusal) = checked {
            self.put_back(before);
            return Err(refusal);
        }

        let at = self.held.len();
        self.has_create |= matches!(node.action, Action::Create { .. });
        self.index.insert(node.hash, at);
        for parent in &parents {
            self.heads.remove(parent);
        }
        self.heads.insert(at);
        let Before { mut kept, from } = before;
        self.held.push(Held {
            seen: kept.state.size + 1,
            removals_seen: kept.state.removals + usize::from(restates(&node.action)),
            node,
            parents,
        });
        if let Some(undo) = self.step(&mut kept.state, at) {
            log(&mut kept.log, undo);
        } else {
            kept = Kept {
                state: self.compute(&self.closure(&[at])),
                log: VecDeque::new(),
            };
        }
        match from {
            Source::All(back) => {
                if self.redo(&mut kept, &back) {
                    self.all = OnceLock::from(kept.state);
                    self.all_log = kept.log;
                }
            }
            Source::Kept => {
                self.keep(kept);
                if let Some(mut all) = self.all.take() {
                    if let Some(undo) = self.step(&mut all, at) {
                        self.all = OnceLock::from(all);
                        log(&mut self.all_log, undo);
                    } else {
                        self.all_log.clear();
                    }
                }
            }
        }
        Ok(())
    }

    /// Adds again, in their order, entries taken back from a state (last first), which saw none
    /// of the entries added since. Returns whether it could: if not, the state is dropped.
    fn redo(&self, kept: &mut Kept, back: &[usize]) -> bool {
        for &at in back.iter().rev() {
            match self.step(&mut kept.state, at) {
                Some(undo) => log(&mut kept.log, undo),
                None => return false,
            }
        }
        true
    }

    /// Brings `kept` to the state of the entries at `parents` and their ancestors: takes back
    /// its last entries that the parents did not see, then adds the entries they saw that it
    /// lacks.
    fn reach(&mut self, kept: &mut Kept, parents: &[usize]) -> Reach {
        let mut back = Vec::new();
        let mut within = true;
        while let Some(last) = kept.log.back() {
            let at = last.at;
            let floor = self.held[at].node.number;
            within = self
                .marks
                .see_within(&self.held, parents, floor, REACH_LIMIT);
            if !within || self.marks.has(at) {
                break;
            }
            let undo = kept.log.pop_back().expect("there is a last entry");
            self.unstep(&mut kept.state, undo);
            back.push(at);
        }
        let lacking = if within {
            self.lacking(&kept.state, parents)
        } else {
            None
        };
        if let Some(lacking) = lacking {
            let mut added = 0;
            for &at in &lacking {
                let Some(undo) = self.step(&mut kept.state, at) else {
                    break;
                };
                kept.log.push_back(undo);
                added += 1;
            }
            if added == lacking.len() {
                while kept.log.len() > LOG_LENGTH {
                    kept.log.pop_front();
                }
                return Reach::Reached(back);
            }
            for _ in 0..added {
                let undo = kept.log.pop_back().expect("added above");
                self.unstep(&mut kept.state, undo);
            }
        }
        if self.redo(kept, &back) {
            Reach::Unchanged
        } else {
            Reach::Lost
        }
    }

    /// The entries that the entries at `parents` saw and `state`'s set lacks, in the order
    /// held, if every entry of that set is among those they saw and there are not too many.
    ///
    /// A set's entries include their ancestors, so walking back from the parents without
    /// entering the set finds every entry it lacks. The set's heads must then be among the
    /// entries the parents saw: those of the set the walk reached, and their ancestors.
    fn lacking(&mut self, state: &State, parents: &[usize]) -> Option<Vec<usize>> {
        if !self
            .marks
            .see_outside(&self.held, parents, &state.members, REACH_LIMIT)
        {
            return None;
        }
        let mut lacking = self.marks.visited.clone();
        lacking.sort_unstable();
        // The entries of the set the walk reached.
        let mut reached: Vec<usize> = parents
            .iter()
            .chain(lacking.iter().flat_map(|&i| &self.held[i].parents))
            .copied()
            .filter(|&i| state.members.contains(i))
            .collect();
        reached.sort_unstable();
        reached.dedup();
        let heads: Vec<usize> = state
            .heads
            .iter()
            .map(|h| self.index[h])
            .filter(|h| reached.binary_search(h).is_err())
            .collect();
        if let Some(floor) = heads.iter().map(|&h| self.held[h].node.number).min() {
            let within = self
                .other_marks
                .see_within(&self.held, &reached, floor, REACH_LIMIT);
            if !within || heads.iter().any(|&h| !self.other_marks.has(h)) {
                return None;
            }
        }
        Some(lacking)
    }

    /// The parents' indexes, sorted.
    fn key(&self, parents: &[Hash]) -> Vec<usize> {
        let mut key: Vec<usize> = parents.iter().map(|parent| self.index[parent]).collect();
        key.sort_unstable();
        key.dedup();
        key
    }

    /// Keeps a state, most recent first. When there are too many, one chosen at random (from
    /// the newest entry's hash, so the same entries give the same choice) is dropped: dropping
    /// the oldest would drop each state just before it is needed when more branches than that
    /// are given in turn.
    fn keep(&mut self, kept: Kept) {
        if self.kept.len() == KEPT_STATES {
            let newest = self.held.last().map_or([0; 32], |held| held.node.hash);
            let pick = usize::from(newest[0]) % KEPT_STATES;
            self.kept.remove(pick);
        }
        self.kept.insert(0, kept);
    }

    /// The rules of 6.3 on parents and number, in `before`, the state of the entry's ancestors.
    fn check_parents(&self, node: &Node, parents: &[usize], before: &State) -> Result<(), Refusal> {
        let invalid = Err(Refusal::InvalidEntry);
        let mut distinct = parents.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() != parents.len() || parents.len() > MAX_PARENTS {
            return invalid;
        }
        // Parents are heads of the set the signer held, so none is an ancestor of another
        // (6.1): they are exactly the heads of the set of their ancestors.
        if before.heads.len() != parents.len()
            || !node.parents.iter().all(|p| before.heads.contains(p))
        {
            return invalid;
        }
        let highest_parent = parents.iter().map(|&p| self.held[p].node.number).max();
        if Some(node.number) != highest_parent.unwrap_or(0).checked_add(1) {
            return invalid;
        }
        Ok(())
    }

    /// Section 6.3, but for the rules on parents and number ([`Graph::check_parents`]): whether
    /// `node` is authorised in `state`, the state of its ancestors.
    fn authorise(
        &self,
        node: &Node,
        state: &State,
        identity_grant_passes: bool,
    ) -> Result<(), Refusal> {
        let invalid = Err(Refusal::InvalidEntry);
        let epoch = if let Action::Create { .. } = node.action {
            // The one `create` of the database, by the identity, first in its list.
            if !node.parents.is_empty() || node.signer != Signer::Identity || self.has_create {
                return invalid;
            }
            Some(1)
        } else {
            if node.parents.is_empty() {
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
                    // A removed device never comes back under the same keys.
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
                        || !keep.is_subset(&state.current)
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
}

/// Adds a step to a log, forgetting the oldest beyond its length.
fn log(log: &mut VecDeque<Undo>, undo: Undo) {
    log.push_back(undo);
    if log.len() > LOG_LENGTH {
        log.pop_front();
    }
}

/// Whether `cutoffs` names exactly the device ids `ids`.
fn names_exactly(
    cutoffs: &BTreeMap<DeviceId, LastBatch>,
    ids: Option<&BTreeSet<DeviceId>>,
) -> bool {
    cutoffs.keys().eq(ids.into_iter().flatten())
}

/// The entries some entries saw, found by walking back through parents. Starting a new walk
/// clears the marks of the last one at no cost.
#[derive(Debug, Default)]
struct Marks {
    walk: u32,
    marked: Vec<u32>,
    stack: Vec<usize>,
    /// The entries marked by the last walk.
    visited: Vec<usize>,
}

impl Marks {
    /// Marks the entries at `from` and their ancestors whose number is at least `floor`, and no
    /// others. An entry's ancestors all have lower numbers, so the walk stops at `floor`.
    fn see(&mut self, held: &[Held], from: &[usize], floor: u64) {
        self.see_within(held, from, floor, usize::MAX);
    }

    /// As [`Marks::see`], but stops once more than `limit` entries are marked, and then
    /// returns false.
    fn see_within(&mut self, held: &[Held], from: &[usize], floor: u64, limit: usize) -> bool {
        self.start(held);
        for &i in from {
            self.visit(held, i, floor);
        }
        while let Some(i) = self.stack.pop() {
            if self.visited.len() > limit {
                self.stack.clear();
                return false;
            }
            for &parent in &held[i].parents {
                self.visit(held, parent, floor);
            }
        }
        self.visited.len() <= limit
    }

    /// Clears the marks of the last walk.
    fn start(&mut self, held: &[Held]) {
        self.marked.resize(held.len(), 0);
        self.walk = self.walk.wrapping_add(1);
        if self.walk == 0 {
            self.marked.fill(0);
            self.walk = 1;
        }
        self.visited.clear();
    }

    /// Marks the entries at `from` and their ancestors that are not in `members`, reaching
    /// them only through entries that are not, as [`Marks::see_within`] does.
    fn see_outside(
        &mut self,
        held: &[Held],
        from: &[usize],
        members: &Members,
        limit: usize,
    ) -> bool {
        self.start(held);
        for &i in from {
            if !members.contains(i) {
                self.visit(held, i, 0);
            }
        }
        while let Some(i) = self.stack.pop() {
            if self.visited.len() > limit {
                self.stack.clear();
                return false;
            }
            for &parent in &held[i].parents {
                if !members.contains(parent) {
                    self.visit(held, parent, 0);
                }
            }
        }
        self.visited.len() <= limit
    }

    fn visit(&mut self, held: &[Held], i: usize, floor: u64) {
        if held[i].node.number >= floor && self.marked[i] != self.walk {
            self.marked[i] = self.walk;
            self.stack.push(i);
            self.visited.push(i);
        }
    }

    fn has(&self, i: usize) -> bool {
        self.marked.get(i) == Some(&self.walk)
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{Action, Graph, Node, Refusal, Signer};
    use crate::device_list::entry::{Fingerprint, Hash, LastBatch};

    fn node(n: u8, parent: Option<u8>, signer: Signer, action: Action) -> Node {
        Node {
            hash: [n; 32],
            number: u64::from(n),
            parents: parent.map(|p| vec![[p; 32]]).unwrap_or_default(),
            signer,
            action,
        }
    }

    /// Device 1 creates, adds 2, 2 adds 3, then 1 removes 2 and starts epoch 2.
    #[test]
    fn a_maker_must_have_been_current_where_the_grant_counts() {
        let (one, two, three) = ([1; 32], [2; 32], [3; 32]);
        let mut graph = Graph::default();
        let nodes = [
            node(
                1,
                None,
                Signer::Identity,
                Action::Create {
                    device: one,
                    ids: vec![[1; 16]],
                },
            ),
            node(
                2,
                Some(1),
                Signer::Device(one),
                Action::AddDevice {
                    device: two,
                    ids: vec![[2; 16]],
                },
            ),
            node(
                3,
                Some(2),
                Signer::Device(two),
                Action::AddDevice {
                    device: three,
                    ids: vec![[3; 16]],
                },
            ),
            node(
                4,
                Some(3),
                Signer::Device(one),
                Action::RemoveDevice {
                    device: two,
                    cutoffs: BTreeMap::from([(
                        [2; 16],
                        LastBatch {
                            number: 0,
                            hash: None,
                        },
                    )]),
                    epoch: Some(2),
                },
            ),
        ];
        for node in nodes {
            graph.insert(node, true).expect("authorised");
        }
        // Current when epoch 2 started.
        assert_eq!(graph.may_grant(&one, &three, 2, false), Some(true));
        // Removed when epoch 2 started, and not current at 3's adding for epoch 2.
        assert_eq!(graph.may_grant(&two, &three, 2, true), Some(false));
        // Current when it added 3, for epoch 1: a removed device's grants of its epochs stand.
        assert_eq!(graph.may_grant(&two, &three, 1, false), Some(true));
        // Current now: only for a key the recipient lacks (its `missing`).
        assert_eq!(graph.may_grant(&three, &one, 1, false), Some(false));
        assert_eq!(graph.may_grant(&three, &one, 1, true), Some(true));
        // Never in the list.
        assert_eq!(graph.may_grant(&[9; 32], &one, 1, true), Some(false));
        // Not current where it counts, and the recipient's add is not held: the grant waits.
        assert_eq!(graph.may_grant(&two, &[8; 32], 2, false), None);
        // No entry starts epoch 3 yet: the grant waits.
        assert_eq!(graph.may_grant(&one, &three, 3, true), None);
    }

    fn none() -> LastBatch {
        LastBatch {
            number: 0,
            hash: None,
        }
    }

    /// The identity creates P, P adds L, and a reset drops L: a later reset may not keep L
    /// (`spec/sync.md` 6.3). P then leaves, so no device is current: the identity still adds a
    /// new one, and a reset may keep that one.
    #[test]
    fn a_reset_keeps_only_current_devices() {
        let (p, l, n) = ([1; 32], [2; 32], [3; 32]);
        let mut graph = Graph::default();
        let reset = |keep: &[[u8; 32]], cutoffs: &[[u8; 16]], epoch| Action::Reset {
            keep: keep.iter().copied().collect(),
            cutoffs: cutoffs.iter().map(|id| (*id, none())).collect(),
            epoch,
        };
        let add = |device, id| Action::AddDevice {
            device,
            ids: vec![id],
        };
        let create = Action::Create {
            device: p,
            ids: vec![[1; 16]],
        };
        let leave = Action::RemoveDevice {
            device: p,
            cutoffs: BTreeMap::from([([1; 16], none())]),
            epoch: None,
        };
        let drop_l = reset(&[p], &[[2; 16]], 2);
        for (number, parent, signer, action) in [
            (1, None, Signer::Identity, create),
            (2, Some(1), Signer::Device(p), add(l, [2; 16])),
            (3, Some(2), Signer::Identity, drop_l),
            (5, Some(3), Signer::Device(p), leave),
            (6, Some(5), Signer::Identity, add(n, [3; 16])),
        ] {
            let mut node = node(number, parent, signer, action);
            if number > 3 {
                node.number = u64::from(number) - 1;
            }
            if number == 5 {
                let mut keeps_l = node.clone();
                keeps_l.hash = [4; 32];
                keeps_l.signer = Signer::Identity;
                keeps_l.action = reset(&[p, l], &[], 3);
                assert_eq!(graph.insert(keeps_l, true), Err(Refusal::InvalidEntry));
            }
            graph.insert(node, true).expect("authorised");
        }
        assert_eq!(graph.state().current, [n].into_iter().collect());
        assert_eq!(graph.state().removed, [p, l].into_iter().collect());
        let mut last = node(
            7,
            Some(6),
            Signer::Identity,
            reset(&[n], &[[1; 16], [2; 16]], 3),
        );
        last.number = 6;
        graph.insert(last, true).expect("authorised");
        assert_eq!(graph.state().current, [n].into_iter().collect());
        assert_eq!(&graph.computed(), graph.state());
    }

    /// P removes X naming batch 9; X, already removed, signs on older parents its own removal
    /// naming no batch. Its removal of itself did not see P's, so it does not stand: it is
    /// untrusted and a reset is advised. It still names the lowest number, so x's cut-off is
    /// `[0, null]` until a reset (a stated limit, `spec/sync.md` 6.4 step 8).
    #[test]
    fn a_removed_devices_leaving_on_old_parents_is_untrusted() {
        let (p, x) = ([1; 32], [2; 32]);
        let batch_nine = LastBatch {
            number: 9,
            hash: Some([9; 32]),
        };
        let mut graph = Graph::default();
        let nodes = [
            node(
                1,
                None,
                Signer::Identity,
                Action::Create {
                    device: p,
                    ids: vec![[1; 16]],
                },
            ),
            node(
                2,
                Some(1),
                Signer::Device(p),
                Action::AddDevice {
                    device: x,
                    ids: vec![[2; 16]],
                },
            ),
            node(
                3,
                Some(2),
                Signer::Device(p),
                Action::RemoveDevice {
                    device: x,
                    cutoffs: BTreeMap::from([([2; 16], batch_nine)]),
                    epoch: Some(2),
                },
            ),
        ];
        for node in nodes {
            graph.insert(node, true).expect("authorised");
        }
        let mut late = node(
            4,
            Some(2),
            Signer::Device(x),
            Action::RemoveDevice {
                device: x,
                cutoffs: BTreeMap::from([([2; 16], none())]),
                epoch: None,
            },
        );
        late.number = 3;
        graph
            .insert(late, true)
            .expect("authorised in its own state");
        let state = graph.state();
        assert_eq!(state.cutoffs[&[2; 16]].number, 0);
        assert_eq!(state.untrusted, [[4; 32]].into_iter().collect());
        assert!(state.reset_advised);
        assert_eq!(&graph.computed(), state);
    }

    /// The identity creates P, P adds X and Y and removes Y. X then leaves, naming batch 10,
    /// while Y, already removed, removes X naming batch 50 on a branch that did not see Y's
    /// removal. Neither removal of X stands: X's leaving did not see Y's removal, which no
    /// removal that stands saw. The lowest number named, 10, is named by no trusted removal,
    /// so X's cut-off is `[0, null]` until a reset (a stated limit, `spec/sync.md` 6.4 step 8).
    #[test]
    fn a_leaving_that_missed_a_removal_by_a_removed_device_is_untrusted() {
        let (p, x, y) = ([1; 32], [2; 32], [3; 32]);
        let batch = |number: u64, hash: u8| LastBatch {
            number,
            hash: Some([hash; 32]),
        };
        let mut graph = Graph::default();
        let nodes = [
            node(
                1,
                None,
                Signer::Identity,
                Action::Create {
                    device: p,
                    ids: vec![[1; 16]],
                },
            ),
            node(
                2,
                Some(1),
                Signer::Device(p),
                Action::AddDevice {
                    device: x,
                    ids: vec![[2; 16]],
                },
            ),
            node(
                3,
                Some(2),
                Signer::Device(p),
                Action::AddDevice {
                    device: y,
                    ids: vec![[3; 16]],
                },
            ),
            node(
                4,
                Some(3),
                Signer::Device(p),
                Action::RemoveDevice {
                    device: y,
                    cutoffs: BTreeMap::from([([3; 16], none())]),
                    epoch: Some(2),
                },
            ),
            node(
                5,
                Some(4),
                Signer::Device(x),
                Action::RemoveDevice {
                    device: x,
                    cutoffs: BTreeMap::from([([2; 16], batch(10, 10))]),
                    epoch: None,
                },
            ),
        ];
        for node in nodes {
            graph.insert(node, true).expect("authorised");
        }
        let mut late = node(
            6,
            Some(3),
            Signer::Device(y),
            Action::RemoveDevice {
                device: x,
                cutoffs: BTreeMap::from([([2; 16], batch(50, 50))]),
                epoch: Some(2),
            },
        );
        late.number = 4;
        graph
            .insert(late, true)
            .expect("authorised in its own state");
        let state = graph.state();
        assert_eq!(state.cutoffs[&[2; 16]].number, 0);
        assert_eq!(state.cutoffs[&[2; 16]].hashes, Vec::<Hash>::new());
        assert_eq!(state.untrusted, [[5; 32], [6; 32]].into_iter().collect());
        assert!(state.reset_advised);
        assert_eq!(&graph.computed(), state);
    }

    /// P adds X and removes it, naming batch 9. X, already removed, signs on the parents before
    /// that removal a removal of P naming no batch, then on top of it a removal of itself naming
    /// batch 50. X's removal of P does not make P's removal of X untrusted, so X's removal of
    /// itself, which missed it, is not trusted: the three are untrusted, as two devices that
    /// remove each other are, and a reset is advised (`spec/sync.md` 6.4 step 8).
    #[test]
    fn a_removed_device_cannot_trust_its_leaving_by_removing_its_remover() {
        let (p, x) = ([1; 32], [2; 32]);
        let batch = |number: u64, hash: u8| LastBatch {
            number,
            hash: Some([hash; 32]),
        };
        let mut graph = Graph::default();
        let nodes = [
            node(
                1,
                None,
                Signer::Identity,
                Action::Create {
                    device: p,
                    ids: vec![[1; 16]],
                },
            ),
            node(
                2,
                Some(1),
                Signer::Device(p),
                Action::AddDevice {
                    device: x,
                    ids: vec![[2; 16]],
                },
            ),
            node(
                3,
                Some(2),
                Signer::Device(p),
                Action::RemoveDevice {
                    device: x,
                    cutoffs: BTreeMap::from([([2; 16], batch(9, 9))]),
                    epoch: Some(2),
                },
            ),
        ];
        for node in nodes {
            graph.insert(node, true).expect("authorised");
        }
        let mut remover = node(
            4,
            Some(2),
            Signer::Device(x),
            Action::RemoveDevice {
                device: p,
                cutoffs: BTreeMap::from([([1; 16], none())]),
                epoch: Some(2),
            },
        );
        remover.number = 3;
        let mut leaving = node(
            5,
            Some(4),
            Signer::Device(x),
            Action::RemoveDevice {
                device: x,
                cutoffs: BTreeMap::from([([2; 16], batch(50, 50))]),
                epoch: None,
            },
        );
        leaving.number = 4;
        graph
            .insert(remover, true)
            .expect("authorised in its own state");
        graph
            .insert(leaving, true)
            .expect("authorised in its own state");
        let state = graph.state();
        assert_eq!(state.cutoffs[&[2; 16]].number, 0);
        assert_eq!(state.cutoffs[&[1; 16]].number, 0);
        assert_eq!(
            state.untrusted,
            [[3; 32], [4; 32], [5; 32]].into_iter().collect()
        );
        assert!(state.reset_advised);
        assert_eq!(&graph.computed(), state);
    }

    /// A removal naming `device`, with `cutoff` for `id`.
    fn removal(device: Fingerprint, id: u8, cutoff: LastBatch, epoch: Option<u32>) -> Action {
        Action::RemoveDevice {
            device,
            cutoffs: BTreeMap::from([([id; 16], cutoff)]),
            epoch,
        }
    }

    /// Inserts `nodes` in order, each numbered one above its highest parent.
    fn insert_all(graph: &mut Graph, nodes: Vec<Node>) {
        let mut numbers: BTreeMap<Hash, u64> = BTreeMap::new();
        for mut node in nodes {
            node.number = 1 + node.parents.iter().map(|p| numbers[p]).max().unwrap_or(0);
            numbers.insert(node.hash, node.number);
            graph
                .insert(node, true)
                .expect("authorised in its own state");
        }
    }

    /// P adds X, X adds Y, and P removes X (naming batch 9) and Y. On the parents before those
    /// removals, X removes P, Y removes X naming batch 50, and Y removes itself naming batch 999.
    /// No removal by the removed devices is trusted through another one's: all removals are
    /// untrusted, and no cut-off they name counts.
    #[test]
    fn two_removed_devices_cannot_vouch_for_each_other() {
        let (p, x, y) = ([1; 32], [2; 32], [3; 32]);
        let batch = |number: u64, hash: u8| LastBatch {
            number,
            hash: Some([hash; 32]),
        };
        let create = Action::Create {
            device: p,
            ids: vec![[1; 16]],
        };
        let add = |device, id| Action::AddDevice {
            device,
            ids: vec![[id; 16]],
        };
        let mut graph = Graph::default();
        insert_all(
            &mut graph,
            vec![
                node(1, None, Signer::Identity, create),
                node(2, Some(1), Signer::Device(p), add(x, 2)),
                node(3, Some(2), Signer::Device(x), add(y, 3)),
                node(
                    4,
                    Some(3),
                    Signer::Device(p),
                    removal(x, 2, batch(9, 9), Some(2)),
                ),
                node(
                    5,
                    Some(4),
                    Signer::Device(p),
                    removal(y, 3, none(), Some(3)),
                ),
                node(
                    6,
                    Some(3),
                    Signer::Device(x),
                    removal(p, 1, none(), Some(2)),
                ),
                node(
                    7,
                    Some(6),
                    Signer::Device(y),
                    removal(x, 2, batch(50, 50), Some(3)),
                ),
                node(
                    8,
                    Some(7),
                    Signer::Device(y),
                    removal(y, 3, batch(99, 99), None),
                ),
            ],
        );
        let state = graph.state();
        for id in [[1; 16], [2; 16], [3; 16]] {
            assert_eq!(state.cutoffs[&id].number, 0, "{id:?}");
        }
        assert_eq!(
            state.untrusted,
            (4..=8).map(|n| [n; 32]).collect::<BTreeSet<_>>()
        );
        assert!(state.reset_advised);
        assert_eq!(&graph.computed(), state);
    }

    /// D removes A, A (removed) removes B naming no batch, and B leaves naming batch 50, each
    /// on its own branch; then D leaves, having seen all three. A's removal of B and B's
    /// leaving do not stand, so b's cut-off is `[0, null]`, before and after D's leaving, and
    /// the state moved on by one entry is the state computed in full.
    #[test]
    fn a_leaving_racing_a_removal_by_a_removed_device_sets_no_cutoff() {
        let (p, a, b, d) = ([1; 32], [2; 32], [3; 32], [4; 32]);
        let add = |device, id| Action::AddDevice {
            device,
            ids: vec![[id; 16]],
        };
        let create = Action::Create {
            device: p,
            ids: vec![[1; 16]],
        };
        let fifty = LastBatch {
            number: 50,
            hash: Some([50; 32]),
        };
        let mut graph = Graph::default();
        let mut leave = node(8, None, Signer::Device(d), removal(d, 4, none(), None));
        leave.parents = vec![[5; 32], [6; 32], [7; 32]];
        insert_all(
            &mut graph,
            vec![
                node(1, None, Signer::Identity, create),
                node(2, Some(1), Signer::Device(p), add(a, 2)),
                node(3, Some(2), Signer::Device(p), add(b, 3)),
                node(4, Some(3), Signer::Device(p), add(d, 4)),
                node(
                    5,
                    Some(4),
                    Signer::Device(d),
                    removal(a, 2, none(), Some(2)),
                ),
                node(
                    6,
                    Some(4),
                    Signer::Device(a),
                    removal(b, 3, none(), Some(2)),
                ),
                node(7, Some(4), Signer::Device(b), removal(b, 3, fifty, None)),
            ],
        );
        assert_eq!(graph.state().cutoffs[&[3; 16]].number, 0);
        leave.number = 6;
        graph
            .insert(leave, true)
            .expect("authorised in its own state");
        let state = graph.state();
        assert_eq!(state.cutoffs[&[3; 16]].number, 0);
        assert_eq!(state.untrusted, [[6; 32], [7; 32]].into_iter().collect());
        assert_eq!(&graph.computed(), state);
    }

    /// Gives `nodes` to a feed, which checks the state moved on against the state computed in
    /// full and against the reference model at each step, and returns the untrusted entries,
    /// by their first hash byte.
    fn fed(nodes: Vec<Node>) -> Vec<u8> {
        let mut feed = crate::device_list::testing::Feed::default();
        for node in nodes {
            feed.give(node, true);
        }
        assert!(feed.refused.is_empty(), "{:?}", feed.refused);
        feed.graph.state().untrusted.iter().map(|h| h[0]).collect()
    }

    fn add_device(device: Fingerprint) -> Action {
        Action::AddDevice {
            device,
            ids: vec![[device[0]; 16]],
        }
    }

    fn removal_naming(device: Fingerprint, batch: u8, epoch: u32) -> Action {
        let cutoff = LastBatch {
            number: u64::from(batch),
            hash: Some([batch; 32]),
        };
        removal(device, device[0], cutoff, Some(epoch))
    }

    /// H removes X having seen X's removal of V but not X's add of W. X's removal of V stands;
    /// X's add of W does not, so W has no add that stands and its removal of Z is untrusted,
    /// whichever of X and W is looked at first (fingerprints set the order).
    #[test]
    fn a_removal_vouches_for_what_it_saw_of_its_device() {
        for (x, w) in [([2; 32], [5; 32]), ([6; 32], [5; 32])] {
            let (h, v, z) = ([1; 32], [3; 32], [4; 32]);
            let create = Action::Create {
                device: h,
                ids: vec![[1; 16]],
            };
            let mut nodes = vec![
                node(1, None, Signer::Identity, create),
                node(2, Some(1), Signer::Device(h), add_device(v)),
                node(3, Some(2), Signer::Device(h), add_device(z)),
                node(4, Some(3), Signer::Device(h), add_device(x)),
                node(5, Some(4), Signer::Device(x), removal_naming(v, 7, 2)),
                node(6, Some(5), Signer::Device(x), add_device(w)),
                node(7, Some(6), Signer::Device(w), removal_naming(z, 8, 3)),
                node(8, Some(5), Signer::Device(h), removal_naming(x, 9, 3)),
            ];
            nodes[7].number = 6;
            assert_eq!(fed(nodes), [7], "x {x:?}");
        }
    }

    /// W, added by X and by Q, has no add that stands: B's removal of X did not see X's add,
    /// nor H's removal of Q Q's. So W's removal of S does not stand, though B's removal of X,
    /// which stands through H's later removal of B, saw it: a removal vouches only for entries
    /// of the device it removes. The same whichever of B and W comes first by fingerprint.
    #[test]
    #[allow(clippy::many_single_char_names)] // the devices of the scenario, by letter
    fn a_removal_vouches_only_for_its_devices_entries() {
        for b in [[4; 32], [8; 32]] {
            let (h, x, q, s, w) = ([1; 32], [2; 32], [3; 32], [6; 32], [7; 32]);
            let create = Action::Create {
                device: h,
                ids: vec![[1; 16]],
            };
            let mut nodes = vec![
                node(1, None, Signer::Identity, create),
                node(2, Some(1), Signer::Device(h), add_device(x)),
                node(3, Some(2), Signer::Device(h), add_device(q)),
                node(4, Some(3), Signer::Device(h), add_device(b)),
                node(5, Some(4), Signer::Device(h), add_device(s)),
                node(6, Some(5), Signer::Device(x), add_device(w)),
                node(7, Some(5), Signer::Device(q), add_device(w)),
                node(8, Some(7), Signer::Device(w), removal_naming(s, 8, 2)),
                node(9, Some(8), Signer::Device(b), removal_naming(x, 9, 3)),
                node(10, Some(5), Signer::Device(h), removal_naming(q, 10, 2)),
                node(11, Some(9), Signer::Device(h), removal_naming(b, 11, 4)),
            ];
            for (at, number) in [(6, 6), (7, 7), (8, 8), (9, 6), (10, 9)] {
                nodes[at].number = number;
            }
            assert_eq!(fed(nodes), [8], "b {b:?}");
        }
    }
}
