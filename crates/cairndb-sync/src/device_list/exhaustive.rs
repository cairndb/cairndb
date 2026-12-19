//! Every small history, checked against the promises of the device list's rules
//! (`spec/sync.md` 6.4, `spec/threat-model.md` 5.2, 5.3, 5.7 and guarantee 6).
//!
//! The histories start with the identity's `create` of an honest device P, which adds a device
//! X and an honest device Q. Then, up to a bound, any of these acts on any view it may hold:
//!
//! - P and Q, honest devices: on what they last knew, or on everything; each sees its own
//!   earlier entries. They remove devices and leave.
//! - The identity: on everything, or on any entry and its ancestors, keeping honest devices
//!   only, as a person resetting after a theft would.
//! - X, a device whose keys a thief holds, and the helpers it adds: on any entry and its
//!   ancestors, so on parents from before X's removal. They add helpers, remove devices and
//!   leave, naming a low or a high cut-off.
//!
//! What is true of each history is worked out from who signed what, not from the state the rules
//! compute, though its idea of a witness is the rules' own (so a flaw in that idea would not show
//! here; the vectors and the review scenarios check it by hand): an entry of X or of a helper is
//! **tainted** when an honest removal of its signer exists and no witness saw it, or when every add
//! of its signer that it saw is tainted. A witness is an untainted removal of the signer by another
//! signer. Taint starts on every entry of X and the helpers and is cleared round by round until
//! nothing changes. The promises are written over that ground truth and the state the rules compute
//! ([`Reference`]), which the property test and the vectors check the graph against.
//!
//! The number of entries after the first three comes from `CAIRNDB_DEVICE_LIST_EXHAUSTIVE`
//! (default 3, under 10 s in a debug build). 4 checks about 212,000 histories, in about 30 s in a
//! release build: `CAIRNDB_DEVICE_LIST_EXHAUSTIVE=4 cargo nextest run --release -p cairndb-sync
//! exhaustive`. 5 checks about 5.9 million histories, in about 15 minutes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use super::entry::{DeviceId, Fingerprint, Hash, LastBatch};
use super::graph::{Action, Node, Signer};
use super::reference::Reference;
use super::state::State;
use super::testing::Feed;

/// The promises checked, by name. Those after the first [`MUST_HOLD`] are claims the rules do
/// not keep, written as stated limits; the check counts them, and says when one starts to hold.
const PROMISES: [&str; 11] = [
    "taintedCountsForNothing",
    "taintedMakesNoDeviceCurrent",
    "cutoffNotAboveAnUntaintedRemoval",
    "cutoffHashFromAnUntaintedRemoval",
    "taintedRemovalAdvisesReset",
    "noResetAdvisedMeansNoRemovalIgnored",
    "noFalseAlarm",
    "resetVoidsWhatItDidNotVouchFor",
    "aResetThatSawEverythingSettles",
    // Stated limits (sync.md 6.4, threat-model.md 5.7).
    "limitHonestLeavingKeptAgainstTaintedRemoval",
    "limitRemovedDeviceKeepsItsOwnCutoff",
];

/// How many of [`PROMISES`] must hold in every history.
const MUST_HOLD: usize = 9;

#[test]
fn every_small_history_keeps_the_promises() {
    let free = std::env::var("CAIRNDB_DEVICE_LIST_EXHAUSTIVE")
        .map_or(3, |value| value.parse().expect("a number of entries"));
    let start = std::time::Instant::now();
    let report = explore(free);
    println!(
        "{} histories of up to {} entries in {:.1} s",
        report.histories,
        3 + free,
        start.elapsed().as_secs_f64()
    );
    for name in PROMISES {
        let (count, example) = report.broken.get(name).cloned().unwrap_or_default();
        println!("{name}: broken in {count}{example}");
    }
    let broken: Vec<&str> = PROMISES[..MUST_HOLD]
        .iter()
        .copied()
        .filter(|name| report.broken.contains_key(name))
        .collect();
    assert!(broken.is_empty(), "promises broken: {broken:?}");
    assert!(report.histories > 1000, "too few histories");
}

/// Who signs an entry, as the ground truth reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Who {
    Identity,
    P,
    Q,
    X,
    Helper(u8),
}

