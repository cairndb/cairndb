//! Which transfer goes next (`spec/sync.md` section 7.10, "Order"). It knows no database and no
//! transport: what happens goes in, and the next one comes out.
//!
//! Each stream that a read or the option `attachmentDownload` wants is in one place from when it
//! is asked for until its download ends: ready, waiting on its own until a time, or out. So a
//! read that waits always has a request under way, or a wait with an end, until it hears how its
//! download ended. The uploads together, and the deletions together, are one candidate each.
//!
//! **The order.** Every candidate has a turn, and goes to the back when it fails. The next one
//! goes by priority: reads, deletions, uploads, what the option wants; the oldest turn first
//! within each. After a request by priority that gained nothing, the next request is the
//! oldest candidate's, whoever wants it, and that one goes to the back too. If the oldest is
//! held, others may go meanwhile, and the next request stays owed to it. So of the requests
//! that gain nothing at least every second goes to the oldest candidate, and one that is ready
//! is sent after at most two such requests for each candidate before it, however the others
//! fail. `schedule_check` checks that for every sequence of events.

use std::collections::{BTreeMap, BTreeSet};

/// A stream: its address, and its length as the attachment that names it says.
pub(super) type Stream = ([u8; 32], u64);

/// After so many different downloads refused in a row, with none that gained anything, the relay is taken
/// to refuse every one. The same goes for uploads (`retries`).
pub(super) const MAX_REFUSALS: usize = 8;

/// A candidate for the next request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Candidate {
    /// The next part of a stream.
    Download(Stream),
    /// A deletion of dropped content.
    Deletion,
    /// The next step of an upload.
    Upload,
}

/// Whether there may be a deletion or an upload to make now, which the schedule does not know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Able {
    pub deletions: bool,
    pub uploads: bool,
}

/// Where a stream is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// It starts, or goes on, when it is next.
    Ready,
    /// Its download failed: it is ready again at this time. With `kept`, only a read ends the
    /// wait sooner.
    Waits { until: u64, kept: bool },
    /// Its request is out.
    Out,
}

/// A stream to download.
#[derive(Clone, Debug)]
struct Download {
    place: Place,
    turn: u64,
    /// A read asked for it, and has not heard how its download ended.
    read: bool,
    /// A look found that the option `attachmentDownload` wants it.
    option: bool,
    /// It was asked of the relay since it was found.
    tried: bool,
    /// The parts taken since it was last left for later because of them, or began again, to stop
    /// at a store that gives a few bytes at a time. A refusal between them does not end the
    /// count.
    parts: u64,
    /// How often in a row the relay did not have it, or gave a few bytes at a time, since a read
    /// last asked for it or every wait was ended: the wait after each is longer than the last.
    misses: u32,
}

/// What came of the streams at one address and was thrown away. It is kept by address, not by
/// stream: attachments that name one address with many lengths make no more downloads than one.
#[derive(Clone, Copy, Debug, Default)]
struct Discards {
    /// How often, since a stream at the address was first wanted, by downloads no read asked for,
    /// and the first by one that a read did. Nothing resets this while one is wanted: each time
    /// costs the traffic of the download again.
    times: u32,
    /// No stream at the address is asked for before this time unless a read asks.
    until: u64,
}

