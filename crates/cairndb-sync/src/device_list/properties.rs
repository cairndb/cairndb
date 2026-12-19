//! Property test of the device list's rules (`spec/sync.md` 6.4, 6.5): random histories in
//! which devices and the identity, each holding only part of the list (as offline devices do),
//! add devices, rotate, remove and reset; removed devices keep signing on old parents. For the
//! whole set and for random parts of it closed under ancestors, the state must not depend on
//! the order entries are given in, and must keep the rules' invariants.
//!
//! The number of histories, the seed and the most entries a history adds come from
//! `CAIRNDB_DEVICE_LIST_CASES` (default 400), `CAIRNDB_DEVICE_LIST_SEED` (default a fixed seed,
//! so every run checks the same histories) and `CAIRNDB_DEVICE_LIST_LENGTH` (default 15).

use std::collections::{BTreeMap, BTreeSet};

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::graph::{Action, Node, Signer};
use super::state::State;
use super::testing::{Feed, Random};

#[test]
fn the_state_is_a_function_of_the_set() {
    let cases = env_number("CAIRNDB_DEVICE_LIST_CASES", 400);
    let seen = check_histories(cases, Mix::Plain);
    // The histories reach the cases the rules are about, not only plain chains.
    for (what, count) in &seen {
        assert!(*count > 0, "no history with {what} in {cases}: {seen:?}");
    }
}

/// Histories with many resets, which reach devices that one reset drops and a later one keeps
/// (6.4 step 2).
#[test]
fn devices_dropped_and_kept_again_by_resets() {
    let cases = env_number("CAIRNDB_DEVICE_LIST_CASES", 400) / 4;
    let seen = check_histories(cases, Mix::ManyResets);
    assert!(
        seen["keptAgain"] > 0,
        "no device kept again in {cases}: {seen:?}"
    );
}

/// Checks `cases` random histories, and counts those that reach each case of the rules.
fn check_histories(cases: u64, mix: Mix) -> BTreeMap<&'static str, u64> {
    let first_seed = env_number("CAIRNDB_DEVICE_LIST_SEED", 12);
    let longest = env_number("CAIRNDB_DEVICE_LIST_LENGTH", 15);
    let mut random = Random::new(first_seed);
    let mut seen = BTreeMap::<&str, u64>::new();
    for _ in 0..cases {
        let size = 3 + random.below(usize::try_from(longest - 2).expect("a length"));
        let history = History::build(&mut random, size, mix);
        let all: BTreeSet<usize> = (0..history.nodes.len()).collect();
        let state = history.check(&all, &mut random);
        let mut count =
            |what, happened: bool| *seen.entry(what).or_default() += u64::from(happened);
        count("removed", !state.removed.is_empty());
        count("void", !state.void.is_empty());
        count("superseded", !state.superseded.is_empty());
        count("needsRotation", state.needs_rotation);
        count("needsReset", state.needs_reset);
        count("resetAdvised", state.reset_advised);
        count("untrusted", !state.untrusted.is_empty());
        count(
            "disputed",
            state
                .cutoffs
                .values()
                .any(super::state::Cutoff::is_disputed),
        );
        count("addedByRemoved", !state.added_by_removed.is_empty());
        if mix == Mix::ManyResets {
            count("keptAgain", history.kept_again(&all, &state));
        }
        for _ in 0..3 {
            let picked = random.below(history.nodes.len()) + 1;
            let mut order: Vec<usize> = all.iter().copied().collect();
            random.shuffle(&mut order);
            let part = history.closure(&order[..picked]);
            history.check(&part, &mut random);
        }
    }
    seen
}

/// How often the identity signs, and how often it resets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mix {
    /// One entry in eight is the identity's; a quarter of those are resets.
    Plain,
    /// One entry in three is the identity's; half of those are resets, and half the resets
    /// keep every device known.
    ManyResets,
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().expect(name))
}

/// A random history: nodes in the order they were made, each authorised by construction in what
/// its signer held.
struct History {
    nodes: Vec<Node>,
}