impl Who {
    fn signer(self) -> Signer {
        match self {
            Self::Identity => Signer::Identity,
            device => Signer::Device(device.fingerprint()),
        }
    }

    fn fingerprint(self) -> Fingerprint {
        let n = match self {
            Self::Identity => unreachable!("the identity is no device"),
            Self::P => 0,
            Self::X => 1,
            Self::Q => 2,
            Self::Helper(k) => 3 + k,
        };
        let mut fingerprint = [0xe7; 32];
        fingerprint[0] = n;
        fingerprint
    }

    fn of(signer: Signer) -> Self {
        match signer {
            Signer::Identity => Self::Identity,
            Signer::Device(fingerprint) => match fingerprint[0] {
                0 => Self::P,
                1 => Self::X,
                2 => Self::Q,
                n => Self::Helper(n - 3),
            },
        }
    }

    fn honest(self) -> bool {
        matches!(self, Self::Identity | Self::P | Self::Q)
    }

    fn name(self) -> String {
        match self {
            Self::Identity => "I".to_owned(),
            Self::P => "P".to_owned(),
            Self::Q => "Q".to_owned(),
            Self::X => "X".to_owned(),
            Self::Helper(k) => format!("H{k}"),
        }
    }
}

fn id_of(device: &Fingerprint) -> DeviceId {
    let mut id = [0; 16];
    id.copy_from_slice(&device[..16]);
    id
}

fn batch(id: &DeviceId, number: u64) -> LastBatch {
    LastBatch {
        number,
        hash: (number > 0).then(|| {
            let mut hash = [0; 32];
            hash[..16].copy_from_slice(id);
            hash[16..24].copy_from_slice(&number.to_be_bytes());
            hash
        }),
    }
}

/// What the search found.
#[derive(Default)]
struct Report {
    histories: u64,
    /// For each promise broken: in how many histories, and the first one.
    broken: BTreeMap<&'static str, (u64, String)>,
}

const MAX_HELPERS: u8 = 2;

struct Search {
    reference: Reference,
    nodes: Vec<Node>,
    /// Each entry's ancestors and itself, one bit per entry.
    saw: Vec<u64>,
    seen: HashSet<Hash>,
    report: Report,
}

/// Checks every history of three entries and then up to `free` more.
fn explore(free: usize) -> Report {
    let mut search = Search {
        reference: Reference::default(),
        nodes: Vec::new(),
        saw: Vec::new(),
        seen: HashSet::new(),
        report: Report::default(),
    };
    let p = Who::P.fingerprint();
    let create = Action::Create {
        device: p,
        ids: vec![id_of(&p)],
    };
    assert!(search.push(&[], Signer::Identity, create));
    for who in [Who::X, Who::Q] {
        let device = who.fingerprint();
        let add = Action::AddDevice {
            device,
            ids: vec![id_of(&device)],
        };
        let last = search.nodes.len() - 1;
        assert!(search.push(&[last], Who::P.signer(), add));
    }
    search.visit(free);
    search.report
}

impl Search {
    /// Adds an entry if it is authorised, and returns whether it was.
    fn push(&mut self, parents: &[usize], signer: Signer, action: Action) -> bool {
        let mut parent_hashes: Vec<Hash> = parents.iter().map(|&p| self.nodes[p].hash).collect();
        parent_hashes.sort_unstable();
        let number = 1 + parents
            .iter()
            .map(|&p| self.nodes[p].number)
            .max()
            .unwrap_or(0);
        let hash: Hash = Sha256::digest(format!("{signer:?}|{action:?}|{parent_hashes:?}")).into();
        let node = Node {
            hash,
            number,
            parents: parent_hashes,
            signer,
            action,
        };
        if self.nodes.iter().any(|n| n.hash == hash)
            || self.reference.insert(node.clone(), true).is_err()
        {
            return false;
        }
        let at = self.nodes.len();
        let saw = parents.iter().fold(1 << at, |saw, &p| saw | self.saw[p]);
        self.nodes.push(node);
        self.saw.push(saw);
        true
    }

    fn pop(&mut self) {
        self.reference.pop();
        self.nodes.pop();
        self.saw.pop();
    }

