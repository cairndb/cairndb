//! What the vector and property tests of the device list's rules share: a seeded random source
//! and a feed that gives nodes to a graph in any order, holding back those whose parents have
//! not come yet (as `list.rs` does with real entries), and checks it against the reference.

use std::collections::{BTreeMap, BTreeSet};

use super::entry::Hash;
use super::graph::{Action, Graph, Node, Refusal, Signer};
use super::reference::Reference;
use super::state::{Members, State};
use crate::error::Error;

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

/// Gives nodes to a graph in the order they come, holding back those with a missing parent, and
/// refusing with `badSignature` an entry whose signer no ancestor adds (as `checks.rs` does, for
/// lack of keys to check its signature with). It gives them to the plain [`Reference`] too, and checks that both refuse the same entries and
/// compute the same state, and that the state the graph moved on entry by entry is the one it
/// computes in full.
#[derive(Default)]
pub(super) struct Feed {
    pub(super) graph: Graph,
    reference: Reference,
    pub(super) refused: BTreeMap<Hash, Error>,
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
                Err(Error::InvalidEntry)
            } else {
                self.check_and_insert(node, passes)
            };
            if let Err(error) = result {
                self.refused.insert(hash, error);
            }
        }
        self.reference.refresh();
        let state = self.graph.state();
        assert_eq!(state, &self.graph.computed(), "moved on, not computed");
        assert_eq!(&visible(state), self.reference.state(), "not the reference");
    }
}

impl Feed {
    fn check_and_insert(&mut self, node: Node, passes: bool) -> Result<(), Error> {
        let before = self.graph.before(&node.parents);
        assert_eq!(
            before.state(),
            &self.graph.computed_before(&node.parents),
            "the ancestors' state, not computed"
        );
        if let Signer::Device(signer) = node.signer
            && !matches!(node.action, Action::Create { .. })
            && !before.state().ever_added.contains(&signer)
        {
            self.graph.put_back(before);
            return Err(Error::BadSignature);
        }
        let plain = self.reference.insert(node.clone(), passes);
        let result = self.graph.insert_after(before, node, passes);
        assert_eq!(result, plain, "the reference decides otherwise");
        result.map_err(|refusal| match refusal {
            Refusal::InvalidEntry => Error::InvalidEntry,
            Refusal::DeviceRemoved => Error::DeviceRemoved,
        })
    }
}

/// The state without what only moving it on reads, which the reference does not compute.
fn visible(state: &State) -> State {
    State {
        doomed: BTreeSet::new(),
        added_live_by: BTreeMap::new(),
        adders: BTreeMap::new(),
        size: 0,
        removals: 0,
        top_epoch: 0,
        members: Members::default(),
        ..state.clone()
    }
}
