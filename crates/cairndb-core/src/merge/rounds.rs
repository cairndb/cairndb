//! The current versions of one field at each earlier round of a conflict (`spec/merge-rules.md`
//! section 6.2).
//!
//! The base of a conflict is the field's value counted with only the writes every current
//! version saw. Where those are in conflict too, that value has a base of its own, and so on: a
//! field two devices changed at the same time round after round has as many bases inside one
//! another as rounds. Finding each round's versions among all the field's writes again would
//! take the square of the rounds, so [`Rounds`] reads what the writes saw once.

use std::collections::{BTreeMap, HashSet};

use crate::merge::record_log::{Prefix, RecordLog};
use crate::sort::sort;

/// Some of a record's writes, made ready to find which of those up to a point no other of them
/// saw.
pub(crate) struct Rounds {
    /// The writes of each device, by write number: (number, index into the record's writes).
    by_device: BTreeMap<i64, Vec<(i64, usize)>>,
    /// What each device's writes saw of each other device in `by_device`: (number of the write,
    /// the highest number it or an earlier one of its device saw), only where that grows. So
    /// it is no longer than the writes' vectors.
    saw: BTreeMap<i64, BTreeMap<i64, Vec<(i64, i64)>>>,
}

impl Rounds {
    pub fn new(log: &RecordLog, writes: &[usize]) -> Self {
        let mut by_device: BTreeMap<i64, Vec<(i64, usize)>> = BTreeMap::new();
        for &w in writes {
            let write = &log.writes[w];
            by_device
                .entry(write.dev)
                .or_default()
                .push((write.number, w));
        }
        let mut saw: BTreeMap<i64, BTreeMap<i64, Vec<(i64, i64)>>> = BTreeMap::new();
        // A transaction's writes share its vector: it is read once.
        let mut read: HashSet<i64> = HashSet::new();
        for (&dev, writes) in &mut by_device {
            sort(writes);
            for &(number, w) in writes.iter() {
                if !read.insert(log.writes[w].txn) {
                    continue;
                }
                for (other, held) in log.saw_of_others(w) {
                    let steps = saw.entry(dev).or_default().entry(other).or_default();
                    if steps.last().is_none_or(|&(_, before)| held > before) {
                        steps.push((number, held));
                    }
                }
            }
        }
        for others in saw.values_mut() {
            others.retain(|other, _| by_device.contains_key(other));
        }
        Self { by_device, saw }
    }

    /// The writes up to `within` that no other write up to it saw, in write order: what
    /// [`RecordLog::unseen`] gives for them.
    pub fn current(&self, within: &Prefix) -> Vec<usize> {
        // A device's write saw its earlier ones, so only its last can be unseen.
        let last: BTreeMap<i64, (i64, usize)> = self
            .by_device
            .iter()
            .filter_map(|(&dev, writes)| {
                let up_to = within.up_to(dev);
                let count = writes.partition_point(|&(number, _)| number <= up_to);
                Some((dev, *writes.get(count.checked_sub(1)?)?))
            })
            .collect();
        let mut seen: HashSet<i64> = HashSet::new();
        for (dev, &(number, _)) in &last {
            for (other, steps) in self.saw.get(dev).into_iter().flatten() {
                let count = steps.partition_point(|&(by, _)| by <= number);
                let held = count.checked_sub(1).map_or(0, |i| steps[i].1);
                if last.get(other).is_some_and(|&(n, _)| n <= held) {
                    seen.insert(*other);
                }
            }
        }
        let mut current: Vec<usize> = last
            .iter()
            .filter(|(dev, _)| !seen.contains(dev))
            .map(|(_, &(_, w))| w)
            .collect();
        current.sort_unstable();
        current
    }
}