    /// The key of the history: the same set of entries, made in any order, has one key.
    fn key(&self) -> Hash {
        let mut hashes: Vec<Hash> = self.nodes.iter().map(|n| n.hash).collect();
        hashes.sort_unstable();
        let mut digest = Sha256::new();
        for hash in hashes {
            digest.update(hash);
        }
        digest.finalize().into()
    }

    fn visit(&mut self, free: usize) {
        if free == 0 {
            return;
        }
        let mut states: HashMap<u64, State> = HashMap::new();
        for (who, view, action) in self.candidates(&mut states) {
            let parents = self.heads(view);
            if !self.push(&parents, who.signer(), action) {
                continue;
            }
            if self.seen.insert(self.key()) {
                self.check();
                self.visit(free - 1);
            }
            self.pop();
        }
    }

    /// The entries of `view` that no entry of it names as a parent.
    fn heads(&self, view: u64) -> Vec<usize> {
        let members: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| view & (1 << i) != 0)
            .collect();
        members
            .iter()
            .copied()
            .filter(|&i| {
                !members
                    .iter()
                    .any(|&j| j != i && self.saw[j] & (1 << i) != 0)
            })
            .collect()
    }

    /// Every entry each actor may sign next, with the view it signs on.
    fn candidates(&self, states: &mut HashMap<u64, State>) -> Vec<(Who, u64, Action)> {
        let all = (1_u64 << self.nodes.len()) - 1;
        let any_one: Vec<u64> = (0..self.nodes.len()).map(|i| self.saw[i]).collect();
        let own = |who: Who, base: u64| {
            self.nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.signer == who.signer())
                .fold(base, |view, (i, _)| view | self.saw[i])
        };
        let helpers = u8::try_from(
            self.nodes
                .iter()
                .filter(|n| {
                    matches!(n.action, Action::AddDevice { .. })
                        && matches!(Who::of(n.signer), Who::X | Who::Helper(_))
                })
                .count(),
        )
        .expect("few");
        let mut out = Vec::new();
        let mut actors: Vec<(Who, Vec<u64>)> = vec![
            (Who::P, vec![own(Who::P, self.saw[2]), all]),
            (Who::Q, vec![own(Who::Q, self.saw[2]), all]),
        ];
        let identity_own = own(Who::Identity, 0) & !1;
        let mut identity_views: Vec<u64> = any_one.iter().map(|v| v | identity_own).collect();
        identity_views.push(all);
        actors.push((Who::Identity, identity_views));
        let mut thief_views = any_one.clone();
        thief_views.push(all);
        actors.push((Who::X, thief_views.clone()));
        for k in 0..helpers {
            actors.push((Who::Helper(k), thief_views.clone()));
        }
        for (who, mut views) in actors {
            views.sort_unstable();
            views.dedup();
            for view in views {
                let state = states.entry(view).or_insert_with(|| {
                    let members: Vec<usize> = (0..self.nodes.len())
                        .filter(|&i| view & (1 << i) != 0)
                        .collect();
                    self.reference.state_of(&members)
                });
                if who != Who::Identity && !state.current.contains(&who.fingerprint()) {
                    continue;
                }
                for action in actions(who, state, helpers) {
                    out.push((who, view, action));
                }
            }
        }
        out
    }

    /// Checks the promises on the whole history.
    fn check(&mut self) {
        self.report.histories += 1;
        let members: Vec<usize> = (0..self.nodes.len()).collect();
        let state = self.reference.state_of(&members);
        // The graph, fed entry by entry, must agree with a reference, moved on and in full: the
        // feed checks both at each entry.
        let mut feed = Feed::default();
        for node in &self.nodes {
            feed.give(node.clone(), true);
        }
        assert!(feed.refused.is_empty(), "{:?}", feed.refused);
        let truth = Truth::of(self);
        let broken = truth.broken(self, &state);
        if broken.is_empty() {
            return;
        }
        let description = self.describe(&state);
        for name in broken {
            let entry = self.report.broken.entry(name).or_default();
            entry.0 += 1;
            if entry.1.is_empty() {
                entry.1.clone_from(&description);
            }
        }
    }

    fn describe(&self, state: &State) -> String {
        let mut out = String::from(", first:");
        for (i, node) in self.nodes.iter().enumerate() {
            let who = Who::of(node.signer).name();
            let what = match &node.action {
                Action::Create { .. } => "create P".to_owned(),
                Action::AddDevice { device, .. } => {
                    format!("adds {}", Who::of(Signer::Device(*device)).name())
                }
                Action::RemoveDevice {
                    device, cutoffs, ..
                } => format!(
                    "removes {} at {:?}",
                    Who::of(Signer::Device(*device)).name(),
                    cutoffs.values().map(|c| c.number).collect::<Vec<_>>()
                ),
                Action::Rotate { .. } => "rotates".to_owned(),
                Action::Reset { keep, .. } => format!(
                    "resets keeping {:?}",
                    keep.iter()
                        .map(|d| Who::of(Signer::Device(*d)).name())
                        .collect::<Vec<_>>()
                ),
            };
            let parents: Vec<usize> = self
                .heads(self.saw[i] & !(1 << i))
                .into_iter()
                .map(|p| p + 1)
                .collect();
            let _ = write!(out, "\n    e{} {who} {what} on {parents:?}", i + 1);
        }
        let name = |d: &Fingerprint| Who::of(Signer::Device(*d)).name();
        let index = |h: &Hash| self.nodes.iter().position(|n| n.hash == *h).unwrap() + 1;
        let _ = write!(
            out,
            "\n    current {:?}, removed {:?}, void {:?}, untrusted {:?}, cut-offs {:?}, \
             reset advised {}",
            state.current.iter().map(name).collect::<Vec<_>>(),
            state.removed.iter().map(name).collect::<Vec<_>>(),
            state.void.iter().map(index).collect::<Vec<_>>(),
            state.untrusted.iter().map(index).collect::<Vec<_>>(),
            state
                .cutoffs
                .iter()
                .map(|(id, c)| (Who::of(Signer::Device(id_to_fp(id))).name(), c.number))
                .collect::<Vec<_>>(),
            state.reset_advised
        );
        out
    }
}

