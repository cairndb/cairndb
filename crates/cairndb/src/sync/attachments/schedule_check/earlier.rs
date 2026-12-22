//! Two earlier rules for the order of downloads, each of which let failing ones keep a good one
//! away: the check must find that.

use std::collections::{BTreeSet, VecDeque};

use super::{Able, Answer, LATER, Rule, Who, ahead, small};

/// The first rule: what failed went to the front of the reads' queue, whoever wanted it, and one
/// wait held them all. The streams the option found went last.
#[derive(Clone, Debug, Default)]
pub(super) struct FrontAgain {
    downloads: VecDeque<u8>,
    held_until: Option<u64>,
    found: VecDeque<u8>,
    wanted: BTreeSet<u8>,
    out: Option<u8>,
}

impl Rule for FrontAgain {
    fn read_asks(&mut self, n: u8) {
        self.held_until = None;
        if !self.downloads.contains(&n) && self.out != Some(n) {
            self.downloads.push_back(n);
        }
    }

    fn option_wants(&mut self, n: u8) {
        self.wanted.insert(n);
        if !self.found.contains(&n) && !self.downloads.contains(&n) && self.out != Some(n) {
            self.found.push_back(n);
        }
    }

    fn next(&mut self, able: Able) -> Option<Who> {
        let open = self.held_until.is_none();
        let first = |list: &VecDeque<u8>| list.front().filter(|_| open).map(|n| Who::Stream(*n));
        first(&self.downloads)
            .or(able.deletions.then_some(Who::Deletion))
            .or(able.uploads.then_some(Who::Upload))
            .or(first(&self.found))
    }

    fn sent(&mut self, who: Who) {
        if let Who::Stream(n) = who {
            self.downloads.retain(|x| *x != n);
            self.found.retain(|x| *x != n);
            self.out = Some(n);
        }
    }

    fn answered(&mut self, who: Who, answer: Answer, now: u64) {
        let Who::Stream(n) = who else { return };
        self.out = None;
        match answer {
            Answer::Part | Answer::SlowPart => self.downloads.push_front(n),
            Answer::Whole => {
                self.wanted.remove(&n);
            }
            Answer::Drips | Answer::Refused | Answer::Holds | Answer::Silent => {
                self.downloads.push_front(n);
                self.held_until = Some(now + LATER);
            }
            // The option finds it again at a later look.
            Answer::Missing | Answer::MissingAgain | Answer::Discarded | Answer::StorageFails => {
                if self.wanted.contains(&n) {
                    self.found.push_back(n);
                }
            }
        }
    }

    fn restarts(&mut self, out: Option<Who>) {
        if let Some(Who::Stream(n)) = out {
            self.out = None;
            self.downloads.push_front(n);
        }
        self.held_until = None;
    }

    fn time(&mut self, now: u64) {
        if self.held_until.is_some_and(|at| at <= now) {
            self.held_until = None;
        }
    }

    fn wakes_at(&self) -> Option<u64> {
        self.held_until
    }

    fn wants(&self, n: u8) -> bool {
        self.wanted.contains(&n) || self.downloads.contains(&n) || self.out == Some(n)
    }

    fn ready(&self, n: u8) -> bool {
        self.held_until.is_none() && (self.downloads.contains(&n) || self.found.contains(&n))
    }

    fn key(&self, now: u64) -> Vec<u8> {
        let mut key = vec![ahead(self.held_until, now), self.out.unwrap_or(9)];
        for list in [&self.downloads, &self.found] {
            key.extend(list);
            key.push(9);
        }
        key.extend(&self.wanted);
        key
    }

    fn key_of(&self, n: u8, _: u64) -> [u8; 3] {
        [n, 0, 0]
    }
}

/// The second rule: a stream that failed waits on its own and goes after those that did not;
/// and once the relay was not reached, what failed for a read lets everything else go first,
/// once.
#[derive(Clone, Debug, Default)]
pub(super) struct OthersFirst {
    streams: Vec<(u8, Kept)>,
    turn: u64,
    held_until: Option<u64>,
    option_until: Option<u64>,
    failed_yield: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeptPlace {
    Queued,
    Waits(u64),
    Out,
}

#[derive(Clone, Copy, Debug)]
struct Kept {
    place: KeptPlace,
    turn: u64,
    read: bool,
    option: bool,
    failed: bool,
}

impl OthersFirst {
    fn change(&mut self, n: u8, change: impl FnOnce(&mut Kept)) {
        if let Some((_, kept)) = self.streams.iter_mut().find(|(x, _)| *x == n) {
            change(kept);
        }
    }

    /// Adds stream `n` if it is not there; a new turn.
    fn add(&mut self, n: u8) -> u64 {
        self.turn += 1;
        if !self.wants(n) {
            let kept = Kept {
                place: KeptPlace::Queued,
                turn: self.turn,
                read: false,
                option: false,
                failed: false,
            };
            self.streams.push((n, kept));
            self.streams.sort_by_key(|(n, _)| *n);
        }
        self.turn
    }

