//! Sorting lists with one sort for every type.
//!
//! The standard sort is compiled again for each type it sorts: 2 to 4 KB each in the
//! WebAssembly file, which apps download. These sort the items' indices, always the same type,
//! and then put the items in place. Use them for lists of the core's own types; a list of plain
//! numbers is as well sorted by its own `sort_unstable`.

use std::cmp::Ordering;

/// Sorts `items` as [`slice::sort`] does.
pub(crate) fn sort<T: Ord>(items: &mut [T]) {
    sort_by(items, T::cmp);
}

/// Sorts `items` as [`slice::sort_by_key`] does.
pub(crate) fn sort_by_key<T, K: Ord>(items: &mut [T], key: impl Fn(&T) -> K) {
    sort_by(items, |a, b| key(a).cmp(&key(b)));
}

/// Sorts `items` as [`slice::sort_by`] does: equal ones keep their order.
pub(crate) fn sort_by<T>(items: &mut [T], compare: impl Fn(&T, &T) -> Ordering) {
    if items.len() < 2 {
        return;
    }
    let mut places = places(items.len(), &|a, b| compare(&items[a], &items[b]));
    for i in 0..items.len() {
        // Each swap puts one item in its place, so there is at most one for each item.
        while places[i] != i {
            let place = places[i];
            items.swap(i, place);
            places.swap(i, place);
        }
    }
}

/// The place of each of `count` items once sorted; `compare` takes two of their indices.
fn places(count: usize, compare: &dyn Fn(usize, usize) -> Ordering) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by(|&a, &b| compare(a, b));
    let mut places = vec![0; count];
    for (place, &item) in order.iter().enumerate() {
        places[item] = place;
    }
    places
}

#[cfg(test)]
mod tests {
    use super::{sort, sort_by_key};
    use crate::test_random::Random;

    #[test]
    fn lists_sort_as_the_standard_sort_does() {
        let mut rng = Random(7);
        for length in (0..40).chain([1_000]) {
            // Few keys, so that many are equal; the index tells equal ones apart.
            let list: Vec<(usize, usize)> = (0..length).map(|i| (rng.below(9), i)).rev().collect();
            let (mut ours, mut theirs) = (list.clone(), list.clone());
            sort_by_key(&mut ours, |item| item.0);
            theirs.sort_by_key(|item| item.0);
            assert_eq!(ours, theirs, "{list:?}");
            sort(&mut ours);
            theirs.sort_unstable();
            assert_eq!(ours, theirs, "{list:?}");
        }
    }
}