fn id_to_fp(id: &DeviceId) -> Fingerprint {
    let mut fingerprint = [0xe7; 32];
    fingerprint[..16].copy_from_slice(id);
    fingerprint
}

/// The entries `who` may sign on a view whose state is `state`.
fn actions(who: Who, state: &State, helpers: u8) -> Vec<Action> {
    let mut out = Vec::new();
    let next_epoch = state.highest_epoch + 1;
    if who == Who::Identity {
        let known: Vec<Fingerprint> = [Who::P, Who::Q]
            .iter()
            .map(|w| w.fingerprint())
            .filter(|d| state.ever_added.contains(d))
            .collect();
        for mask in 1..(1_u32 << known.len()) {
            let keep: BTreeSet<Fingerprint> = (0..known.len())
                .filter(|&i| mask & (1 << i) != 0)
                .map(|i| known[i])
                .collect();
            let cutoffs = state
                .ever_added
                .iter()
                .filter(|d| !keep.contains(*d))
                .flat_map(|d| &state.known_ids[d])
                .map(|id| (*id, batch(id, 3)))
                .collect();
            out.push(Action::Reset {
                keep,
                cutoffs,
                epoch: next_epoch,
            });
        }
        return out;
    }
    let me = who.fingerprint();
    let thief = !who.honest();
    if thief && helpers < MAX_HELPERS {
        let device = Who::Helper(helpers).fingerprint();
        out.push(Action::AddDevice {
            device,
            ids: vec![id_of(&device)],
        });
    }
    for target in &state.current {
        let leaving = *target == me;
        let numbers: Vec<u64> = match (thief, leaving, who) {
            // A thief names no batch of another device, to set its writes aside, and a low
            // or a high cut-off of itself.
            (true, false, _) => vec![0],
            (true, true, _) => vec![0, 9],
            (false, true, _) => vec![7],
            (false, false, Who::P) => vec![5],
            (false, false, _) => vec![4],
        };
        for number in numbers {
            let cutoffs = state.known_ids[target]
                .iter()
                .map(|id| (*id, batch(id, number)))
                .collect();
            out.push(Action::RemoveDevice {
                device: *target,
                cutoffs,
                epoch: (!leaving).then_some(next_epoch),
            });
        }
    }
    out
}

