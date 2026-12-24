//! The frontier of a snapshot to make (`spec/sync.md` section 8.4, "Content"): batches that are
//! all stable.

use std::collections::BTreeMap;

use crate::device_list::{DeviceId, Hash};

/// What a snapshot frontier is chosen from.
#[derive(Debug)]
pub struct FrontierInputs<'a> {
    /// For each device id, the highest stable batch (8.2).
    pub stable: &'a BTreeMap<DeviceId, u64>,
    /// For each device id, the lowest number the frontier may name: the current snapshot's
    /// frontier, which the relay refuses to go below, and what a suspected fork asks for (8.4).
    pub floor: &'a BTreeMap<DeviceId, u64>,
    /// For each device id, the highest number the frontier may name: the highest batch the
    /// relay holds, which it refuses to go above (`gap`).
    pub ceiling: &'a BTreeMap<DeviceId, u64>,
}

/// Chooses a snapshot frontier: for each device id, the highest batch from the lowest it may
/// name up to its highest stable batch whose hash the device knows (`known(id, low, high)`
/// gives the highest number in `low..=high` whose hash it knows, with that hash). Every number
/// in that range is a snapshot frontier's (8.4): the higher, the more the snapshot covers.
///
/// `None` when there is none yet: a number the frontier must reach is not stable yet, or the
/// device knows no hash it could name for it.
pub fn choose_frontier(
    inputs: &FrontierInputs<'_>,
    known: impl Fn(DeviceId, u64, u64) -> Option<(u64, Hash)>,
) -> Option<BTreeMap<DeviceId, (u64, Hash)>> {
    let ids: std::collections::BTreeSet<DeviceId> = inputs
        .stable
        .keys()
        .chain(inputs.floor.keys())
        .copied()
        .collect();
    let mut frontier = BTreeMap::new();
    for id in ids {
        let low = inputs.floor.get(&id).copied().unwrap_or(0);
        let ceiling = inputs.ceiling.get(&id).copied().unwrap_or(0);
        let high = inputs.stable.get(&id).copied().unwrap_or(0).min(ceiling);
        if low > high {
            return None;
        }
        if high == 0 {
            continue;
        }
        match known(id, low.max(1), high) {
            Some(batch) => {
                frontier.insert(id, batch);
            }
            None if low > 0 => return None,
            None => {}
        }
    }
    Some(frontier)
}
