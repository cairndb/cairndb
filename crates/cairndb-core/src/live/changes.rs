//! The changes between two results of a live query: records added, removed, moved and changed
//! (`spec/query.md` section 11).

use std::collections::BTreeMap;

use crate::value::Record;

/// One change between two results of a live `find` or `findOne`.
///
/// The changes of an update turn the previous result into the new one exactly:
///
/// 1. take out every [`Removed`](LiveChange::Removed) and [`Moved`](LiveChange::Moved) record;
///    the records left keep their order;
/// 2. put every [`Added`](LiveChange::Added) and [`Moved`](LiveChange::Moved) record in at its new
///    index, from the lowest index to the highest;
/// 3. replace every [`Changed`](LiveChange::Changed) record at its new index.
///
/// As few records as possible are listed as moved.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveChange {
    /// A record that is in the new result and was not in the previous one.
    Added {
        /// Its index in the new result.
        index: usize,
        /// The record.
        record: Record,
    },
    /// A record that was in the previous result and is not in the new one.
    Removed {
        /// Its index in the previous result.
        index: usize,
        /// Its primary key.
        key: String,
    },
    /// A record in both results whose place changed relative to the others.
    Moved {
        /// Its primary key.
        key: String,
        /// Its index in the previous result.
        from: usize,
        /// Its index in the new result.
        to: usize,
    },
    /// A record in both results whose values or conflicts changed.
    Changed {
        /// Its index in the new result.
        index: usize,
        /// The record as it is now.
        record: Record,
    },
}

impl LiveChange {
    /// The changes that turn `old` into `new`, in the order: removed, added, moved, changed, each
    /// by index (`spec/query.md` section 11). As few records as can be are moved: those outside
    /// one longest run that keeps its order. A binding that has a live query's last result, and a
    /// new one, gets the changes between them from here.
    #[must_use]
    pub fn between(old: &[Record], new: &[Record]) -> Vec<LiveChange> {
        let old_index: BTreeMap<&str, usize> = old
            .iter()
            .enumerate()
            .map(|(i, r)| (r.key.as_str(), i))
            .collect();
        let new_keys: BTreeMap<&str, usize> = new
            .iter()
            .enumerate()
            .map(|(i, r)| (r.key.as_str(), i))
            .collect();
        let mut changes: Vec<LiveChange> = old
            .iter()
            .enumerate()
            .filter(|(_, r)| !new_keys.contains_key(r.key.as_str()))
            .map(|(index, r)| LiveChange::Removed {
                index,
                key: r.key.clone(),
            })
            .collect();
        // The records in both, in the new order, with their old index.
        let mut kept = Vec::new();
        for (index, record) in new.iter().enumerate() {
            match old_index.get(record.key.as_str()) {
                Some(&from) => kept.push((index, from)),
                None => changes.push(LiveChange::Added {
                    index,
                    record: record.clone(),
                }),
            }
        }
        let olds: Vec<usize> = kept.iter().map(|&(_, from)| from).collect();
        let stays = longest_increasing(&olds);
        for (n, &(to, from)) in kept.iter().enumerate() {
            if !stays[n] {
                changes.push(LiveChange::Moved {
                    key: new[to].key.clone(),
                    from,
                    to,
                });
            }
        }
        for &(to, from) in &kept {
            if old[from] != new[to] {
                changes.push(LiveChange::Changed {
                    index: to,
                    record: new[to].clone(),
                });
            }
        }
        changes
    }
}

/// Marks the items of one longest strictly increasing subsequence of `items`.
fn longest_increasing(items: &[usize]) -> Vec<bool> {
    // `tails[k]`: the position of the smallest last item of an increasing run of length k + 1.
    let mut tails: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = vec![None; items.len()];
    for (i, &item) in items.iter().enumerate() {
        let k = tails.partition_point(|&t| items[t] < item);
        before[i] = k.checked_sub(1).map(|j| tails[j]);
        if k == tails.len() {
            tails.push(i);
        } else {
            tails[k] = i;
        }
    }
    let mut marks = vec![false; items.len()];
    let mut at = tails.last().copied();
    while let Some(i) = at {
        marks[i] = true;
        at = before[i];
    }
    marks
}