/// The ground truth of a history: which entries are tainted.
struct Truth {
    tainted: Vec<bool>,
}

impl Truth {
    /// Taint, worked out from the honest signers outward. A removal of a device is a
    /// **witness** of what it saw if it is signed by another signer and not tainted: at first
    /// only honest signers' removals count, then also those of devices whose untainted add a
    /// witness let stand (a device X added before its removal, which the app was told of, is
    /// as current as any other), until nothing changes. So no device vouches for itself.
    fn of(search: &Search) -> Self {
        let nodes = &search.nodes;
        let saw = |p: usize, e: usize| search.saw[p] & (1 << e) != 0;
        // At first every entry of a device that is not honest is held tainted, so only honest
        // removals witness; each round can only clear taint.
        let mut tainted: Vec<bool> = nodes.iter().map(|n| !Who::of(n.signer).honest()).collect();
        loop {
            let witness = |r: usize, device: Fingerprint| {
                removes(search, r, device)
                    && nodes[r].signer != Signer::Device(device)
                    && !tainted[r]
            };
            let mut next = vec![false; nodes.len()];
            for e in 0..nodes.len() {
                let who = Who::of(nodes[e].signer);
                if who.honest() {
                    continue;
                }
                let device = who.fingerprint();
                let honest_removed = (0..nodes.len())
                    .any(|r| Who::of(nodes[r].signer).honest() && removes(search, r, device));
                let witnessed = (0..nodes.len()).any(|r| witness(r, device) && saw(r, e));
                let adds: Vec<usize> = (0..e)
                    .filter(|&a| saw(e, a) && nodes[a].action.added() == Some(&device))
                    .collect();
                let unfounded = !adds.is_empty() && adds.iter().all(|&a| next[a]);
                next[e] = (honest_removed && !witnessed) || unfounded;
            }
            if next == tainted {
                return Self { tainted };
            }
            tainted = next;
        }
    }

