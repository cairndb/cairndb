//! The uploads that failed (`spec/sync.md` section 7.10, "Uploading"): each waits, and goes behind
//! those that failed before it, so that however many keep failing, each other one has its turn.

use std::collections::{BTreeMap, BTreeSet};

use super::schedule::MAX_REFUSALS;

/// An upload: its address and its length.
type Upload = ([u8; 32], u64);

/// What an upload that failed waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// Nothing: it goes when it is its turn.
    Over,
    /// This time.
    Until(u64),
    /// Sync to start again, or the app to ask for an exchange: it is too large for the relay.
    Asked,
}

#[derive(Clone, Copy, Debug)]
struct Retry {
    wait: Wait,
    turn: u64,
}

/// The uploads that failed since they were last whole at the relay.
#[derive(Debug, Default)]
pub(super) struct Retries {
    failed: BTreeMap<[u8; 32], Retry>,
    last_turn: u64,
    /// The uploads refused in a row, each once: one that keeps being refused holds no other.
    refusals: BTreeSet<[u8; 32]>,
}

impl Retries {
    /// The upload at `address` failed: it goes behind every other, and waits until `at`.
    pub(super) fn failed(&mut self, address: [u8; 32], at: Option<u64>) {
        self.add(address, at.map_or(Wait::Over, Wait::Until));
    }

    /// The relay takes no blob as large as the upload at `address`.
    pub(super) fn too_large(&mut self, address: [u8; 32]) {
        self.add(address, Wait::Asked);
    }

    fn add(&mut self, address: [u8; 32], wait: Wait) {
        self.last_turn += 1;
        let turn = self.last_turn;
        self.failed.insert(address, Retry { wait, turn });
    }

    /// The relay refused the upload at `address`: whether so many were in a row that every one
    /// is to wait.
    pub(super) fn refused(&mut self, address: [u8; 32]) -> bool {
        self.refusals.insert(address);
        let many = self.refusals.len() >= MAX_REFUSALS;
        if many {
            self.refusals.clear();
        }
        many
    }

    /// The refusals in a row end: the relay took a part, say.
    pub(super) fn gained(&mut self) {
        self.refusals.clear();
    }

    /// The upload at `address` is over.
    pub(super) fn over(&mut self, address: &[u8; 32]) {
        self.failed.remove(address);
    }

    pub(super) fn len(&self) -> usize {
        self.failed.len()
    }

    /// The next of `uploads`, which are oldest first: the oldest that did not fail, then the one
    /// that failed longest ago, if it waits no more.
    pub(super) fn next(&self, uploads: &[Upload]) -> Option<Upload> {
        let turn = |(address, _): &&Upload| {
            let retry = self.failed.get(address)?;
            (retry.wait == Wait::Over).then_some(retry.turn)
        };
        uploads
            .iter()
            .find(|(address, _)| !self.failed.contains_key(address))
            .or_else(|| {
                uploads
                    .iter()
                    .filter(|upload| turn(upload).is_some())
                    .min_by_key(turn)
            })
            .copied()
    }

    /// `uploads` are all there are: what else failed is forgotten.
    pub(super) fn keep(&mut self, uploads: &[Upload]) {
        let kept: BTreeSet<&[u8; 32]> = uploads.iter().map(|(address, _)| address).collect();
        self.failed.retain(|address, _| kept.contains(address));
    }

    /// The waits over by `now` end.
    pub(super) fn time(&mut self, now: u64) {
        for retry in self.failed.values_mut() {
            if matches!(retry.wait, Wait::Until(at) if at <= now) {
                retry.wait = Wait::Over;
            }
        }
    }

    /// Every wait ends now. Each keeps its turn.
    pub(super) fn try_again(&mut self) {
        self.refusals.clear();
        for retry in self.failed.values_mut() {
            retry.wait = Wait::Over;
        }
    }

    /// When the next wait ends.
    pub(super) fn wakes_at(&self) -> Option<u64> {
        self.failed
            .values()
            .filter_map(|retry| match retry.wait {
                Wait::Until(at) => Some(at),
                Wait::Over | Wait::Asked => None,
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two that keep failing do not keep the third away, even if every wait ends at once.
    #[test]
    fn each_upload_has_its_turn() {
        let uploads = [([1; 32], 10), ([2; 32], 10), ([3; 32], 10)];
        let mut retries = Retries::default();
        for n in [0, 1, 2, 0, 1, 2, 0] {
            let next = retries.next(&uploads);
            assert_eq!(next, Some(uploads[n]));
            retries.failed(uploads[n].0, Some(60));
            retries.try_again();
        }
        retries.failed(uploads[1].0, Some(60));
        assert_eq!(retries.wakes_at(), Some(60));
        assert_eq!(retries.next(&uploads), Some(uploads[2]));
        // One too large waits for no time, and is counted once.
        retries.too_large(uploads[2].0);
        assert_eq!(retries.len(), 3);
        retries.time(u64::MAX);
        assert_eq!(retries.wakes_at(), None);
        assert_eq!(retries.next(&uploads[2..]), None);
        assert_eq!(retries.next(&uploads), Some(uploads[0]));
        retries.keep(&uploads[1..]);
        assert_eq!(retries.next(&uploads), Some(uploads[0]), "it is new");
        retries.try_again();
        assert_eq!(retries.next(&uploads[1..]), Some(uploads[1]));
        assert_eq!(retries.next(&uploads[2..]), Some(uploads[2]));
        retries.over(&uploads[2].0);
        assert_eq!(retries.len(), 1);
    }
}