/// The transfers to make, and which is next.
#[derive(Clone, Debug)]
pub(super) struct Schedule {
    streams: BTreeMap<Stream, Download>,
    /// The addresses of streams wanted of which bytes that came were thrown away.
    discards: BTreeMap<[u8; 32], Discards>,
    /// The ready streams a read waits for, and those only the option wants, by turn.
    reads: BTreeMap<u64, Stream>,
    others: BTreeMap<u64, Stream>,
    /// The streams that wait, by the end of their wait.
    waits: BTreeSet<(u64, Stream)>,
    /// How many of `others` were not tried since they were found.
    untried: usize,
    /// The turns of the deletions and of the uploads.
    deletions: u64,
    uploads: u64,
    /// The last turn given.
    last_turn: u64,
    /// No download starts before this time: the relay could not be reached, or refused as it
    /// would any.
    held_until: Option<u64>,
    /// None that only the option wants starts before this time: the storage failed.
    option_until: Option<u64>,
    /// The next request is the oldest candidate's, not the first by priority.
    oldest_next: bool,
    /// The request out was the oldest candidate's.
    out_as_oldest: bool,
    /// The downloads refused in a row, each once: one that keeps being refused holds no other.
    refusals: BTreeSet<Stream>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            streams: BTreeMap::new(),
            discards: BTreeMap::new(),
            reads: BTreeMap::new(),
            others: BTreeMap::new(),
            waits: BTreeSet::new(),
            untried: 0,
            deletions: 1,
            uploads: 2,
            last_turn: 2,
            held_until: None,
            option_until: None,
            oldest_next: false,
            out_as_oldest: false,
            refusals: BTreeSet::new(),
        }
    }
}

impl Schedule {
    fn new_turn(&mut self) -> u64 {
        self.last_turn += 1;
        self.last_turn
    }

    /// Takes `stream`, if it is there, out of the lists by place, lets `change` change it, and
    /// puts it in the lists it belongs in then: the only way one changes, so that the lists
    /// always say what the streams do.
    fn change<T>(&mut self, stream: Stream, change: impl FnOnce(&mut Download) -> T) -> Option<T> {
        let mut download = self.take(stream)?;
        let changed = change(&mut download);
        self.put(stream, download);
        Some(changed)
    }

    fn take(&mut self, stream: Stream) -> Option<Download> {
        let download = self.streams.remove(&stream)?;
        match download.place {
            Place::Ready if download.read => {
                self.reads.remove(&download.turn);
            }
            Place::Ready => {
                self.others.remove(&download.turn);
                self.untried -= usize::from(!download.tried);
            }
            Place::Waits { until, .. } => {
                self.waits.remove(&(until, stream));
            }
            Place::Out => {}
        }
        Some(download)
    }

    fn put(&mut self, stream: Stream, download: Download) {
        match download.place {
            Place::Ready if download.read => {
                self.reads.insert(download.turn, stream);
            }
            Place::Ready => {
                self.others.insert(download.turn, stream);
                self.untried += usize::from(!download.tried);
            }
            Place::Waits { until, .. } => {
                self.waits.insert((until, stream));
            }
            Place::Out => {}
        }
        self.streams.insert(stream, download);
    }

    /// Adds `stream` at the back if it is not there. It waits as the others at its address do
    /// after bytes were thrown away.
    fn add(&mut self, stream: Stream) {
        if !self.streams.contains_key(&stream) {
            let turn = self.new_turn();
            let place = self
                .discards
                .get(&stream.0)
                .map_or(Place::Ready, |discards| Place::Waits {
                    until: discards.until,
                    kept: true,
                });
            self.put(
                stream,
                Download {
                    place,
                    turn,
                    read: false,
                    option: false,
                    tried: false,
                    parts: 0,
                    misses: 0,
                },
            );
        }
    }

    /// A read asks for `stream`: it waits no longer, even if it or the relay failed a moment
    /// ago. It keeps its turn, so that asking often puts nothing else back.
    pub(super) fn read_asks(&mut self, stream: Stream) {
        self.held_until = None;
        self.add(stream);
        self.change(stream, |download| {
            download.read = true;
            download.misses = 0;
            if matches!(download.place, Place::Waits { .. }) {
                download.place = Place::Ready;
            }
        });
    }

    /// The option wants `stream`. One that waits goes on waiting.
    pub(super) fn option_wants(&mut self, stream: Stream) {
        self.add(stream);
        self.change(stream, |download| download.option = true);
    }

    /// The next candidate, if any can go now.
    pub(super) fn next(&self, able: Able) -> Option<Candidate> {
        let first = |list: &BTreeMap<u64, Stream>, open: bool| {
            let (turn, stream) = list.first_key_value().filter(|_| open)?;
            Some((*turn, Candidate::Download(*stream)))
        };
        let open = self.held_until.is_none();
        let by_priority = [
            first(&self.reads, open),
            able.deletions
                .then_some((self.deletions, Candidate::Deletion)),
            able.uploads.then_some((self.uploads, Candidate::Upload)),
            first(&self.others, open && self.option_until.is_none()),
        ];
        let mut ready = by_priority.into_iter().flatten();
        let next = if self.oldest_next {
            ready.min_by_key(|(turn, _)| *turn)
        } else {
            ready.next()
        };
        next.map(|(_, candidate)| candidate)
    }