    /// The promises `state` breaks.
    #[allow(clippy::too_many_lines)] // one promise after another
    fn broken(&self, search: &Search, state: &State) -> Vec<&'static str> {
        let nodes = &search.nodes;
        let saw = |p: usize, e: usize| search.saw[p] & (1 << e) != 0;
        let hash = |i: usize| nodes[i].hash;
        let is_removal = |i: usize| matches!(nodes[i].action, Action::RemoveDevice { .. });
        let is_reset = |i: usize| matches!(nodes[i].action, Action::Reset { .. });
        let point = |i: usize| {
            (is_removal(i)
                && !state.void.contains(&hash(i))
                && !state.superseded.contains(&hash(i)))
                || (is_reset(i) && !state.superseded.contains(&hash(i)))
        };
        let named = |i: usize| -> BTreeMap<DeviceId, LastBatch> {
            match &nodes[i].action {
                Action::RemoveDevice { cutoffs, .. } | Action::Reset { cutoffs, .. } => {
                    cutoffs.clone()
                }
                _ => BTreeMap::new(),
            }
        };
        let points_of = |device: Fingerprint| -> Vec<usize> {
            (0..nodes.len())
                .filter(|&p| point(p) && removes(search, p, device))
                .collect()
        };
        let devices: BTreeSet<Fingerprint> = nodes
            .iter()
            .filter_map(|n| n.action.added().copied())
            .collect();
        let mut broken = Vec::new();
        let mut fail = |name: &'static str, failed: bool| {
            if failed && !broken.contains(&name) {
                broken.push(name);
            }
        };

        // A tainted entry counts for nothing: void, or a removal that is not trusted.
        for e in (0..nodes.len()).filter(|&e| self.tainted[e]) {
            let counts = if is_removal(e) {
                point(e) && !state.untrusted.contains(&hash(e))
            } else {
                !state.void.contains(&hash(e))
            };
            fail("taintedCountsForNothing", counts);
        }
        // No device is current whose every add is tainted.
        for device in &state.current {
            let adds: Vec<usize> = (0..nodes.len())
                .filter(|&a| nodes[a].action.added() == Some(device))
                .collect();
            fail(
                "taintedMakesNoDeviceCurrent",
                adds.iter().all(|&a| self.tainted[a]),
            );
        }
        // Cut-offs: never above what an untainted removal point names, and a cut-off's batch
        // is named by one.
        let untainted_points: Vec<usize> = (0..nodes.len())
            .filter(|&p| point(p) && !self.tainted[p])
            .collect();
        for &p in &untainted_points {
            for (id, last) in named(p) {
                let above = state
                    .cutoffs
                    .get(&id)
                    .is_some_and(|c| c.number > last.number);
                fail("cutoffNotAboveAnUntaintedRemoval", above);
            }
        }
        for (id, cutoff) in &state.cutoffs {
            if cutoff.number == 0 {
                continue;
            }
            for hash in &cutoff.hashes {
                let from_untainted = untainted_points.iter().any(|&p| {
                    named(p).get(id).is_some_and(|last| {
                        last.number == cutoff.number && last.hash == Some(*hash)
                    })
                });
                fail("cutoffHashFromAnUntaintedRemoval", !from_untainted);
            }
        }
        // A tainted removal that removes advises a reset.
        let tainted_point = (0..nodes.len()).any(|p| is_removal(p) && point(p) && self.tainted[p]);
        fail(
            "taintedRemovalAdvisesReset",
            tainted_point && !state.reset_advised,
        );
        // Without a reset advised, no removal point's cut-off is ignored.
        if !state.reset_advised {
            for (id, cutoff) in &state.cutoffs {
                let lowest = (0..nodes.len())
                    .filter(|&p| point(p))
                    .filter_map(|p| named(p).get(id).map(|last| last.number))
                    .min();
                if let Some(lowest) = lowest {
                    fail(
                        "noResetAdvisedMeansNoRemovalIgnored",
                        cutoff.number != lowest,
                    );
                }
            }
        }
        // No false alarm: with nothing tainted, and every removal point of a device seeing
        // every entry that device signed, every removal point is trusted.
        let any_tainted = self.tainted.iter().any(|&t| t);
        let race = (0..nodes.len()).any(|e| {
            matches!(nodes[e].signer, Signer::Device(signer)
                if points_of(signer).iter().any(|&q| q != e && !saw(q, e)))
        });
        if !any_tainted && !race {
            fail("noFalseAlarm", !state.untrusted.is_empty());
        }
        // A reset: what it did not see, from devices it did not keep or vouch for, is void.
        let resets: Vec<usize> = (0..nodes.len()).filter(|&z| is_reset(z)).collect();
        for &z in &resets {
            for e in 0..nodes.len() {
                let Signer::Device(signer) = nodes[e].signer else {
                    continue;
                };
                if saw(z, e) || saw(e, z) {
                    continue;
                }
                let brought_back = resets.iter().any(|&later| {
                    later != z
                        && saw(later, z)
                        && nodes[later].action.keeps(&signer)
                        && saw(later, e)
                });
                if !brought_back && !vouched(search, z, signer, e) {
                    fail(
                        "resetVoidsWhatItDidNotVouchFor",
                        !state.void.contains(&hash(e)),
                    );
                }
            }
        }
        // A reset that saw everything settles the list.
        let last = nodes.len() - 1;
        if is_reset(last) && (0..nodes.len()).all(|i| saw(last, i)) {
            let keep: BTreeSet<Fingerprint> = match &nodes[last].action {
                Action::Reset { keep, .. } => keep.clone(),
                _ => unreachable!(),
            };
            fail(
                "aResetThatSawEverythingSettles",
                state.current != keep || !state.untrusted.is_empty() || state.reset_advised,
            );
        }

        // Stated limits.
        // An honest device's leaving, whose only unseen removals are tainted.
        for (c, entry) in nodes.iter().enumerate() {
            let who = Who::of(entry.signer);
            if !(matches!(who, Who::P | Who::Q) && point(c)) {
                continue;
            }
            let device = who.fingerprint();
            if !removes(search, c, device) {
                continue;
            }
            let unseen: Vec<usize> = points_of(device)
                .into_iter()
                .filter(|&q| q != c && !saw(c, q))
                .collect();
            if !unseen.is_empty() && unseen.iter().all(|&q| self.tainted[q]) {
                fail(
                    "limitHonestLeavingKeptAgainstTaintedRemoval",
                    state.untrusted.contains(&hash(c)),
                );
            }
        }
        // A removed device's own cut-off is what untainted removals name, however it signs.
        for device in &devices {
            if Who::of(Signer::Device(*device)).honest() {
                continue;
            }
            let id = id_of(device);
            let lowest = untainted_points
                .iter()
                .filter_map(|&p| named(p).get(&id).map(|last| last.number))
                .min();
            if let (Some(lowest), Some(cutoff)) = (lowest, state.cutoffs.get(&id)) {
                fail(
                    "limitRemovedDeviceKeepsItsOwnCutoff",
                    cutoff.number < lowest,
                );
            }
        }
        broken
    }
}