    fn first(&self, read: bool, failed: bool) -> Option<Who> {
        if self.held_until.is_some() {
            return None;
        }
        self.streams
            .iter()
            .filter(|(_, k)| k.place == KeptPlace::Queued && (k.read, k.failed) == (read, failed))
            .min_by_key(|(_, k)| k.turn)
            .map(|(n, _)| Who::Stream(*n))
    }

    fn wait(&mut self, n: u8, at: u64) {
        self.change(n, |k| {
            k.place = KeptPlace::Waits(at);
            k.failed = true;
        });
    }
}

impl Rule for OthersFirst {
    fn read_asks(&mut self, n: u8) {
        self.held_until = None;
        let turn = self.add(n);
        self.change(n, |k| {
            k.read = true;
            k.failed = false;
            if matches!(k.place, KeptPlace::Waits(_)) {
                (k.place, k.turn) = (KeptPlace::Queued, turn);
            }
        });
    }

    fn option_wants(&mut self, n: u8) {
        self.add(n);
        self.change(n, |k| k.option = true);
    }

    fn next(&mut self, able: Able) -> Option<Who> {
        let paused = self.option_until.is_some();
        let next = self
            .first(true, false)
            .or_else(|| self.first(true, true).filter(|_| !self.failed_yield))
            .or(able.deletions.then_some(Who::Deletion))
            .or(able.uploads.then_some(Who::Upload))
            .or_else(|| self.first(false, false).filter(|_| !paused))
            .or_else(|| self.first(false, true).filter(|_| !paused));
        if next.is_none() && self.held_until.is_none() {
            self.failed_yield = false;
            return self.first(true, true);
        }
        next
    }

    fn sent(&mut self, who: Who) {
        if self.held_until.is_none() {
            self.failed_yield = false;
        }
        if let Who::Stream(n) = who {
            self.change(n, |k| k.place = KeptPlace::Out);
        }
    }

    fn answered(&mut self, who: Who, answer: Answer, now: u64) {
        let Who::Stream(n) = who else { return };
        match answer {
            Answer::Part | Answer::SlowPart => {
                self.change(n, |k| (k.place, k.failed) = (KeptPlace::Queued, false));
            }
            Answer::Whole => self.streams.retain(|(x, _)| *x != n),
            Answer::Drips | Answer::Refused => self.wait(n, now + LATER),
            Answer::Holds | Answer::Silent => {
                self.held_until = Some(now + LATER);
                self.failed_yield = true;
                self.wait(n, now + 2 * LATER);
            }
            Answer::Missing | Answer::MissingAgain | Answer::Discarded | Answer::StorageFails => {
                let kept = self.streams.iter().find(|(x, _)| *x == n);
                let (read, option) = kept.map_or((false, false), |(_, k)| (k.read, k.option));
                if answer == Answer::StorageFails && !read {
                    self.option_until = Some(now + LATER);
                }
                if option {
                    self.wait(n, now + LATER);
                    self.change(n, |k| k.read = false);
                } else {
                    self.streams.retain(|(x, _)| *x != n);
                }
            }
        }
    }

    fn restarts(&mut self, out: Option<Who>) {
        if let Some(Who::Stream(n)) = out {
            self.change(n, |k| k.place = KeptPlace::Queued);
        }
        self.time(u64::MAX);
    }

    fn time(&mut self, now: u64) {
        for until in [&mut self.held_until, &mut self.option_until] {
            if until.is_some_and(|at| at <= now) {
                *until = None;
            }
        }
        for (_, kept) in &mut self.streams {
            if matches!(kept.place, KeptPlace::Waits(at) if at <= now) {
                self.turn += 1;
                (kept.place, kept.turn) = (KeptPlace::Queued, self.turn);
            }
        }
    }

    fn wakes_at(&self) -> Option<u64> {
        let waits = self.streams.iter().filter_map(|(_, k)| match k.place {
            KeptPlace::Waits(at) => Some(at),
            _ => None,
        });
        waits.chain(self.held_until).chain(self.option_until).min()
    }

    fn wants(&self, n: u8) -> bool {
        self.streams.iter().any(|(x, _)| *x == n)
    }

    fn ready(&self, n: u8) -> bool {
        self.held_until.is_none()
            && self.streams.iter().any(|(x, k)| {
                *x == n && k.place == KeptPlace::Queued && (k.read || self.option_until.is_none())
            })
    }

    fn key(&self, now: u64) -> Vec<u8> {
        vec![
            ahead(self.held_until, now),
            ahead(self.option_until, now),
            u8::from(self.failed_yield),
        ]
    }

    fn key_of(&self, n: u8, now: u64) -> [u8; 3] {
        let Some((_, k)) = self.streams.iter().find(|(x, _)| *x == n) else {
            return [255; 3];
        };
        let before = self.streams.iter().filter(|(_, o)| o.turn < k.turn);
        let place = match k.place {
            KeptPlace::Queued => 0,
            KeptPlace::Waits(at) => ahead(Some(at), now),
            KeptPlace::Out => 9,
        };
        let flags = u8::from(k.read) | u8::from(k.option) << 1 | u8::from(k.failed) << 2;
        [small(before.count()), place, flags]
    }
}