    /// The request of `candidate`, which was next, is out.
    pub(super) fn sent(&mut self, candidate: Candidate) {
        self.out_as_oldest = self.oldest_next && !self.older_is_held(candidate);
        if self.oldest_next {
            self.move_back(candidate);
        }
        self.oldest_next &= !self.out_as_oldest;
        if let Candidate::Download(stream) = candidate {
            self.change(stream, |download| {
                download.place = Place::Out;
                download.tried = true;
            });
        }
    }

    /// Whether a download older than `candidate`, which is the oldest that can go now, is held.
    /// The next request is then still owed to the oldest.
    fn older_is_held(&self, candidate: Candidate) -> bool {
        let turn = match candidate {
            Candidate::Download(stream) => self.streams.get(&stream).map_or(0, |d| d.turn),
            Candidate::Deletion => self.deletions,
            Candidate::Upload => self.uploads,
        };
        [&self.reads, &self.others]
            .into_iter()
            .filter_map(|list| list.first_key_value())
            .any(|(first, _)| *first < turn)
    }

    fn move_back(&mut self, candidate: Candidate) {
        let turn = self.new_turn();
        match candidate {
            Candidate::Download(stream) => {
                self.change(stream, |download| download.turn = turn);
            }
            Candidate::Deletion => self.deletions = turn,
            Candidate::Upload => self.uploads = turn,
        }
    }

    /// The request out gained nothing.
    fn gained_nothing(&mut self) {
        self.oldest_next |= !self.out_as_oldest;
    }

    /// The deletion or the upload out failed: it goes to the back. When it is tried again, its
    /// own waits say.
    pub(super) fn failed(&mut self, candidate: Candidate) {
        self.gained_nothing();
        self.move_back(candidate);
    }

    /// The request of `candidate` was forgotten, not answered: it goes to the back, and need
    /// not wait.
    pub(super) fn forgotten(&mut self, candidate: Candidate) {
        self.failed(candidate);
        if let Candidate::Download(stream) = candidate {
            self.ready(stream);
        }
    }

    fn ready(&mut self, stream: Stream) {
        self.change(stream, |download| download.place = Place::Ready);
    }

    /// A part of `stream` came: it keeps its turn for the next. Returns whether more than `most`
    /// came, so that the relay gives a few bytes at a time: the caller then makes it
    /// [`wait`](Self::wait), as after a request that gained nothing.
    #[must_use]
    pub(super) fn part_came(&mut self, stream: Stream, most: u64) -> bool {
        self.refusals.clear();
        self.change(stream, |download| {
            download.parts += 1;
            let too_many = download.parts > most;
            if too_many {
                download.parts = 0;
            } else {
                download.place = Place::Ready;
            }
            too_many
        })
        .unwrap_or(false)
    }

    /// The part of `stream` that came took all the time it had: the others go before its next.
    pub(super) fn ran_out_of_time(&mut self, stream: Stream) {
        self.move_back(Candidate::Download(stream));
    }

    /// The bytes that came of `stream` were thrown away: how often the wait after it doubles.
    /// Only a download that no read asked for makes that more, so that the wait stays in
    /// proportion to how long the relay has been wrong, however often an app reads the file.
    pub(super) fn discarded(&mut self, stream: Stream) -> u32 {
        let read = self.read_waits(stream);
        let discards = self.discards.entry(stream.0).or_default();
        if !read || discards.times == 0 {
            discards.times = discards.times.saturating_add(1);
        }
        discards.times - 1
    }

