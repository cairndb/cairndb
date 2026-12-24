//! How long taking in long histories takes, on the rules alone (signatures and keys are checked
//! before them, at a cost per entry that does not grow with the list). Ignored by default; run
//! with `cargo test --release -p cairndb-sync scale -- --ignored --nocapture`.

use std::collections::BTreeMap;
use std::time::Instant;

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::graph::{Action, Graph, Node, Signer};
use super::testing::Random;

const SIZES: [usize; 3] = [2_000, 4_000, 10_000];

#[test]
#[ignore = "a benchmark: run in a release build"]
fn scale() {
    for size in SIZES {
        for (shape, build) in SHAPES {
            let nodes = build(size);
            let start = Instant::now();
            let mut graph = Graph::default();
            for node in &nodes {
                graph.insert(node.clone(), true).expect("authorised");
            }
            let state = graph.state();
            let elapsed = start.elapsed();
            assert_eq!(state, &graph.computed(), "{shape}: moved on, not computed");
            println!(
                "{shape:>24} {size:>6} entries: {:>9.3} s ({} current, {} removed)",
                elapsed.as_secs_f64(),
                state.current().len(),
                state.removed().len()
            );
        }
    }
}

/// Every shape at 2,000 entries, computed in full in a debug build: each must take well under
/// the limit, which a rule whose cost grows with the square of the removal points would not.
#[test]
fn every_shape_is_computed_quickly() {
    const SIZE: usize = 2_000;
    const LIMIT: f64 = 2.0;
    for (shape, build) in SHAPES {
        let mut graph = Graph::default();
        for node in build(SIZE) {
            graph.insert(node, true).expect("authorised");
        }
        let start = Instant::now();
        let computed = graph.computed();
        let elapsed = start.elapsed().as_secs_f64();
        assert_eq!(graph.state(), &computed, "{shape}: moved on, not computed");
        println!("{shape:>26}: {elapsed:.3} s");
        assert!(
            elapsed < LIMIT,
            "{shape}: {elapsed:.3} s for {SIZE} entries"
        );
    }
}

/// The shapes a relay meets entry by entry, taken in one at a time with the state asked for after
/// each, as the relay does (`check_entry`), in a debug build. A removal on a fork, or an entry on
/// far-back parents, costs a full computation over every removal point it saw: each shape must
/// take well under its limit. For the first two, a full computation costing the removal points
/// times the entries would not (it took about 21 s for each, with nothing else running; this
/// takes about 4 s and 2.5 s). The third, many devices each removed once, costs the devices
/// times the entries for each computation, as it always has (about 2 s); it guards that cost.
/// A shape over its limit is timed again, twice at most: other programs can slow one run down.
#[test]
fn relay_shapes_are_taken_in_with_their_state_quickly() {
    let shapes: [(Shape, usize, f64); 3] = [
        (
            ("removals on rotation forks", removals_on_rotation_forks),
            2_000,
            15.0,
        ),
        (
            ("removal forks, far back", removal_forks_far_back),
            3_000,
            12.0,
        ),
        (
            ("many devices removed on forks", many_removed_on_forks),
            1_000,
            10.0,
        ),
    ];
    for ((shape, build), size, limit) in shapes {
        let nodes = build(size);
        let mut elapsed = f64::INFINITY;
        for _ in 0..3 {
            elapsed = elapsed.min(seconds_entry_by_entry(nodes.clone()));
            println!("{shape:>26}: {elapsed:.3} s for {size} entries");
            if elapsed < limit {
                break;
            }
        }
        assert!(
            elapsed < limit,
            "{shape}: {elapsed:.3} s for {size} entries, the best of three"
        );
    }
}

/// How long it takes to take the entries in one at a time, with the state asked for after each.
fn seconds_entry_by_entry(nodes: Vec<Node>) -> f64 {
    let start = Instant::now();
    let mut graph = Graph::default();
    for node in nodes {
        graph.insert(node, true).expect("authorised");
        graph.state();
    }
    start.elapsed().as_secs_f64()
}

