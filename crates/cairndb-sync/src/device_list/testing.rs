//! What the vector and property tests of the device list's rules share: a seeded random source
//! and a feed that gives nodes to a graph in any order, holding back those whose parents have
//! not come yet (as `list.rs` does with real entries).

use std::collections::BTreeMap;

use super::entry::Hash;
use super::graph::{Graph, Node, Refusal};

/// `SplitMix64`: small, seeded, the same on every platform.
pub(super) struct Random(u64);

impl Random {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n` (which must not be 0).
    pub(super) fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).expect("fits")).expect("below n")
    }

    pub(super) fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

/// Gives nodes to a graph in the order they come, holding back those with a missing parent.
#[derive(Default)]
pub(super) struct Feed {
    pub(super) graph: Graph,
    pub(super) refused: BTreeMap<Hash, Refusal>,
    waiting: Vec<(Node, bool)>,
}

impl Feed {
    /// Gives `node`, whose identity grant passes or not, and takes in whatever it lets through.
    pub(super) fn give(&mut self, node: Node, identity_grant_passes: bool) {
        self.waiting.push((node, identity_grant_passes));
        while let Some(at) = self.waiting.iter().position(|(node, _)| {
            node.parents
                .iter()
                .all(|p| self.graph.contains(p) || self.refused.contains_key(p))
        }) {
            let (node, passes) = self.waiting.swap_remove(at);
            let hash = node.hash;
            let result = if node.parents.iter().any(|p| self.refused.contains_key(p)) {
                Err(Refusal::InvalidEntry)
            } else {
                self.graph.insert(node, passes)
            };
            if let Err(refusal) = result {
                self.refused.insert(hash, refusal);
            }
        }
        self.graph.refresh();
    }
}