/// Whether entry `r` removes `device`: a `removeDevice` of it, or a `reset` that knows it and
/// does not keep it.
fn removes(search: &Search, r: usize, device: Fingerprint) -> bool {
    match &search.nodes[r].action {
        Action::RemoveDevice { device: of, .. } => *of == device,
        Action::Reset { keep, .. } => !keep.contains(&device) && known_at(search, r, device),
        _ => false,
    }
}

/// Whether an entry `r` saw, other than itself, adds `device`.
fn known_at(search: &Search, r: usize, device: Fingerprint) -> bool {
    (0..r).any(|a| search.saw[r] & (1 << a) != 0 && search.nodes[a].action.added() == Some(&device))
}

/// Whether reset `z` vouches for `device` signing entry `e`, which `z` did not see: `z` keeps
/// it; or `z` did not know it, and an add of it that `e` saw and `z` did not is signed by the
/// identity or by a device `z` vouches for there.
fn vouched(search: &Search, z: usize, device: Fingerprint, e: usize) -> bool {
    if known_at(search, z, device) {
        return search.nodes[z].action.keeps(&device);
    }
    (0..e).any(|a| {
        search.saw[e] & (1 << a) != 0
            && search.saw[z] & (1 << a) == 0
            && search.nodes[a].action.added() == Some(&device)
            && match search.nodes[a].signer {
                Signer::Identity => true,
                Signer::Device(adder) => vouched(search, z, adder, a),
            }
    })
}

/// An entry of a scenario: who signs, on which entries (numbered from 1), and what.
enum What {
    Adds,
    Removes(Who, u64),
    Resets(&'static [Who]),
}

/// A scenario: its name, and each entry after the first three: who signs it, on which
/// entries, doing what.
type Scenario = (&'static str, &'static [(Who, &'static [usize], What)]);

/// The scenarios of the security review that led to these rules, each after the three first
/// entries (1 `create` P, 2 P adds X, 3 P adds Q), with the promises each must keep and the
/// stated limits it reaches.
const SCENARIOS: [Scenario; 10] = [
    // A helper X adds on old parents removes P and leaves cleanly, and X leaves on top.
    (
        "helper leaves cleanly",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::X, &[2], What::Adds),
            (Who::Helper(0), &[5], What::Removes(Who::P, 0)),
            (Who::Helper(0), &[6], What::Removes(Who::Helper(0), 9)),
            (Who::X, &[7], What::Removes(Who::X, 9)),
        ],
    ),
    (
        "helper stays",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::X, &[2], What::Adds),
            (Who::Helper(0), &[5], What::Removes(Who::P, 0)),
            (Who::X, &[6], What::Removes(Who::X, 9)),
        ],
    ),
    (
        "removed device leaves on top of its add",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::X, &[2], What::Adds),
            (Who::X, &[5], What::Removes(Who::X, 9)),
        ],
    ),
    (
        "helper leaves",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::X, &[2], What::Adds),
            (Who::Helper(0), &[5], What::Removes(Who::Helper(0), 9)),
        ],
    ),
    (
        "helper after a reset removes P",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::Identity, &[4], What::Resets(&[Who::P, Who::Q])),
            (Who::X, &[2], What::Adds),
            (Who::Helper(0), &[6], What::Removes(Who::P, 0)),
        ],
    ),
    (
        "helper after a reset adds a device",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::Identity, &[4], What::Resets(&[Who::P, Who::Q])),
            (Who::X, &[2], What::Adds),
            (Who::Helper(0), &[6], What::Adds),
        ],
    ),
    (
        "removed device removes a leaver and its remover",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::Q, &[4], What::Removes(Who::Q, 7)),
            (Who::X, &[3], What::Removes(Who::Q, 0)),
            (Who::X, &[6], What::Removes(Who::P, 0)),
        ],
    ),
    (
        "removed device removes its remover, which left",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::P, &[4], What::Removes(Who::P, 7)),
            (Who::X, &[3], What::Removes(Who::P, 0)),
        ],
    ),
    (
        "removed device removes its remover",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::X, &[3], What::Removes(Who::P, 0)),
        ],
    ),
    (
        "remover removed by another, removed device leaves",
        &[
            (Who::P, &[3], What::Removes(Who::X, 5)),
            (Who::X, &[3], What::Removes(Who::X, 9)),
            (Who::Q, &[3], What::Removes(Who::P, 4)),
        ],
    ),
];