impl History {
    fn build(random: &mut Random, size: usize, mix: Mix) -> Self {
        let mut history = Self { nodes: Vec::new() };
        let mut devices = 0_u64;
        let mut new_device = || {
            devices += 1;
            let mut device = [0xde; 32];
            device[..8].copy_from_slice(&devices.to_be_bytes());
            device
        };
        let first = new_device();
        let create = Action::Create {
            device: first,
            ids: vec![id_of(&first)],
        };
        history.add(random, Vec::new(), Signer::Identity, create);
        for _ in 0..size {
            // A view: what some device held, the ancestors of a few entries.
            let picks = 1 + random.below(3.min(history.nodes.len()));
            let picked: Vec<usize> = (0..picks)
                .map(|_| random.below(history.nodes.len()))
                .collect();
            let state = history.state_of(&history.closure(&picked));
            let current: Vec<Fingerprint> = state.current.iter().copied().collect();
            let (identity_one_in, reset_one_in) = match mix {
                Mix::Plain => (8, 4),
                Mix::ManyResets => (3, 2),
            };
            let signer = if current.is_empty() || random.below(identity_one_in) == 0 {
                Signer::Identity
            } else {
                Signer::Device(current[random.below(current.len())])
            };
            let next_epoch = state.highest_epoch + 1;
            let kind = if signer == Signer::Identity && random.below(reset_one_in) == 0 {
                3
            } else {
                random.below(3)
            };
            let action = match kind {
                0 => {
                    let device = new_device();
                    Action::AddDevice {
                        device,
                        ids: vec![id_of(&device)],
                    }
                }
                1 => Action::Rotate { epoch: next_epoch },
                2 if !current.is_empty() => {
                    let device = current[random.below(current.len())];
                    let ids = &state.known_ids[&device];
                    Action::RemoveDevice {
                        device,
                        cutoffs: ids.iter().map(|id| cutoff(random, id)).collect(),
                        epoch: (signer != Signer::Device(device)).then_some(next_epoch),
                    }
                }
                3 => {
                    let known: Vec<Fingerprint> = state.ever_added.iter().copied().collect();
                    // Half the resets keep every device known, so that devices dropped by an
                    // earlier reset come back and act again.
                    let mut keep = BTreeSet::new();
                    if mix == Mix::ManyResets && random.below(2) == 0 {
                        keep = known.iter().copied().collect();
                    }
                    while keep.is_empty() {
                        keep = known
                            .iter()
                            .copied()
                            .filter(|_| random.below(2) == 0)
                            .collect();
                    }
                    let gone = known.iter().filter(|device| !keep.contains(*device));
                    let cutoffs = gone
                        .flat_map(|device| &state.known_ids[device])
                        .map(|id| cutoff(random, id))
                        .collect();
                    Action::Reset {
                        keep,
                        cutoffs,
                        epoch: next_epoch,
                    }
                }
                _ => continue,
            };
            history.add(
                random,
                state.heads.iter().copied().collect(),
                signer,
                action,
            );
        }
        history
    }

    fn add(&mut self, random: &mut Random, parents: Vec<Hash>, signer: Signer, action: Action) {
        let number = 1 + parents
            .iter()
            .map(|p| self.nodes.iter().find(|n| n.hash == *p).unwrap().number)
            .max()
            .unwrap_or(0);
        let mut hash = [0; 32];
        for chunk in hash.chunks_mut(8) {
            chunk.copy_from_slice(&random.next().to_be_bytes());
        }
        self.nodes.push(Node {
            hash,
            number,
            parents,
            signer,
            action,
        });
    }