/// Applies `changes` to `old` by the steps of [`LiveChange`]. Used by tests to check that the
/// changes describe the difference exactly.
#[cfg(test)]
pub(crate) fn apply(old: &[Record], changes: &[LiveChange]) -> Vec<Record> {
    use std::collections::BTreeSet;
    let mut out_keys = BTreeSet::new();
    let mut inserts = Vec::new();
    for change in changes {
        match change {
            LiveChange::Removed { key, .. } => {
                out_keys.insert(key.clone());
            }
            LiveChange::Moved { key, from, to } => {
                out_keys.insert(key.clone());
                inserts.push((*to, old[*from].clone()));
            }
            LiveChange::Added { index, record } => inserts.push((*index, record.clone())),
            LiveChange::Changed { .. } => {}
        }
    }
    let mut list: Vec<Record> = old
        .iter()
        .filter(|r| !out_keys.contains(&r.key))
        .cloned()
        .collect();
    inserts.sort_by_key(|(index, _)| *index);
    for (index, record) in inserts {
        list.insert(index, record);
    }
    for change in changes {
        if let LiveChange::Changed { index, record } = change {
            list[*index] = record.clone();
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{LiveChange, apply, longest_increasing};
    use crate::value::{Record, Value};

    fn record(key: &str, n: i64) -> Record {
        Record {
            key: key.to_owned(),
            values: BTreeMap::from([("n".to_owned(), Value::Integer(n))]),
            in_conflict: false,
            conflicts: None,
        }
    }

    fn list(items: &[(&str, i64)]) -> Vec<Record> {
        items.iter().map(|&(k, n)| record(k, n)).collect()
    }

    #[test]
    fn longest_run() {
        assert_eq!(
            longest_increasing(&[3, 0, 1, 4, 2]),
            [false, true, true, false, true]
        );
        assert_eq!(longest_increasing(&[]), Vec::<bool>::new());
    }

    #[test]
    fn one_insert_at_the_top_moves_nothing() {
        let old = list(&[("a", 1), ("b", 1), ("c", 1)]);
        let new = list(&[("z", 1), ("a", 1), ("b", 1), ("c", 1)]);
        let changes = LiveChange::between(&old, &new);
        assert_eq!(
            changes,
            [LiveChange::Added {
                index: 0,
                record: record("z", 1)
            }]
        );
        assert_eq!(apply(&old, &changes), new);
    }

    #[test]
    fn every_kind_at_once() {
        let old = list(&[("a", 1), ("b", 1), ("c", 1), ("d", 1)]);
        let new = list(&[("d", 1), ("e", 1), ("a", 2), ("c", 1)]);
        let changes = LiveChange::between(&old, &new);
        assert_eq!(
            changes,
            [
                LiveChange::Removed {
                    index: 1,
                    key: "b".into()
                },
                LiveChange::Added {
                    index: 1,
                    record: record("e", 1)
                },
                LiveChange::Moved {
                    key: "d".into(),
                    from: 3,
                    to: 0
                },
                LiveChange::Changed {
                    index: 2,
                    record: record("a", 2)
                },
            ]
        );
        assert_eq!(apply(&old, &changes), new);
    }

    #[test]
    fn reversed() {
        let old = list(&[("a", 1), ("b", 1), ("c", 1), ("d", 1)]);
        let new = list(&[("d", 1), ("c", 1), ("b", 1), ("a", 1)]);
        let changes = LiveChange::between(&old, &new);
        assert_eq!(changes.len(), 3);
        assert_eq!(apply(&old, &changes), new);
    }
}
