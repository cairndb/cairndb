//! The state of a set of entries (`spec/sync.md` sections 6.4 and 6.5) as the app and the rest
//! of sync read it.

use std::collections::{BTreeMap, BTreeSet};

use super::entry::{DeviceId, Fingerprint, Hash};

/// The state of a device list: a function of the set of entries held, whatever order they came
/// in. [`DeviceList::state`](crate::DeviceList::state) gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub(crate) current: BTreeSet<Fingerprint>,
    pub(crate) removed: BTreeSet<Fingerprint>,
    pub(crate) void: BTreeSet<Hash>,
    pub(crate) ids: BTreeMap<Fingerprint, Vec<DeviceId>>,
    pub(crate) cutoffs: BTreeMap<DeviceId, Cutoff>,
    pub(crate) unfounded: BTreeSet<DeviceId>,
    pub(crate) superseded: BTreeSet<Hash>,
    pub(crate) untrusted: BTreeSet<Hash>,
    pub(crate) epoch: Option<Epoch>,
    pub(crate) needs_rotation: bool,
    pub(crate) needs_reset: bool,
    pub(crate) reset_advised: bool,
    pub(crate) added_by_removed: BTreeMap<Fingerprint, BTreeSet<Fingerprint>>,
    pub(crate) heads: BTreeSet<Hash>,
    // What authorisation reads (6.3), not part of what the app sees.
    pub(crate) ever_added: BTreeSet<Fingerprint>,
    pub(crate) known_ids: BTreeMap<Fingerprint, BTreeSet<DeviceId>>,
    pub(crate) highest_epoch: u32,
    // What moving the state on by one entry reads (`graph/step.rs`): the devices that some
    // reset knows and does not keep and no reset that saw it keeps, whose entries that saw every
    // reset are void (6.4 step 2); and, over the adds that are not void, the devices each
    // device added, and the devices that added each device.
    pub(crate) doomed: BTreeSet<Fingerprint>,
    pub(crate) added_live_by: BTreeMap<Fingerprint, BTreeSet<Fingerprint>>,
    pub(crate) adders: BTreeMap<Fingerprint, BTreeSet<Fingerprint>>,
    // How many entries the set has, how many of them are removals or resets, and the highest
    // epoch of an epoch entry that is not void.
    pub(crate) size: usize,
    pub(crate) removals: usize,
    pub(crate) top_epoch: u32,
    pub(crate) members: Members,
}

/// The entries of a set, by their place in the graph (`graph.rs`): one bit per entry held, so
/// that the graph finds at once which entries a set lacks.
#[derive(Clone, Default)]
pub(crate) struct Members(Vec<u64>);

impl std::fmt::Debug for Members {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count: u32 = self.0.iter().map(|word| word.count_ones()).sum();
        write!(f, "Members({count} entries)")
    }
}

impl Members {
    pub(crate) fn insert(&mut self, i: usize) {
        if self.0.len() <= i / 64 {
            self.0.resize(i / 64 + 1, 0);
        }
        self.0[i / 64] |= 1 << (i % 64);
    }

    pub(crate) fn remove(&mut self, i: usize) {
        if let Some(word) = self.0.get_mut(i / 64) {
            *word &= !(1 << (i % 64));
        }
    }

    pub(crate) fn contains(&self, i: usize) -> bool {
        self.0
            .get(i / 64)
            .is_some_and(|word| word & (1 << (i % 64)) != 0)
    }
}

impl PartialEq for Members {
    fn eq(&self, other: &Self) -> bool {
        let (short, long) = if self.0.len() <= other.0.len() {
            (&self.0, &other.0)
        } else {
            (&other.0, &self.0)
        };
        long[..short.len()] == short[..] && long[short.len()..].iter().all(|&word| word == 0)
    }
}

impl Eq for Members {}

/// The current epoch (6.5): its number, and the entry whose key it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Epoch {
    /// The epoch's number.
    pub number: u32,
    /// The hash of the safe epoch entry, of that number, whose hash is lowest.
    pub entry: Hash,
}

/// The cut-off of a removed device's id (6.4 step 8, 6.6): the batches of that id accepted are
/// those up to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cutoff {
    /// The lowest batch number that trusted removal points name; 0 for none.
    pub number: u64,
    /// The hashes they name at that number: none for number 0, one, or several when the cut-off
    /// is disputed (the removed device's keys signed two histories).
    pub hashes: Vec<Hash>,
}