    /// The entries at `picked` and all their ancestors.
    fn closure(&self, picked: &[usize]) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        let mut stack = picked.to_vec();
        while let Some(i) = stack.pop() {
            if out.insert(i) {
                for parent in &self.nodes[i].parents {
                    stack.push(self.nodes.iter().position(|n| n.hash == *parent).unwrap());
                }
            }
        }
        out
    }

    /// The state of a set of entries, given in the order they were made.
    fn state_of(&self, set: &BTreeSet<usize>) -> State {
        let mut feed = Feed::default();
        for &i in set {
            feed.give(self.nodes[i].clone(), true);
        }
        assert!(feed.refused.is_empty(), "built entries are authorised");
        feed.graph.state().clone()
    }

    /// The state of `set`, checked against the same set given in other orders and against the
    /// invariants of 6.4 and 6.5.
    fn check(&self, set: &BTreeSet<usize>, random: &mut Random) -> State {
        let state = self.state_of(set);
        for _ in 0..2 {
            let mut order: Vec<usize> = set.iter().copied().collect();
            random.shuffle(&mut order);
            let mut feed = Feed::default();
            for &i in &order {
                feed.give(self.nodes[i].clone(), true);
            }
            assert!(feed.refused.is_empty());
            assert_eq!(feed.graph.state(), &state, "the order changed the state");
        }

        assert!(state.current.is_disjoint(&state.removed));
        let by_hash: BTreeMap<Hash, &Node> = set
            .iter()
            .map(|&i| (self.nodes[i].hash, &self.nodes[i]))
            .collect();
        for void in &state.void {
            let signer = by_hash[void].signer;
            assert_ne!(signer, Signer::Identity, "identity entries are never void");
        }
        if let Some(epoch) = state.epoch {
            let entry = by_hash[&epoch.entry];
            assert!(!state.void.contains(&entry.hash));
            let live = by_hash.values().filter(|n| !state.void.contains(&n.hash));
            assert_eq!(Some(epoch.number), live.filter_map(|n| epoch_of(n)).max());
            // The current epoch's entry saw every removal point.
            let ancestors = self.closure(&[self
                .nodes
                .iter()
                .position(|n| n.hash == entry.hash)
                .unwrap()]);
            let saw: BTreeSet<Hash> = ancestors.iter().map(|&i| self.nodes[i].hash).collect();
            for node in by_hash.values() {
                let point = matches!(
                    node.action,
                    Action::RemoveDevice { .. } | Action::Reset { .. }
                ) && !state.void.contains(&node.hash)
                    && !state.superseded.contains(&node.hash);
                assert!(
                    !point || saw.contains(&node.hash),
                    "an unseen removal point"
                );
            }
        }
        // An entry that saw every removal and reset of the set is not void: its signer was
        // current where it was made (it is authorised), so no reset it did not see drops it
        // (6.4 step 2) and no removal point of it is unseen (step 6).
        let saw: BTreeMap<usize, BTreeSet<usize>> =
            set.iter().map(|&i| (i, self.closure(&[i]))).collect();
        for &i in set {
            let node = &self.nodes[i];
            let saw_every_removal = set
                .iter()
                .filter(|&&r| restates(&self.nodes[r].action))
                .all(|r| saw[&i].contains(r));
            if matches!(node.signer, Signer::Device(_)) && saw_every_removal {
                assert!(
                    !state.void.contains(&node.hash),
                    "an entry that saw every removal and reset is void"
                );
            }
        }
        state
    }

    /// Whether some entry of `set` that is not void, and that no reset saw, is signed by a
    /// device that a reset it saw dropped: a device brought back by a later reset, acting again.
    fn kept_again(&self, set: &BTreeSet<usize>, state: &State) -> bool {
        let saw: BTreeMap<usize, BTreeSet<usize>> =
            set.iter().map(|&i| (i, self.closure(&[i]))).collect();
        let resets: Vec<usize> = set
            .iter()
            .copied()
            .filter(|&z| matches!(self.nodes[z].action, Action::Reset { .. }))
            .collect();
        let adds = |z: usize, signer: &Fingerprint| {
            saw[&z].iter().any(|&a| {
                matches!(
                    &self.nodes[a].action,
                    Action::Create { device, .. } | Action::AddDevice { device, .. } if device == signer
                )
            })
        };
        set.iter().any(|&i| {
            let node = &self.nodes[i];
            let Signer::Device(signer) = node.signer else {
                return false;
            };
            let dropped = resets.iter().any(|&z| {
                saw[&i].contains(&z)
                    && matches!(&self.nodes[z].action, Action::Reset { keep, .. } if !keep.contains(&signer))
                    && adds(z, &signer)
            });
            let seen_by_reset = resets.iter().any(|&z| z != i && saw[&z].contains(&i));
            dropped && !seen_by_reset && !state.void.contains(&node.hash)
        })
    }
}

/// A random cut-off for `id`; a batch number's hash is one of two, so that removals sometimes
/// name the same number with different hashes.
fn cutoff(random: &mut Random, id: &DeviceId) -> (DeviceId, LastBatch) {
    let number = u64::try_from(random.below(6)).unwrap();
    let hash = (number > 0).then(|| {
        let mut hash = [0; 32];
        hash[..16].copy_from_slice(id);
        hash[16..24].copy_from_slice(&number.to_be_bytes());
        hash[24] = u8::from(random.below(2) == 0);
        hash
    });
    (*id, LastBatch { number, hash })
}

fn id_of(device: &Fingerprint) -> DeviceId {
    let mut id = [0; 16];
    id.copy_from_slice(&device[..16]);
    id
}

/// Whether an entry removes devices: a `removeDevice` or a `reset`.
fn restates(action: &Action) -> bool {
    matches!(action, Action::RemoveDevice { .. } | Action::Reset { .. })
}

fn epoch_of(node: &Node) -> Option<u32> {
    match &node.action {
        Action::Create { .. } => Some(1),
        Action::AddDevice { .. } => None,
        Action::RemoveDevice { epoch, .. } => *epoch,
        Action::Rotate { epoch } | Action::Reset { epoch, .. } => Some(*epoch),
    }
}
