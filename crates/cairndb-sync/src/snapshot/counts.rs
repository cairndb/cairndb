//! Which snapshots count (`spec/sync.md` section 8.4, "Counts").

use std::collections::BTreeMap;

use crate::batch::HeldBatches;
use crate::device_list::{DeviceId, Fingerprint, State};

use super::header::Frontier;

/// What a device holds of the batches a frontier names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontierHeld {
    /// Every batch it names, each with the hash named.
    All,
    /// Not yet every batch it names: the snapshot counts once they arrive.
    Missing,
    /// A batch at a number it names, under another hash: the relay shows this device another
    /// history than it showed the signer (`forkSuspected`), and the snapshot never counts here.
    Differs,
}

/// What the device holds of the batches `frontier` names.
#[must_use]
pub fn frontier_held(frontier: &Frontier, held: &dyn HeldBatches) -> FrontierHeld {
    let mut missing = false;
    for (id, (number, hash)) in frontier {
        match held.link(id, *number) {
            Some(link) if link.hash == *hash => {}
            Some(_) => return FrontierHeld::Differs,
            None => missing = true,
        }
    }
    if missing {
        FrontierHeld::Missing
    } else {
        FrontierHeld::All
    }
}

/// Whether a snapshot signed by `signer`, whose signature checked with the signer's keys,
/// counts on a device whose device list has `state` and which holds `held`: its signer is
/// current in that state, and the device holds every batch its frontier names, with the hash
/// named (taken in, or named by the snapshot it started from). A snapshot whose signer is
/// removed stops counting, and so does one whose frontier lies above a cut-off, while it does:
/// the batches between are set aside on every device, so its content holds what does not count.
#[must_use]
pub fn counts(
    signer: &Fingerprint,
    frontier: &Frontier,
    state: &State,
    held: &dyn HeldBatches,
) -> bool {
    let cutoffs = state.cutoffs();
    let is_cut = |(id, (number, _)): (&DeviceId, &(u64, _))| {
        cutoffs
            .get(id)
            .is_some_and(|cutoff| cutoff.number < *number)
    };
    state.snapshot_signer_counts(signer)
        && !frontier.iter().any(is_cut)
        && frontier_held(frontier, held) == FrontierHeld::All
}

/// The last write number of each batch `frontier` names, from the batches held: what
/// the content of a snapshot at `frontier` covers. `None` if a batch is not held, or held under
/// another hash.
#[must_use]
pub fn frontier_writes(
    frontier: &Frontier,
    held: &dyn HeldBatches,
) -> Option<BTreeMap<DeviceId, u64>> {
    frontier
        .iter()
        .map(|(id, (number, hash))| {
            let link = held.link(id, *number).filter(|link| link.hash == *hash)?;
            Some((*id, link.last_write))
        })
        .collect()
}
