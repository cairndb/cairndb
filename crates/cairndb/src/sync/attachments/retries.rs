//! The uploads that failed (`spec/sync.md` section 7.10, "Uploading"): each waits, and goes behind
//! those that failed before it, so that however many keep failing, each other one has its turn.

use std::collections::{BTreeMap, BTreeSet};

use super::schedule::MAX_REFUSALS;

/// The reads in a row that fail before the app hears of it: one failure may pass.
const MAX_FAILED_READS: u32 = 3;

/// An upload: its address and its length.
type Upload = ([u8; 32], u64);

/// What an upload that failed waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// Nothing: it goes when it is its turn.
    Over,
    /// This time.
    Until(u64),
    /// The same, which nothing ends sooner: the relay was wrong about content that is right, and
    /// each try may cost the traffic of all of it.
    Kept(u64),
    /// Sync to start again, or the app to ask for an exchange: it is too large for the relay.
    Asked,
    /// The database to open again: what the device holds is damaged.
    Damaged,
}

#[derive(Clone, Copy, Debug)]
struct Retry {
    wait: Wait,
    turn: u64,
}

/// What the relay said, and this device's own reads, of an upload that is not over.
#[derive(Clone, Copy, Debug, Default)]
struct Said {
    /// How many bytes it last said it stored after a part.
    taken: u64,
    /// How often it was wrong.
    wrong: u32,
    /// The content was sent again from its start after a deletion, and no longer wait came since.
    sent_again: bool,
    /// The deletion before it is sent again was asked for, and not answered as done.
    owes_deletion: bool,
    /// Where this device last failed to read the content, and how often in a row.
    unread: (u64, u32),
}

/// The uploads that failed since they were last whole at the relay.
#[derive(Debug, Default)]
pub(super) struct Retries {
    failed: BTreeMap<[u8; 32], Retry>,
    last_turn: u64,
    /// The uploads refused in a row, each once: one that keeps being refused holds no other.
    refusals: BTreeSet<[u8; 32]>,
    said: BTreeMap<[u8; 32], Said>,
}

impl Retries {
    /// The relay stored the upload at `address` up to `stored`.
    pub(super) fn took(&mut self, address: [u8; 32], stored: u64) {
        self.said.entry(address).or_default().taken = stored;
    }

    /// Whether the relay, which now says it holds `stored` bytes of the upload at `address`, had
    /// taken more.
    pub(super) fn lost(&self, address: &[u8; 32], stored: u64) -> bool {
        self.said
            .get(address)
            .is_some_and(|said| said.taken > stored)
    }

    /// This device is to delete what the relay holds of the upload at `address`, and to send all
    /// of it again. Returns whether it may: once, and once more after each longer wait
    /// ([`wrong`](Self::wrong)), whatever came in between, as each costs the whole content.
    #[must_use]
    pub(super) fn may_start_again(&mut self, address: [u8; 32]) -> bool {
        let said = self.said.entry(address).or_default();
        if said.sent_again {
            return false;
        }
        said.sent_again = true;
        said.owes_deletion = true;
        said.taken = 0;
        true
    }

    /// Whether a deletion of what the relay holds of the upload at `address` did not get through.
    pub(super) fn owes_deletion(&self, address: &[u8; 32]) -> bool {
        self.said
            .get(address)
            .is_some_and(|said| said.owes_deletion)
    }

    /// The relay holds nothing of the upload at `address`.
    pub(super) fn holds_nothing(&mut self, address: &[u8; 32]) {
        if let Some(said) = self.said.get_mut(address) {
            said.owes_deletion = false;
        }
    }

    /// The relay was wrong about the upload at `address`, whose content is right, or lost bytes
    /// it had taken: how often it was before.
    pub(super) fn wrong(&mut self, address: [u8; 32]) -> u32 {
        let said = self.said.entry(address).or_default();
        let before = said.wrong;
        *said = Said {
            wrong: before.saturating_add(1),
            unread: said.unread,
            ..Said::default()
        };
        before
    }

