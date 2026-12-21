//! The uploads that failed (`spec/sync.md` section 7.10, "Uploading"): each waits, and goes behind
//! those that failed before it, so that however many keep failing, each other one has its turn.

use std::collections::{BTreeMap, BTreeSet};

/// An upload: its address and its length.
type Upload = ([u8; 32], u64);

#[derive(Clone, Copy, Debug)]
struct Retry {
    /// It waits until then, if it waits.
    at: Option<u64>,
    turn: u64,
}

/// The uploads that failed since they were last whole at the relay.
#[derive(Debug, Default)]
pub(super) struct Retries {
    failed: BTreeMap<[u8; 32], Retry>,
    last_turn: u64,
}

impl Retries {
    /// The upload at `address` failed: it goes behind every other, and waits until `at`.
    pub(super) fn failed(&mut self, address: [u8; 32], at: Option<u64>) {
        self.last_turn += 1;
        let turn = self.last_turn;
        self.failed.insert(address, Retry { at, turn });
    }

    /// The upload at `address` is over.
    pub(super) fn over(&mut self, address: &[u8; 32]) {
        self.failed.remove(address);
    }

    pub(super) fn len(&self) -> usize {
        self.failed.len()
    }

    /// The next of `uploads`, which are oldest first, but for those in `skipped`: the oldest
    /// that did not fail, then the one that failed longest ago, if it waits no more.
    pub(super) fn next(&self, uploads: &[Upload], skipped: &BTreeSet<[u8; 32]>) -> Option<Upload> {
        let mut open = uploads.iter().filter(|(at, _)| !skipped.contains(at));
        open.clone()
            .find(|(address, _)| !self.failed.contains_key(address))
            .or_else(|| {
                let turn = |(address, _): &&Upload| self.failed.get(address).map(|r| r.turn);
                let waits = |address| self.failed.get(address).is_some_and(|r| r.at.is_some());
                open.by_ref()
                    .filter(|(address, _)| !waits(address))
                    .min_by_key(turn)
            })
            .copied()
    }

    /// `uploads` are all there are: what else failed is forgotten.
    pub(super) fn keep(&mut self, uploads: &[Upload]) {
        self.failed
            .retain(|address, _| uploads.iter().any(|(at, _)| at == address));
    }

    /// The waits over by `now` end.
    pub(super) fn time(&mut self, now: u64) {
        for retry in self.failed.values_mut() {
            retry.at = retry.at.filter(|at| *at > now);
        }
    }

    /// Every wait ends now. Each keeps its turn.
    pub(super) fn try_again(&mut self) {
        self.time(u64::MAX);
    }

    /// When the next wait ends.
    pub(super) fn wakes_at(&self) -> Option<u64> {
        self.failed.values().filter_map(|retry| retry.at).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two that keep failing do not keep the third away, even if every wait ends at once.
    #[test]
    fn each_upload_has_its_turn() {
        let uploads = [([1; 32], 10), ([2; 32], 10), ([3; 32], 10)];
        let none = BTreeSet::new();
        let mut retries = Retries::default();
        for n in [0, 1, 2, 0, 1, 2, 0] {
            let next = retries.next(&uploads, &none);
            assert_eq!(next, Some(uploads[n]));
            retries.failed(uploads[n].0, Some(60));
            retries.try_again();
        }
        retries.failed(uploads[1].0, Some(60));
        assert_eq!(retries.wakes_at(), Some(60));
        assert_eq!(retries.next(&uploads, &none), Some(uploads[2]));
        let skipped = BTreeSet::from([uploads[2].0]);
        assert_eq!(retries.next(&uploads, &skipped), Some(uploads[0]));
        retries.keep(&uploads[1..]);
        assert_eq!(retries.next(&uploads, &none), Some(uploads[0]), "it is new");
        retries.over(&uploads[2].0);
        assert_eq!(retries.len(), 1);
    }
}
