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

type Shape = (&'static str, fn(usize) -> Vec<Node>);

const SHAPES: [Shape; 10] = [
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
