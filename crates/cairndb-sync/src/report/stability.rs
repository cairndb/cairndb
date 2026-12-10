//! Stability (`spec/sync.md` section 8.2): from the reports a device keeps, which of them are
//! settled and which batches every current device holds. Pure functions over the reports'
//! `held` numbers and the device list's state.

use std::collections::{BTreeMap, BTreeSet};

use crate::device_list::{DeviceId, DeviceList, Fingerprint, State};

use super::format::Content;

/// What a device learns from the reports it keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stability<D, I> {
    /// For each device id, `F[i]`: the lowest, over the current devices, of the highest number
    /// their reports hold of it (0 for a device with none).
    pub held_by_all: BTreeMap<I, u64>,
    /// For each current device, whether each of its reports, in the order given, is settled:
    /// every current device holds everything that device had sealed when it reported.
    pub settled: BTreeMap<D, Vec<bool>>,
    /// For each device id, the highest batch number that is stable: every current device has a
    /// settled report holding it, and the removed devices' batches up to their cut-offs are held
    /// by every current device. 0 when none is.
    pub stable: BTreeMap<I, u64>,
}

/// Computes stability (8.2).
///
/// - `own_ids`: the current devices and their own device ids.
/// - `removed_cutoffs`: the cut-off number of each device id of a removed device.
/// - `reports`: each current device's usable reports (valid, and whose `heads` the device
///   holds all of), their `held` numbers only. A device with no entry has none.
///
/// The ids it answers for are those of the devices, of the cut-offs and of the reports.
#[must_use]
pub fn stability<D: Ord + Clone, I: Ord + Clone>(
    own_ids: &BTreeMap<D, Vec<I>>,
    removed_cutoffs: &BTreeMap<I, u64>,
    reports: &BTreeMap<D, Vec<BTreeMap<I, u64>>>,
) -> Stability<D, I> {
    let no_reports = Vec::new();
    let reports_of = |device: &D| reports.get(device).unwrap_or(&no_reports);
    let ids: BTreeSet<I> = own_ids
        .values()
        .flatten()
        .chain(removed_cutoffs.keys())
        .chain(reports.values().flatten().flat_map(BTreeMap::keys))
        .cloned()
        .collect();
    let held = |report: &BTreeMap<I, u64>, id: &I| report.get(id).copied().unwrap_or(0);

    let held_by_all: BTreeMap<I, u64> = ids
        .iter()
        .map(|id| {
            let lowest = own_ids
                .keys()
                .map(|device| {
                    reports_of(device)
                        .iter()
                        .map(|report| held(report, id))
                        .max()
                        .unwrap_or(0)
                })
                .min()
                .unwrap_or(0);
            (id.clone(), lowest)
        })
        .collect();

    let settled: BTreeMap<D, Vec<bool>> = own_ids
        .iter()
        .map(|(device, own)| {
            let settled = reports_of(device)
                .iter()
                .map(|report| own.iter().all(|j| held_by_all[j] >= held(report, j)))
                .collect();
            (device.clone(), settled)
        })
        .collect();

    let cutoffs_held = removed_cutoffs
        .iter()
        .all(|(id, cutoff)| held_by_all[id] >= *cutoff);
    let stable = ids
        .iter()
        .map(|id| {
            let stable = if cutoffs_held && !own_ids.is_empty() {
                own_ids
                    .keys()
                    .map(|device| {
                        reports_of(device)
                            .iter()
                            .zip(&settled[device])
                            .filter(|(_, settled)| **settled)
                            .map(|(report, _)| held(report, id))
                            .max()
                            .unwrap_or(0)
                    })
                    .min()
                    .unwrap_or(0)
            } else {
                0
            };
            (id.clone(), stable)
        })
        .collect();

    Stability {
        held_by_all,
        settled,
        stable,
    }
}

/// The current devices of a device list's state and their own device ids, and the cut-offs of
/// the removed devices' ids: the first two inputs of [`stability`].
#[must_use]
pub fn devices_of(
    state: &State,
) -> (
    BTreeMap<Fingerprint, Vec<DeviceId>>,
    BTreeMap<DeviceId, u64>,
) {
    (
        state.current_device_ids().clone(),
        state
            .cutoffs()
            .iter()
            .map(|(id, cutoff)| (*id, cutoff.number))
            .collect(),
    )
}

/// Whether a report is usable for stability: the device holds every head of the device list it
/// names, so it knows every device the report's device knew (8.2). One that is not waits until
/// the device has fetched those entries (6.8).
#[must_use]
pub fn is_usable(content: &Content, list: &DeviceList) -> bool {
    content.heads.iter().all(|head| list.entry(head).is_some())
}