impl Cutoff {
    /// Whether trusted removal points name the number with different hashes.
    #[must_use]
    pub fn is_disputed(&self) -> bool {
        self.hashes.len() > 1
    }
}

impl State {
    /// The current devices, by fingerprint.
    #[must_use]
    pub fn current(&self) -> &BTreeSet<Fingerprint> {
        &self.current
    }

    /// The removed devices, by fingerprint.
    #[must_use]
    pub fn removed(&self) -> &BTreeSet<Fingerprint> {
        &self.removed
    }

    /// Whether `device` is current.
    #[must_use]
    pub fn is_current(&self, device: &Fingerprint) -> bool {
        self.current.contains(device)
    }

    /// The void entries (6.4 steps 2 and 6): they count for nothing.
    #[must_use]
    pub fn void(&self) -> &BTreeSet<Hash> {
        &self.void
    }

    /// The device ids of each current device, sorted.
    #[must_use]
    pub fn current_device_ids(&self) -> &BTreeMap<Fingerprint, Vec<DeviceId>> {
        &self.ids
    }

    /// The device ids of every device an entry adds, void or not, current or removed.
    #[must_use]
    pub fn known_device_ids(&self) -> &BTreeMap<Fingerprint, BTreeSet<DeviceId>> {
        &self.known_ids
    }

    /// The highest epoch of any entry held, void or not (6.3): the next epoch entry starts the
    /// one after it.
    #[must_use]
    pub fn highest_epoch(&self) -> u32 {
        self.highest_epoch
    }

    /// The cut-off of each device id of the removed devices.
    #[must_use]
    pub fn cutoffs(&self) -> &BTreeMap<DeviceId, Cutoff> {
        &self.cutoffs
    }

    /// The device ids of the removed devices that no add that stands adds and no reset keeps
    /// (6.4 steps 4 and 5): a removed device can make any number of them on old parents.
    #[must_use]
    pub fn unfounded(&self) -> &BTreeSet<DeviceId> {
        &self.unfounded
    }

    /// The removals and resets that a later reset saw (6.4 step 1).
    #[must_use]
    pub fn superseded(&self) -> &BTreeSet<Hash> {
        &self.superseded
    }

    /// The removal points whose cut-offs do not count (6.4 step 8).
    #[must_use]
    pub fn untrusted(&self) -> &BTreeSet<Hash> {
        &self.untrusted
    }

    /// The current epoch, or none when the list needs a rotation or holds no entry (6.5).
    #[must_use]
    pub fn epoch(&self) -> Option<Epoch> {
        self.epoch
    }

    /// Whether no epoch entry of the highest epoch saw every removal point: no new batch is
    /// sealed until a current device adds a `rotate` that does (6.5).
    #[must_use]
    pub fn needs_rotation(&self) -> bool {
        self.needs_rotation
    }

    /// Whether no device is current: only the identity can act, with a reset (6.5, `needsReset`).
    #[must_use]
    pub fn needs_reset(&self) -> bool {
        self.needs_reset
    }

    /// Whether some removal point is not trusted or a cut-off is disputed, so only a reset
    /// settles the cut-offs (6.4 step 9, `resetAdvised`).
    #[must_use]
    pub fn reset_advised(&self) -> bool {
        self.reset_advised
    }

    /// For each removed device, the current devices it added in entries that a removal saw: the
    /// app decides whether to offer removing them (6.4, section 15).
    #[must_use]
    pub fn added_by_removed(&self) -> &BTreeMap<Fingerprint, BTreeSet<Fingerprint>> {
        &self.added_by_removed
    }

    /// The heads of the list: the entries no entry names as a parent, sorted by hash.
    #[must_use]
    pub fn heads(&self) -> &BTreeSet<Hash> {
        &self.heads
    }

    /// Whether a snapshot signed by `signer` counts as far as the device list decides (8.4,
    /// "Counts"): while its signer is current in this state. It also counts only once the device
    /// holds every batch its frontier names, which the caller checks.
    #[must_use]
    pub fn snapshot_signer_counts(&self, signer: &Fingerprint) -> bool {
        self.is_current(signer)
    }
}