type Shape = (&'static str, fn(usize) -> Vec<Node>);

const SHAPES: [Shape; 17] = [
    ("chain of adds", chain_of_adds),
    ("one device, churn", churn),
    ("two branches, merged", two_branches),
    ("removed devices' adds", adds_then_removals),
    ("forks merged at once", ladder),
    ("9 branches, in turn", branches::<9>),
    ("32 branches, in turn", branches::<32>),
    ("low forks merged in turn", low_forks),
    ("branches from far back", far_back),
    ("a removed device merged", removed_merged),
    ("removals of itself", removals_of_itself),
    ("removals of one device", removals_of_one_device),
    ("removed device's helpers", removed_devices_helpers),
    ("one device added on forks", added_on_forks),
    ("removals on rotation forks", removals_on_rotation_forks),
    ("removal forks, far back", removal_forks_far_back),
    ("many devices removed on forks", many_removed_on_forks),
];

/// Each device adds the next: the state grows by one device per entry.
fn chain_of_adds(size: usize) -> Vec<Node> {
    let mut history = History::new();
    for k in 1..size {
        history.extend(Signer::Device(device(k - 1)), add(k));
    }
    history.nodes
}

/// One device adds a device, rotates, and removes it, over and over.
fn churn(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let first = Signer::Device(device(0));
    let mut k = 1;
    while history.nodes.len() < size {
        history.extend(first, add(k));
        let epoch = history.next_epoch();
        history.extend(first, Action::Rotate { epoch });
        let epoch = history.next_epoch();
        history.extend(first, remove(k, Some(epoch)));
        k += 1;
    }
    history.nodes.truncate(size);
    history.nodes
}

/// Two devices each add devices on their own branch, given in turn, then one entry merges them.
fn two_branches(size: usize) -> Vec<Node> {
    let mut history = History::new();
    history.extend(Signer::Device(device(0)), add(1));
    let fork = history.nodes.len() - 1;
    let mut tips = [fork, fork];
    let mut k = 2;
    while history.nodes.len() < size - 1 {
        for (branch, tip) in tips.iter_mut().enumerate() {
            let parents = vec![history.nodes[*tip].hash];
            history.push(parents, Signer::Device(device(branch)), add(k));
            *tip = history.nodes.len() - 1;
            k += 1;
        }
    }
    let mut parents: Vec<Hash> = tips.iter().map(|&tip| history.nodes[tip].hash).collect();
    parents.sort_unstable();
    let epoch = history.next_epoch();
    history.push(parents, Signer::Device(device(0)), Action::Rotate { epoch });
    history.nodes
}

/// Over and over, two devices each add an entry on the last one, and the next entry merges them.
fn ladder(size: usize) -> Vec<Node> {
    let mut history = History::new();
    history.extend(Signer::Device(device(0)), add(1));
    let mut k = 2;
    while history.nodes.len() < size {
        let tip = history.nodes.last().unwrap().hash;
        history.push(vec![tip], Signer::Device(device(0)), add(k));
        history.push(vec![tip], Signer::Device(device(1)), add(k + 1));
        let n = history.nodes.len();
        let mut parents = vec![history.nodes[n - 2].hash, history.nodes[n - 1].hash];
        parents.sort_unstable();
        let epoch = history.next_epoch();
        history.push(parents, Signer::Device(device(0)), Action::Rotate { epoch });
        k += 2;
    }
    history.nodes.truncate(size);
    history.nodes
}

/// Devices each add devices on their own branch, given in turn: more branches than the graph
/// keeps states of.
fn branches<const BRANCHES: usize>(size: usize) -> Vec<Node> {
    let mut history = History::new();
    for k in 1..BRANCHES {
        history.extend(Signer::Device(device(0)), add(k));
    }
    let fork = history.nodes.len() - 1;
    let mut tips = [fork; BRANCHES];
    let mut k = BRANCHES;
    while history.nodes.len() < size {
        for (branch, tip) in tips.iter_mut().enumerate() {
            let parents = vec![history.nodes[*tip].hash];
            history.push(parents, Signer::Device(device(branch)), add(k));
            *tip = history.nodes.len() - 1;
            k += 1;
        }
    }
    history.nodes.truncate(size);
    history.nodes
}

/// Half the entries are forks on the first device's add; then a chain merges one fork per
/// entry.
fn low_forks(size: usize) -> Vec<Node> {
    let mut history = History::new();
    history.extend(Signer::Device(device(0)), add(1));
    let base = history.nodes.last().unwrap().hash;
    let forks: Vec<Hash> = (2..size / 2)
        .map(|k| {
            history.push(vec![base], Signer::Device(device(0)), add(k));
            history.nodes.last().unwrap().hash
        })
        .collect();
    let mut tip = forks[0];
    for &fork in &forks[1..] {
        let mut parents = vec![tip, fork];
        parents.sort_unstable();
        let epoch = history.next_epoch();
        history.push(parents, Signer::Device(device(1)), Action::Rotate { epoch });
        tip = history.nodes.last().unwrap().hash;
    }
    history.nodes
}

/// A chain of half the entries, then entries each on a random entry of that chain.
fn far_back(size: usize) -> Vec<Node> {
    let mut history = History::new();
    for k in 1..size / 2 {
        history.extend(Signer::Device(device(k - 1)), add(k));
    }
    let chain = history.nodes.len();
    let mut random = Random::new(7);
    for k in chain..size {
        let on = 1 + random.below(chain - 1);
        let parents = vec![history.nodes[on].hash];
        history.push(parents, Signer::Device(device(on)), add(k + 1_000_000));
    }
    history.nodes
}

/// A device removed early keeps adding devices on its own branch, and another device merges
/// each of its entries.
fn removed_merged(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let honest = Signer::Device(device(0));
    history.extend(honest, add(1));
    let mut removed_tip = history.nodes.last().unwrap().hash;
    let epoch = history.next_epoch();
    history.extend(honest, remove(1, Some(epoch)));
    let mut k = 2;
    while history.nodes.len() < size {
        history.push(vec![removed_tip], Signer::Device(device(1)), add(k));
        removed_tip = history.nodes.last().unwrap().hash;
        let tip = history.nodes[history.nodes.len() - 2].hash;
        let mut parents = vec![tip, removed_tip];
        parents.sort_unstable();
        let epoch = history.next_epoch();
        history.push(parents, honest, Action::Rotate { epoch });
        k += 1;
    }
    history.nodes
}

/// A device removed early keeps adding devices on its own branch, and signs a removal of itself
/// beside each: half the entries are one device's removals of itself, none seeing another.
fn removals_of_itself(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let honest = Signer::Device(device(0));
    history.extend(honest, add(1));
    let mut removed_tip = history.nodes.last().unwrap().hash;
    let epoch = history.next_epoch();
    history.extend(honest, remove(1, Some(epoch)));
    let mut k = 2;
    while history.nodes.len() < size {
        history.push(
            vec![removed_tip],
            Signer::Device(device(1)),
            remove(1, None),
        );
        history.push(vec![removed_tip], Signer::Device(device(1)), add(k));
        removed_tip = history.nodes.last().unwrap().hash;
        k += 1;
    }
    history.nodes
}

/// A device removes another early, then is removed by the first device on one fork after
/// another, each fork from the tip: many removal points of one device, each trusted.
fn removals_of_one_device(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let honest = Signer::Device(device(0));
    history.extend(honest, add(1));
    history.extend(honest, add(2));
    let epoch = history.next_epoch();
    history.extend(Signer::Device(device(1)), remove(2, Some(epoch)));
    let tip = history.nodes.last().unwrap().hash;
    let epoch = history.next_epoch();
    while history.nodes.len() < size {
        history.push(vec![tip], honest, remove(1, Some(epoch)));
    }
    history.nodes
}

/// The first device adds a device X (`thief`) and many removers (`watcher`). On one fork, X
/// adds pairs of devices, and the first of each pair removes the second. On one more fork per
/// remover, the remover removes X, then the first device removes the remover. Many removal
/// points of X, each seen by a removal of its signer, and many devices that only X added.
fn removed_devices_helpers(size: usize) -> Vec<Node> {
    let pairs = size / 6;
    let first = Signer::Device(device(0));
    let thief = 1;
    let watcher = |j: usize| 2 + j;
    let pair_first = |j: usize| 2 + pairs + 2 * j;
    let pair_second = |j: usize| 3 + pairs + 2 * j;
    let mut history = History::new();
    history.extend(first, add(thief));
    for j in 0..pairs {
        history.extend(first, add(watcher(j)));
    }
    let fork = history.nodes.last().unwrap().hash;
    history.push(
        vec![fork],
        Signer::Device(device(thief)),
        add(pair_first(0)),
    );
    for j in 0..pairs {
        if j > 0 {
            history.extend(Signer::Device(device(thief)), add(pair_first(j)));
        }
        history.extend(Signer::Device(device(thief)), add(pair_second(j)));
        let epoch = u32::try_from(j + 2).expect("an epoch");
        history.extend(
            Signer::Device(device(pair_first(j))),
            remove(pair_second(j), Some(epoch)),
        );
    }
    for j in 0..pairs {
        history.push(
            vec![fork],
            Signer::Device(device(watcher(j))),
            remove(thief, Some(2)),
        );
        history.extend(first, remove(watcher(j), Some(3)));
    }
    history.nodes
}

/// The first device adds one device on half the entries' worth of forks from the
/// `create`; that device merges them, 199 at a time, then adds devices in a chain: many adds of
/// one device, and many entries of it that saw them all.
fn added_on_forks(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let create = history.nodes[0].hash;
    let forks: Vec<Hash> = (0..size / 2)
        .map(|_| {
            history.push(vec![create], Signer::Device(device(0)), add(1));
            history.nodes.last().unwrap().hash
        })
        .collect();
    let mut k = 2;
    let mut tip: Option<Hash> = None;
    for chunk in forks.chunks(199) {
        let mut parents: Vec<Hash> = chunk.iter().copied().chain(tip).collect();
        parents.sort_unstable();
        history.push(parents, Signer::Device(device(1)), add(k));
        tip = history.nodes.last().map(|n| n.hash);
        k += 1;
    }
    while history.nodes.len() < size {
        history.extend(Signer::Device(device(1)), add(k));
        k += 1;
    }
    history.nodes
}

/// P adds T and D, and D adds E. Then, over and over, T rotates on its own chain, and removes D
/// on a fork from that rotation: many removal points of D, each on a fork, so each drops the
/// state the graph moved on.
fn removals_on_rotation_forks(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let (first, t) = (Signer::Device(device(0)), Signer::Device(device(1)));
    history.extend(first, add(1));
    history.extend(first, add(2));
    history.extend(Signer::Device(device(2)), add(3));
    let mut tip = history.nodes.last().unwrap().hash;
    let mut epoch = 1;
    while history.nodes.len() < size {
        epoch += 1;
        history.push(vec![tip], t, Action::Rotate { epoch });
        tip = history.nodes.last().unwrap().hash;
        history.push(vec![tip], t, remove(2, Some(epoch + 1)));
    }
    history.nodes.truncate(size);
    history.nodes
}

/// P adds T, T adds a quarter of the entries' worth of devices, and each rotates once. Then,
/// over and over, T rotates on its own chain and removes the next of those devices on a fork
/// from that rotation: one removal point for each of many devices.
fn many_removed_on_forks(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let t = Signer::Device(device(1));
    history.extend(Signer::Device(device(0)), add(1));
    let count = size / 4;
    for k in 0..count {
        history.extend(t, add(k + 2));
    }
    let mut epoch = 1;
    for k in 0..count {
        epoch += 1;
        history.extend(Signer::Device(device(k + 2)), Action::Rotate { epoch });
    }
    let mut tip = history.nodes.last().unwrap().hash;
    let mut k = 0;
    while history.nodes.len() < size && k < count {
        epoch += 1;
        history.push(vec![tip], t, Action::Rotate { epoch });
        tip = history.nodes.last().unwrap().hash;
        history.push(vec![tip], t, remove(k + 2, Some(epoch + 1)));
        k += 1;
    }
    history.nodes.truncate(size);
    history.nodes
}

/// P adds T and D, and D adds E. T rotates in a chain a quarter of the entries long, removes D on
/// a quarter of the entries' worth of forks from its tip, merges them 199 at a time with
/// rotations, rotates in a chain again, and the rest of the entries are rotations each on a
/// random entry of that chain: each sees every removal point, far above D's entries.
fn removal_forks_far_back(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let (first, t) = (Signer::Device(device(0)), Signer::Device(device(1)));
    history.extend(first, add(1));
    history.extend(first, add(2));
    history.extend(Signer::Device(device(2)), add(3));
    let mut epoch = 1;
    while history.nodes.len() < size / 4 {
        epoch += 1;
        history.extend(t, Action::Rotate { epoch });
    }
    let base = history.nodes.last().unwrap().hash;
    let forks: Vec<Hash> = (0..size / 4)
        .map(|_| {
            history.push(vec![base], t, remove(2, Some(epoch + 1)));
            history.nodes.last().unwrap().hash
        })
        .collect();
    epoch += 1;
    let mut tip: Option<Hash> = None;
    for chunk in forks.chunks(199) {
        let mut parents: Vec<Hash> = chunk.iter().copied().chain(tip).collect();
        parents.sort_unstable();
        epoch += 1;
        history.push(parents, t, Action::Rotate { epoch });
        tip = history.nodes.last().map(|n| n.hash);
    }
    let mut chain: Vec<(Hash, u32)> = Vec::new();
    while history.nodes.len() < size * 3 / 4 {
        epoch += 1;
        history.extend(t, Action::Rotate { epoch });
        chain.push((history.nodes.last().unwrap().hash, epoch));
    }
    let mut random = Random::new(11);
    while history.nodes.len() < size {
        let (on, at) = chain[random.below(chain.len())];
        history.push(vec![on], t, Action::Rotate { epoch: at + 1 });
    }
    history.nodes
}

/// A device adds half the entries' worth of devices, then removes them one by one.
fn adds_then_removals(size: usize) -> Vec<Node> {
    let mut history = History::new();
    let first = Signer::Device(device(0));
    let half = size / 2;
    for k in 1..=half {
        history.extend(first, add(k));
    }
    for k in 1..size - half {
        let epoch = history.next_epoch();
        history.extend(first, remove(k, Some(epoch)));
    }
    history.nodes
}

struct History {
    nodes: Vec<Node>,
    epoch: u32,
}

impl History {
    fn new() -> Self {
        let mut history = Self {
            nodes: Vec::new(),
            epoch: 1,
        };
        let create = Action::Create {
            device: device(0),
            ids: vec![id(0)],
        };
        history.push(Vec::new(), Signer::Identity, create);
        history
    }

    fn next_epoch(&mut self) -> u32 {
        self.epoch += 1;
        self.epoch
    }

    /// Adds an entry whose parent is the last one.
    fn extend(&mut self, signer: Signer, action: Action) {
        let parents = self.nodes.last().map(|n| vec![n.hash]).unwrap_or_default();
        self.push(parents, signer, action);
    }

    fn push(&mut self, parents: Vec<Hash>, signer: Signer, action: Action) {
        let number = 1 + parents
            .iter()
            .map(|p| {
                self.nodes
                    .iter()
                    .rev()
                    .find(|n| n.hash == *p)
                    .unwrap()
                    .number
            })
            .max()
            .unwrap_or(0);
        let mut random = Random::new(self.nodes.len() as u64);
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
}

fn device(k: usize) -> Fingerprint {
    let mut fingerprint = [0xd0; 32];
    fingerprint[..8].copy_from_slice(&(k as u64).to_be_bytes());
    fingerprint
}

fn id(k: usize) -> DeviceId {
    let mut id = [0x1d; 16];
    id[..8].copy_from_slice(&(k as u64).to_be_bytes());
    id
}

fn add(k: usize) -> Action {
    Action::AddDevice {
        device: device(k),
        ids: vec![id(k)],
    }
}

fn remove(k: usize, epoch: Option<u32>) -> Action {
    let cutoff = LastBatch {
        number: 0,
        hash: None,
    };
    Action::RemoveDevice {
        device: device(k),
        cutoffs: BTreeMap::from([(id(k), cutoff)]),
        epoch,
    }
}