    /// This device could not read the upload at `address` from `offset`: whether that failed so
    /// often in a row that the app is to hear of it.
    pub(super) fn could_not_read(&mut self, address: [u8; 32], offset: u64) -> bool {
        let said = self.said.entry(address).or_default();
        said.unread = (offset, said.unread.1.saturating_add(1));
        said.unread.1 >= MAX_FAILED_READS
    }

    /// This device read the upload at `address` from `offset`: whether that ends failures before.
    /// A part before the one that failed says nothing about it.
    pub(super) fn could_read(&mut self, address: &[u8; 32], offset: u64) -> bool {
        let failed = self.said.get_mut(address);
        let Some(said) = failed.filter(|said| said.unread.1 > 0 && said.unread.0 <= offset) else {
            return false;
        };
        said.unread = (0, 0);
        true
    }

    /// The upload at `address` waits until `at`, whatever the app asks for.
    pub(super) fn keep_waiting(&mut self, address: [u8; 32], at: u64) {
        self.add(address, Wait::Kept(at));
    }

    /// Whether the upload at `address` failed and waits.
    pub(super) fn waits(&self, address: &[u8; 32]) -> bool {
        self.failed
            .get(address)
            .is_some_and(|retry| retry.wait != Wait::Over)
    }

    /// What the device holds of the upload at `address` is not its content.
    pub(super) fn damaged(&mut self, address: [u8; 32]) {
        self.add(address, Wait::Damaged);
    }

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
        self.said.remove(address);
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
        self.said.retain(|address, _| kept.contains(address));
    }

    /// The waits over by `now` end.
    pub(super) fn time(&mut self, now: u64) {
        for retry in self.failed.values_mut() {
            if matches!(retry.wait, Wait::Until(at) | Wait::Kept(at) if at <= now) {
                retry.wait = Wait::Over;
            }
        }
    }

    /// Every wait ends now but those of content that is damaged, or that the relay was wrong
    /// about. Each keeps its turn.
    pub(super) fn try_again(&mut self) {
        self.refusals.clear();
        for retry in self.failed.values_mut() {
            if matches!(retry.wait, Wait::Until(_) | Wait::Asked) {
                retry.wait = Wait::Over;
            }
        }
    }

    /// When the next wait ends.
    pub(super) fn wakes_at(&self) -> Option<u64> {
        self.failed
            .values()
            .filter_map(|retry| match retry.wait {
                Wait::Until(at) | Wait::Kept(at) => Some(at),
                Wait::Over | Wait::Asked | Wait::Damaged => None,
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

    /// The app asking for an exchange ends neither the wait after the relay was wrong nor that of
    /// damaged content, and time ends only the first. The count ends with the upload.
    #[test]
    fn asking_does_not_end_the_wait_after_the_relay_was_wrong() {
        let uploads = [([1; 32], 10), ([2; 32], 10)];
        let mut retries = Retries::default();
        retries.took(uploads[0].0, 7);
        assert!(!retries.lost(&uploads[0].0, 7));
        assert!(retries.lost(&uploads[0].0, 6));
        assert_eq!(retries.wrong(uploads[0].0), 0);
        assert!(!retries.lost(&uploads[0].0, 0), "told once");
        retries.keep_waiting(uploads[0].0, 60);
        retries.damaged(uploads[1].0);
        retries.try_again();
        assert_eq!(retries.next(&uploads), None);
        assert_eq!(retries.wakes_at(), Some(60));
        retries.time(60);
        assert_eq!(retries.next(&uploads), Some(uploads[0]));
        assert_eq!(retries.wrong(uploads[0].0), 1);
        retries.over(&uploads[0].0);
        assert_eq!(retries.wrong(uploads[0].0), 0);
        retries.time(u64::MAX);
        assert_eq!(retries.next(&uploads[1..]), None);
    }
}