    /// After bytes of a stream at `address` were thrown away and its download ended: every stream
    /// there waits until `at`, but one that a read waits for or whose request is out. Only a read
    /// ends that wait before its time, not [`try_again`](Self::try_again).
    pub(super) fn keep_waiting(&mut self, address: [u8; 32], at: u64) {
        let there: Vec<Stream> = self.at_address(address).collect();
        if there.is_empty() {
            // None is wanted any more: the count ends with them.
            self.discards.remove(&address);
            return;
        }
        if let Some(discards) = self.discards.get_mut(&address) {
            discards.until = at;
        }
        for stream in there {
            self.change(stream, |download| {
                if !download.read && download.place != Place::Out {
                    download.place = Place::Waits {
                        until: at,
                        kept: true,
                    };
                }
            });
        }
    }

    /// The streams at `address`, of every length.
    fn at_address(&self, address: [u8; 32]) -> impl Iterator<Item = Stream> + '_ {
        self.streams
            .range((address, 0)..=(address, u64::MAX))
            .map(|(stream, _)| *stream)
    }

    /// `stream` is wanted no more: with the last one at its address, the count of what was thrown
    /// away there ends.
    fn end(&mut self, stream: Stream) -> Option<Download> {
        let ended = self.take(stream);
        if self.at_address(stream.0).next().is_none() {
            self.discards.remove(&stream.0);
        }
        ended
    }

    /// The relay does not have `stream`, or gives a few bytes at a time: how often in a row it
    /// did before.
    pub(super) fn missed(&mut self, stream: Stream) -> u32 {
        self.change(stream, |download| {
            let before = download.misses;
            download.misses = before.saturating_add(1);
            before
        })
        .unwrap_or(0)
    }

    /// The download of `stream` failed: it goes to the back, and waits until `at`.
    pub(super) fn wait(&mut self, stream: Stream, at: u64) {
        let turn = self.new_turn();
        let was_out = self.change(stream, |download| {
            let was_out = download.place == Place::Out;
            download.place = Place::Waits {
                until: at,
                kept: false,
            };
            download.turn = turn;
            was_out
        });
        if was_out == Some(true) {
            self.gained_nothing();
        }
    }

    /// The relay refused `stream` alone: it waits until `at`, and the others go on, unless too
    /// many were refused in a row.
    pub(super) fn refused(&mut self, stream: Stream, at: u64) {
        self.refusals.insert(stream);
        if self.refusals.len() >= MAX_REFUSALS {
            self.hold(stream, at);
        } else {
            self.wait(stream, at);
        }
    }

    /// The request of `stream` did not reach the relay, or was refused as any would be: no
    /// download starts before `at`.
    pub(super) fn hold(&mut self, stream: Stream, at: u64) {
        self.refusals.clear();
        self.held_until = Some(at);
        self.wait(stream, at);
    }

    /// This device holds `stream` whole.
    pub(super) fn done(&mut self, stream: Stream) {
        self.refusals.clear();
        self.end(stream);
        // The relay gave what the address says.
        self.discards.remove(&stream.0);
    }

    /// Nothing can be downloaded of `stream`: no record shows it, say.
    pub(super) fn gone(&mut self, stream: Stream) {
        if self.end(stream).is_some_and(|d| d.place == Place::Out) {
            self.gained_nothing();
        }
    }

    /// The download of `stream` ended with nothing downloaded, and the read that asked hears
    /// it. It waits until `at` for the option, which may want it.
    pub(super) fn end_for_read(&mut self, stream: Stream, at: u64) {
        self.wait(stream, at);
        self.change(stream, |download| {
            download.read = false;
            download.parts = 0;
        });
    }

    /// The storage failed for the option: none that only it wants starts before `at`.
    pub(super) fn pause_option(&mut self, at: u64) {
        self.option_until = Some(at);
    }

    /// Whether a look for more that the option wants may go on: the option is not paused, the
    /// relay can be reached, and what earlier looks found was all tried.
    pub(super) fn looks(&self) -> bool {
        self.held_until.is_none() && self.option_until.is_none() && self.untried == 0
    }

    /// Whether the next request is the oldest candidate's.
    pub(super) fn oldest_is_next(&self) -> bool {
        self.oldest_next
    }

    /// Whether a read waits for `stream`.
    pub(super) fn read_waits(&self, stream: Stream) -> bool {
        self.streams.get(&stream).is_some_and(|d| d.read)
    }

    /// Whether the option is known to want `stream`.
    pub(super) fn option_wanted(&self, stream: Stream) -> bool {
        self.streams.get(&stream).is_some_and(|d| d.option)
    }

    /// Nothing is downloaded any more: the streams that were to be.
    pub(super) fn end_all(&mut self) -> Vec<Stream> {
        self.reads.clear();
        self.others.clear();
        self.waits.clear();
        self.untried = 0;
        self.discards.clear();
        std::mem::take(&mut self.streams).into_keys().collect()
    }

    /// The waits over by `now` end.
    pub(super) fn time(&mut self, now: u64) {
        for until in [&mut self.held_until, &mut self.option_until] {
            if until.is_some_and(|at| at <= now) {
                *until = None;
            }
        }
        while let Some(&(at, stream)) = self.waits.first()
            && at <= now
        {
            self.ready(stream);
        }
    }

    /// Every wait ends now but those [kept](Self::keep_waiting), and the next ones are as short
    /// as the first.
    pub(super) fn try_again(&mut self) {
        self.refusals.clear();
        self.held_until = None;
        self.option_until = None;
        for download in self.streams.values_mut() {
            download.misses = 0;
        }
        let ends = |download: &Download| matches!(download.place, Place::Waits { kept: false, .. });
        let over: Vec<Stream> = self
            .streams
            .iter()
            .filter_map(|(stream, download)| ends(download).then_some(*stream))
            .collect();
        for stream in over {
            self.ready(stream);
        }
    }

    /// When the next wait ends.
    pub(super) fn wakes_at(&self) -> Option<u64> {
        let first = self.waits.first().map(|(at, _)| *at);
        [first, self.held_until, self.option_until]
            .into_iter()
            .flatten()
            .min()
    }

    /// Whether nothing holds `stream` back but its turn.
    #[cfg(test)]
    pub(super) fn could_go(&self, stream: Stream) -> bool {
        self.held_until.is_none()
            && self
                .streams
                .get(&stream)
                .is_some_and(|d| d.place == Place::Ready && (d.read || self.option_until.is_none()))
    }

    /// How many candidates have a turn before `turn`.
    #[cfg(test)]
    fn before(&self, turn: u64) -> u8 {
        let streams = self.streams.values().map(|d| d.turn);
        let turns = streams.chain([self.deletions, self.uploads]);
        super::schedule_check::small(turns.filter(|other| *other < turn).count())
    }

    /// The state for the check but for the streams, with times from `now` and turns by their
    /// order.
    #[cfg(test)]
    pub(super) fn state(&self, now: u64) -> Vec<u8> {
        use super::schedule_check::ahead;
        vec![
            self.before(self.deletions),
            self.before(self.uploads),
            ahead(self.held_until, now),
            ahead(self.option_until, now),
            u8::from(self.oldest_next),
            u8::from(self.out_as_oldest),
        ]
    }

    /// The same for `stream`, but for its counts: how long a wait is comes from outside.
    #[cfg(test)]
    pub(super) fn state_of(&self, stream: Stream, now: u64) -> [u8; 3] {
        let Some(download) = self.streams.get(&stream) else {
            return [255; 3];
        };
        let place = match download.place {
            Place::Ready => 0,
            Place::Waits { until, .. } => super::schedule_check::ahead(Some(until), now),
            Place::Out => 9,
        };
        let flags = u8::from(download.read)
            | u8::from(download.option) << 1
            | u8::from(matches!(download.place, Place::Waits { kept: true, .. })) << 2;
        [self.before(download.turn), place, flags]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Able = Able {
        deletions: false,
        uploads: false,
    };

    fn stream(n: u8) -> Stream {
        ([n; 32], 100)
    }

    /// Reads go before the option's, each in the order asked; one length of an address is not
    /// another's.
    #[test]
    fn reads_go_first_and_each_length_is_a_stream_of_its_own() {
        let mut schedule = Schedule::default();
        let other_length = (stream(3).0, 200);
        schedule.option_wants(stream(1));
        schedule.read_asks(stream(3));
        schedule.read_asks(other_length);
        for next in [stream(3), other_length, stream(1)] {
            let next = Candidate::Download(next);
            assert_eq!(schedule.next(NONE), Some(next));
            schedule.sent(next);
        }
        assert_eq!(schedule.next(NONE), None);
        assert_eq!(schedule.end_all(), [stream(1), stream(3), other_length]);
    }

    /// Between reads that are asked for go deletions, then uploads, then the option's.
    #[test]
    fn the_priority_holds_while_nothing_fails() {
        let mut schedule = Schedule::default();
        schedule.option_wants(stream(1));
        let both = Able {
            deletions: true,
            uploads: true,
        };
        let uploads = Able {
            deletions: false,
            ..both
        };
        assert_eq!(schedule.next(both), Some(Candidate::Deletion));
        assert_eq!(schedule.next(uploads), Some(Candidate::Upload));
        schedule.read_asks(stream(2));
        assert_eq!(schedule.next(both), Some(Candidate::Download(stream(2))));
    }

    /// The relay refuses one after another for a reason of the blob: after a few, none is asked
    /// for until later; a part that came starts the count again.
    #[test]
    fn many_refused_in_a_row_hold_every_download() {
        let mut schedule = Schedule::default();
        let streams = u8::try_from(MAX_REFUSALS).unwrap() + 2;
        for n in 0..streams {
            schedule.option_wants(stream(n));
        }
        let asked = |schedule: &mut Schedule| {
            let Some(next @ Candidate::Download(stream)) = schedule.next(NONE) else {
                return None;
            };
            schedule.sent(next);
            Some(stream)
        };
        let first = asked(&mut schedule).unwrap();
        schedule.refused(first, 60);
        let good = asked(&mut schedule).unwrap();
        assert!(!schedule.part_came(good, u64::MAX));
        let mut refused = 0;
        while let Some(next) = asked(&mut schedule) {
            schedule.refused(next, 60);
            refused += 1;
        }
        assert_eq!(refused, MAX_REFUSALS);
        assert!(!schedule.looks());
        schedule.time(60);
        assert!(asked(&mut schedule).is_some());
    }

    /// One stream that is refused again and again holds no other.
    #[test]
    fn one_refused_many_times_holds_no_other() {
        let mut schedule = Schedule::default();
        schedule.option_wants(stream(1));
        for _ in 0..3 * MAX_REFUSALS {
            schedule.time(60);
            schedule.sent(Candidate::Download(stream(1)));
            schedule.refused(stream(1), 60);
            assert!(schedule.looks());
        }
    }

    /// The misses of a stream count until a read asks for it or every wait ends; parts that came
    /// in between, of a stream that turned out to be other bytes, do not end the count.
    #[test]
    fn misses_count_until_a_read_or_an_exchange_is_asked_for() {
        let mut schedule = Schedule::default();
        schedule.option_wants(stream(1));
        let miss = |schedule: &mut Schedule| {
            schedule.time(60);
            schedule.sent(Candidate::Download(stream(1)));
            assert!(!schedule.part_came(stream(1), u64::MAX));
            schedule.sent(Candidate::Download(stream(1)));
            let before = schedule.missed(stream(1));
            schedule.end_for_read(stream(1), 60);
            before
        };
        assert_eq!([0, 1, 2], [(); 3].map(|()| miss(&mut schedule)));
        schedule.read_asks(stream(1));
        assert_eq!([0, 1], [(); 2].map(|()| miss(&mut schedule)));
        schedule.try_again();
        assert_eq!(miss(&mut schedule), 0);
    }

    /// What was thrown away counts by address: every length waits, a new one too, but not one a
    /// read waits for; and the count ends with the last of them.
    #[test]
    fn a_discard_counts_for_every_length_at_its_address() {
        let mut schedule = Schedule::default();
        let [first, second, third] = [100, 200, 300].map(|length| (stream(1).0, length));
        schedule.option_wants(first);
        schedule.option_wants(second);
        for (stream, times, at) in [(first, 0, 60), (second, 1, 120)] {
            schedule.time(at - 60);
            schedule.read_asks(stream);
            schedule.sent(Candidate::Download(stream));
            schedule.end_for_read(stream, at);
            assert_eq!(schedule.discarded(stream), times);
            schedule.keep_waiting(stream.0, at);
            schedule.try_again();
            assert_eq!((schedule.next(NONE), schedule.wakes_at()), (None, Some(at)));
        }
        schedule.option_wants(third);
        assert_eq!(schedule.next(NONE), None);
        schedule.read_asks(third);
        assert_eq!(schedule.next(NONE), Some(Candidate::Download(third)));
        for stream in [first, second, third] {
            schedule.gone(stream);
        }
        schedule.option_wants(first);
        assert_eq!(schedule.next(NONE), Some(Candidate::Download(first)));
        assert_eq!(schedule.discarded(first), 0);
    }

    /// The wait after a discard goes on when every other ends; only a read ends it.
    #[test]
    fn only_a_read_ends_the_wait_after_a_discard() {
        let mut schedule = Schedule::default();
        for n in [1, 2] {
            schedule.option_wants(stream(n));
            schedule.sent(Candidate::Download(stream(n)));
        }
        assert_eq!(schedule.discarded(stream(1)), 0);
        schedule.end_for_read(stream(1), 60);
        schedule.keep_waiting(stream(1).0, 60);
        schedule.end_for_read(stream(2), 60);
        schedule.try_again();
        assert_eq!(schedule.next(NONE), Some(Candidate::Download(stream(2))));
        schedule.done(stream(2));
        assert_eq!((schedule.next(NONE), schedule.wakes_at()), (None, Some(60)));
        schedule.read_asks(stream(1));
        assert_eq!(schedule.next(NONE), Some(Candidate::Download(stream(1))));
        // The relay refuses it now: that wait is one like any other.
        schedule.sent(Candidate::Download(stream(1)));
        schedule.refused(stream(1), 60);
        assert_eq!(schedule.next(NONE), None);
        schedule.try_again();
        assert_eq!(schedule.next(NONE), Some(Candidate::Download(stream(1))));
    }

    /// A slow part puts its stream behind the others of its priority, and only of that.
    #[test]
    fn a_part_that_ran_out_of_time_lets_the_others_go_first() {
        let mut schedule = Schedule::default();
        schedule.read_asks(stream(1));
        schedule.read_asks(stream(2));
        schedule.option_wants(stream(3));
        for n in [1, 2, 1, 2] {
            let next = Candidate::Download(stream(n));
            assert_eq!(schedule.next(NONE), Some(next));
            schedule.sent(next);
            assert!(!schedule.part_came(stream(n), u64::MAX));
            schedule.ran_out_of_time(stream(n));
        }
    }

    /// The first discard counts, and then those of downloads that no read asked for.
    #[test]
    fn a_read_does_not_raise_the_count_of_discards() {
        let mut schedule = Schedule::default();
        schedule.option_wants(stream(1));
        let doubled = [true, true, false, false, true, true, false].map(|read| {
            if read {
                schedule.read_asks(stream(1));
            }
            let times = schedule.discarded(stream(1));
            schedule.end_for_read(stream(1), 60);
            times
        });
        assert_eq!(doubled, [0, 0, 1, 2, 2, 2, 3]);
    }

    /// A relay that refuses between parts of a few bytes does not start their count again.
    #[test]
    fn a_refusal_does_not_end_the_count_of_small_parts() {
        let mut schedule = Schedule::default();
        schedule.option_wants(stream(1));
        let mut too_many = Vec::new();
        for _ in 0..8 {
            schedule.time(60);
            schedule.sent(Candidate::Download(stream(1)));
            too_many.push(schedule.part_came(stream(1), 3));
            schedule.sent(Candidate::Download(stream(1)));
            schedule.refused(stream(1), 60);
        }
        assert_eq!(
            too_many,
            [false, false, false, true, false, false, false, true]
        );
    }
}