#[test]
fn the_review_scenarios_keep_the_promises() {
    let mut broken_anywhere = Vec::new();
    for (name, steps) in SCENARIOS {
        let report = scenario(steps);
        println!("{name}: {:?}", report.broken.keys().collect::<Vec<_>>());
        for promise in &PROMISES[..MUST_HOLD] {
            if report.broken.contains_key(promise) {
                broken_anywhere.push((name, *promise));
            }
        }
    }
    assert!(broken_anywhere.is_empty(), "{broken_anywhere:?}");
}

/// Builds a scenario after the three first entries and checks it.
fn scenario(steps: &[(Who, &[usize], What)]) -> Report {
    let mut search = Search {
        reference: Reference::default(),
        nodes: Vec::new(),
        saw: Vec::new(),
        seen: HashSet::new(),
        report: Report::default(),
    };
    let p = Who::P.fingerprint();
    let create = Action::Create {
        device: p,
        ids: vec![id_of(&p)],
    };
    assert!(search.push(&[], Signer::Identity, create));
    for who in [Who::X, Who::Q] {
        let device = who.fingerprint();
        let last = search.nodes.len() - 1;
        let add = Action::AddDevice {
            device,
            ids: vec![id_of(&device)],
        };
        assert!(search.push(&[last], Who::P.signer(), add));
    }
    let mut helpers = 0;
    for (who, on, what) in steps {
        let parents: Vec<usize> = on.iter().map(|n| n - 1).collect();
        let view = parents.iter().fold(0, |view, &p| view | search.saw[p]);
        let members: Vec<usize> = (0..search.nodes.len())
            .filter(|&i| view & (1 << i) != 0)
            .collect();
        let state = search.reference.state_of(&members);
        let next_epoch = state.highest_epoch + 1;
        let action = match what {
            What::Adds => {
                let device = Who::Helper(helpers).fingerprint();
                helpers += 1;
                Action::AddDevice {
                    device,
                    ids: vec![id_of(&device)],
                }
            }
            What::Removes(target, number) => {
                let device = target.fingerprint();
                Action::RemoveDevice {
                    device,
                    cutoffs: state.known_ids[&device]
                        .iter()
                        .map(|id| (*id, batch(id, *number)))
                        .collect(),
                    epoch: (device != who.fingerprint()).then_some(next_epoch),
                }
            }
            What::Resets(keep) => {
                let keep: BTreeSet<Fingerprint> = keep.iter().map(|w| w.fingerprint()).collect();
                Action::Reset {
                    cutoffs: state
                        .ever_added
                        .iter()
                        .filter(|d| !keep.contains(*d))
                        .flat_map(|d| &state.known_ids[d])
                        .map(|id| (*id, batch(id, 3)))
                        .collect(),
                    keep,
                    epoch: next_epoch,
                }
            }
        };
        assert!(
            search.push(&parents, who.signer(), action),
            "a scenario entry is not authorised"
        );
    }
    search.check();
    search.report
}
