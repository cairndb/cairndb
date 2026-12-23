//! Checks the order of transfers ([`Schedule`]) for every sequence of events. The states are
//! kept without the absolute times and turns, so there are finitely many, and all that can be
//! reached are visited: that covers sequences of any length.
//!
//! A few streams, the uploads, and in the larger check the deletions. One candidate, the
//! *victim*, is good at the relay from some moment on; before that, and for all others at any
//! time, the relay may give a part or the whole, refuse, refuse as it would any, not have the
//! stream, or not answer, and the storage may fail. Reads ask for any stream at any time, also
//! between an answer and the next request; the option wants any stream; time passes; a stream
//! may turn out to be gone, or the storage may fail for it, before its request is made; and sync
//! may stop and start, which forgets the request out and ends every wait.
//!
//! **The property.** Once the victim is good, and while it is wanted, only so many requests
//! that gain nothing go to others, at times it could have gone, before it is sent; and it is
//! never left with nothing out, no wait and nothing next. No stream a read waits for ever waits
//! longer than `retryLater`. And a stream whose bytes were thrown away is not asked for again
//! before its wait ends unless a read asks, whatever else comes: sync that stops and starts, or
//! an app that asks for an exchange, does not download it again. Those two end every other wait.
//! That is enough: what holds
//! every download begins with a download sent while nothing held them, so holds that never end
//! would be found as well.
//!
//! **What it does not cover** is what the schedule does not know: which upload and which deletion
//! goes when theirs is the turn (`retries`, `deleting`), the parts of one upload, which are one
//! turn here, the look for what the option wants (`fetching`), and how many are tried in one
//! host call. `tests/sync_host` tests those. By default everything may happen with two streams, and
//! with one stream, the uploads and the deletions; two streams with the uploads are checked with
//! fewer events. `CAIRNDB_SCHEDULE_STREAMS=3` checks everything with two streams, the uploads and
//! the deletions, then three streams, either alone or with the uploads and fewer events: a minute
//! in a release build, as the workflow `long-checks.yml` runs it. Everything at once with three
//! streams has too many states for the memory of a common computer.
//!
//! How long a stream waits that the relay does not have grows, and the schedule is told the time;
//! here each such wait may be the shortest or a longer one, which covers any way it can grow.
//!
//! Two earlier rules ([`earlier`]) are checked too, and the check must find what is wrong with them.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Debug;
use std::hash::{DefaultHasher, Hash, Hasher};

use super::schedule::{Able, Candidate, Schedule, Stream};
use earlier::{FrontAgain, OthersFirst};

mod earlier;

/// `retryLater`, the unit of time here, and the time a request may go unanswered.
const LATER: u64 = 1;
const SILENT: u64 = 5;

/// A longer wait, after the relay did not have a stream for some time.
const LONG: u64 = 3;

/// A candidate, with the streams by number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Who {
    Stream(u8),
    Deletion,
    Upload,
}

/// How a request ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Part,
    /// The same, and it took all its time.
    SlowPart,
    Whole,
    /// A part, after so many of a few bytes that the stream is left for later.
    Drips,
    Refused,
    /// The relay cannot be reached, or refuses as it would any.
    Holds,
    /// None came: time passed, then as `Holds`.
    Silent,
    Missing,
    /// The same, and it waits `LONG`.
    MissingAgain,
    /// The bytes that came are thrown away, and it waits `LONG`.
    Discarded,
    StorageFails,
}

/// A rule for the order.
trait Rule: Clone + Debug {
    fn read_asks(&mut self, stream: u8);
    fn option_wants(&mut self, stream: u8);
    fn next(&mut self, able: Able) -> Option<Who>;
    fn sent(&mut self, who: Who);
    /// The request of `who` ended with `answer`.
    fn answered(&mut self, who: Who, answer: Answer, now: u64);
    /// Sync stops, which forgets the request of `out`, and starts.
    fn restarts(&mut self, out: Option<Who>);
    fn time(&mut self, now: u64);
    fn wakes_at(&self) -> Option<u64>;
    fn wants(&self, stream: u8) -> bool;
    /// Whether `stream` could be the next: it waits for nothing.
    fn ready(&self, stream: u8) -> bool;
    /// Whether a read waits for `stream`, and that waits longer than `LATER`.
    fn read_waits_long(&self, _stream: u8, _now: u64) -> bool {
        false
    }
    /// The state, with times from `now` and turns by their order: all but what it holds of each
    /// stream, and that. Streams of which it holds the same are interchangeable.
    fn key(&self, now: u64) -> Vec<u8>;
    fn key_of(&self, stream: u8, now: u64) -> [u8; 3];
}

fn stream(n: u8) -> Stream {
    ([n; 32], 1)
}

fn candidate(who: Who) -> Candidate {
    match who {
        Who::Stream(n) => Candidate::Download(stream(n)),
        Who::Deletion => Candidate::Deletion,
        Who::Upload => Candidate::Upload,
    }
}

impl Rule for Schedule {
    fn read_asks(&mut self, n: u8) {
        Schedule::read_asks(self, stream(n));
    }

    fn option_wants(&mut self, n: u8) {
        Schedule::option_wants(self, stream(n));
    }

    fn next(&mut self, able: Able) -> Option<Who> {
        Schedule::next(self, able).map(|candidate| match candidate {
            Candidate::Download(stream) => Who::Stream(stream.0[0]),
            Candidate::Deletion => Who::Deletion,
            Candidate::Upload => Who::Upload,
        })
    }

    fn sent(&mut self, who: Who) {
        Schedule::sent(self, candidate(who));
    }

    fn answered(&mut self, who: Who, answer: Answer, now: u64) {
        let Who::Stream(n) = who else {
            if !matches!(answer, Answer::Part | Answer::Whole) {
                self.failed(candidate(who));
            }
            return;
        };
        let (stream, at) = (stream(n), now + LATER);
        match answer {
            Answer::Part => assert!(!self.part_came(stream, u64::MAX)),
            Answer::SlowPart => {
                assert!(!self.part_came(stream, u64::MAX));
                self.ran_out_of_time(stream);
            }
            Answer::Drips => {
                assert!(self.part_came(stream, 0));
                self.wait(stream, at);
            }
            Answer::Whole => self.done(stream),
            // Too many of them count as `Holds`, which may come at any time here.
            Answer::Refused => self.wait(stream, at),
            Answer::Holds | Answer::Silent => self.hold(stream, at),
            Answer::Missing | Answer::MissingAgain | Answer::Discarded | Answer::StorageFails => {
                let at = match answer {
                    Answer::MissingAgain | Answer::Discarded => now + LONG,
                    _ => at,
                };
                if answer == Answer::Discarded {
                    self.discarded(stream);
                }
                if answer == Answer::StorageFails && !self.read_waits(stream) {
                    self.pause_option(at);
                }
                if self.option_wanted(stream) {
                    self.end_for_read(stream, at);
                    if answer == Answer::Discarded {
                        self.keep_waiting(stream.0, at);
                    }
                } else {
                    self.gone(stream);
                }
            }
        }
    }

    fn restarts(&mut self, out: Option<Who>) {
        if let Some(who) = out {
            self.forgotten(candidate(who));
        }
        self.try_again();
    }

    fn time(&mut self, now: u64) {
        Schedule::time(self, now);
    }

    fn wakes_at(&self) -> Option<u64> {
        Schedule::wakes_at(self)
    }

    fn wants(&self, n: u8) -> bool {
        self.read_waits(stream(n)) || self.option_wanted(stream(n))
    }

    fn ready(&self, n: u8) -> bool {
        self.could_go(stream(n))
    }

    fn read_waits_long(&self, n: u8, now: u64) -> bool {
        let [_, place, _] = self.state_of(stream(n), now);
        self.read_waits(stream(n)) && (LATER + 1..=LONG).contains(&u64::from(place))
    }

    fn key(&self, now: u64) -> Vec<u8> {
        self.state(now)
    }

    fn key_of(&self, n: u8, now: u64) -> [u8; 3] {
        self.state_of(stream(n), now)
    }
}

/// How long until `at`, 0 for no time.
pub(super) fn ahead(at: Option<u64>, now: u64) -> u8 {
    at.map_or(0, |at| u8::try_from(at - now).unwrap_or(u8::MAX))
}

pub(super) fn small(count: usize) -> u8 {
    u8::try_from(count).unwrap_or(u8::MAX)
}

/// The world a rule is checked in.
#[derive(Clone, Debug)]
struct World<R> {
    rule: R,
    now: u64,
    out: Option<Who>,
    /// The victim is good from now on.
    good: bool,
    /// The request out went while the victim could have gone.
    passed_over: bool,
    /// How many such requests gained nothing since the victim was good, wanted and not sent.
    fruitless: u8,
    /// The streams a read asked for since the host last heard.
    late: BTreeSet<u8>,
    /// The streams whose bytes were thrown away, and until when no read has asked again.
    discarded: BTreeMap<u8, u64>,
    /// One of them was asked for before that, or another still waited after sync stopped and
    /// started.
    wrong_wait: bool,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = "shown in the trace of a fault")]
enum Event {
    ReadAsks(u8),
    /// The host hears of it only at its next call.
    ReadAsksUnheard(u8),
    OptionWants(u8),
    Time,
    Restarts,
    VictimIsGood,
    Answered(Who, Answer),
}

/// What is checked.
#[derive(Clone, Copy, Debug)]
struct Check {
    /// How many streams there are.
    streams: u8,
    /// Whether uploads and deletions take part. They may fail as often as they are sent: that
    /// is worse than the host's own waits for them.
    uploads: bool,
    deletions: bool,
    victim: Who,
    /// The streams that reads ask for, those the option wants, and how a download that is not
    /// the victim's may end.
    reads: &'static [u8],
    option: &'static [u8],
    answers: &'static [Answer],
    /// Whether sync may stop and start.
    restarts: bool,
}

const STREAMS: &[u8] = &[0, 1, 2, 3];
const ANSWERS: &[Answer] = &[
    Answer::Part,
    Answer::SlowPart,
    Answer::Whole,
    Answer::Drips,
    Answer::Refused,
    Answer::Holds,
    Answer::Silent,
    Answer::Missing,
    Answer::MissingAgain,
    Answer::Discarded,
    Answer::StorageFails,
];

const FEWER_ANSWERS: &[Answer] = &[
    Answer::Part,
    Answer::Drips,
    Answer::Refused,
    Answer::Holds,
    Answer::Silent,
];

impl<R: Rule> World<R> {
    /// A read asks for stream `n`, which ends any wait of it.
    fn read_asks(&mut self, n: u8) {
        self.discarded.remove(&n);
        self.rule.read_asks(n);
    }

    /// The request that was out gained nothing.
    fn count_fruitless(&mut self) {
        if std::mem::take(&mut self.passed_over) && self.good {
            self.fruitless += 1;
        }
    }
}

impl Check {
    /// Any event may come, for `streams` streams.
    fn of_all(streams: u8, deletions: bool, victim: Who) -> Self {
        Self {
            streams,
            uploads: true,
            deletions,
            victim,
            reads: &STREAMS[..usize::from(streams)],
            option: &STREAMS[..usize::from(streams)],
            answers: ANSWERS,
            restarts: true,
        }
    }

    /// The most requests that gain nothing before a candidate that could go is sent: two for
    /// each other candidate.
    fn most(&self) -> u8 {
        2 * (self.streams - 1 + u8::from(self.uploads) + u8::from(self.deletions))
    }

    fn wanted<R: Rule>(&self, world: &World<R>) -> bool {
        match self.victim {
            Who::Stream(n) => world.rule.wants(n),
            // There is always one to make.
            _ => true,
        }
    }

    fn victim_ready<R: Rule>(&self, world: &World<R>) -> bool {
        match self.victim {
            Who::Stream(n) => world.rule.ready(n),
            _ => true,
        }
    }

    /// The events that can come in `world`.
    fn events<R: Rule>(&self, world: &World<R>) -> Vec<Event> {
        let mut events = vec![Event::Time];
        if self.restarts {
            events.push(Event::Restarts);
        }
        if !world.good {
            events.push(Event::VictimIsGood);
        }
        events.extend(self.option.iter().map(|n| Event::OptionWants(*n)));
        for n in self.reads {
            events.push(Event::ReadAsks(*n));
            if world.out.is_some() {
                events.push(Event::ReadAsksUnheard(*n));
            }
        }
        if let Some(who) = world.out {
            let answers = match who {
                _ if world.good && who == self.victim => &[Answer::Part, Answer::Whole],
                Who::Stream(_) => self.answers,
                _ => &[Answer::Whole, Answer::Refused, Answer::Silent],
            };
            events.extend(answers.iter().map(|answer| Event::Answered(who, *answer)));
        }
        events
    }

    /// What `event` makes of `world`; the host starts the next request at once. Several, since
    /// there may or may not be an upload or a deletion to make.
    fn step<R: Rule>(&self, world: &World<R>, event: Event) -> Vec<World<R>> {
        let mut world = world.clone();
        match event {
            Event::ReadAsks(n) => world.read_asks(n),
            Event::ReadAsksUnheard(n) => {
                world.late.insert(n);
                return vec![world];
            }
            Event::OptionWants(n) => world.rule.option_wants(n),
            Event::Time => world.now += 1,
            Event::Restarts => {
                let out = world.out.take();
                world.count_fruitless();
                world.rule.restarts(out);
                world.wrong_wait |= (0..self.streams).any(|n| {
                    world.rule.wants(n) && !world.discarded.contains_key(&n) && !world.rule.ready(n)
                });
            }
            Event::VictimIsGood => world.good = true,
            Event::Answered(who, answer) => {
                world.out = None;
                if answer == Answer::Silent {
                    world.now += SILENT;
                    world.rule.time(world.now);
                }
                world.rule.answered(who, answer, world.now);
                if let (Who::Stream(n), Answer::Discarded) = (who, answer)
                    && world.rule.wants(n)
                {
                    world.discarded.insert(n, world.now + LONG);
                }
                if matches!(answer, Answer::Part | Answer::SlowPart | Answer::Whole) {
                    world.passed_over = false;
                } else {
                    world.count_fruitless();
                }
            }
        }
        for n in std::mem::take(&mut world.late) {
            world.read_asks(n);
        }
        world.rule.time(world.now);
        world.discarded.retain(|_, until| *until > world.now);
        if !world.good || !self.wanted(&world) {
            world.fruitless = 0;
        }
        if world.out.is_some() {
            return vec![world];
        }
        let may = |can: bool, who| match (can, world.good && self.victim == who) {
            (false, _) => &[false][..],
            (true, true) => &[true],
            (true, false) => &[false, true],
        };
        let mut worlds = Vec::new();
        for uploads in may(self.uploads, Who::Upload) {
            for deletions in may(self.deletions, Who::Deletion) {
                let able = Able {
                    deletions: *deletions,
                    uploads: *uploads,
                };
                self.start_next(world.clone(), able, &mut worlds);
            }
        }
        worlds
    }

    /// Starts the next request, or finds that it cannot be made, and then the one after.
    fn start_next<R: Rule>(&self, mut world: World<R>, able: Able, worlds: &mut Vec<World<R>>) {
        let victim_could = self.victim_ready(&world);
        let Some(who) = world.rule.next(able) else {
            worlds.push(world);
            return;
        };
        if matches!(who, Who::Stream(_)) && !(world.good && who == self.victim) {
            for answer in [Answer::Missing, Answer::StorageFails] {
                if self.answers.contains(&answer) {
                    let mut world = world.clone();
                    world.rule.answered(who, answer, world.now);
                    // The next is tried at once; but if this one paused the option, it counts
                    // as a request would.
                    world.passed_over = victim_could && !self.victim_ready(&world);
                    world.count_fruitless();
                    if !self.wanted(&world) {
                        world.fruitless = 0;
                    }
                    self.start_next(world, able, worlds);
                }
            }
        }
        world.rule.sent(who);
        world.wrong_wait |= matches!(who, Who::Stream(n) if world.discarded.contains_key(&n));
        world.out = Some(who);
        world.passed_over = victim_could && who != self.victim;
        if who == self.victim {
            world.fruitless = 0;
        }
        worlds.push(world);
    }

    /// Whether the property does not hold in `world`.
    fn broken<R: Rule>(&self, world: &World<R>) -> bool {
        let stuck = world.good
            && world.out.is_none()
            && self.wanted(world)
            && world.rule.wakes_at().is_none_or(|at| at <= world.now);
        let read_waits_long = (0..self.streams).any(|n| world.rule.read_waits_long(n, world.now));
        stuck || read_waits_long || world.wrong_wait || world.fruitless > self.most()
    }

    /// A number for the state of `world`, the same for the same state: the times count from
    /// now, and streams but the victim may change places.
    fn key<R: Rule>(&self, world: &World<R>) -> u64 {
        let mut key = world.rule.key(world.now);
        key.extend([
            u8::from(world.out == Some(Who::Deletion)),
            u8::from(world.out == Some(Who::Upload)),
            u8::from(world.good),
            u8::from(world.passed_over),
            world.fruitless,
        ]);
        let mut streams: Vec<_> = (0..self.streams)
            .map(|n| {
                (
                    self.victim == Who::Stream(n),
                    world.out == Some(Who::Stream(n)),
                    world.late.contains(&n),
                    ahead(world.discarded.get(&n).copied(), world.now),
                    // Which it is matters if not all may come for it.
                    if self.reads == self.option { 0 } else { n },
                    world.rule.key_of(n, world.now),
                )
            })
            .collect();
        streams.sort_unstable();
        let mut hasher = DefaultHasher::new();
        (key, streams).hash(&mut hasher);
        hasher.finish()
    }

    /// Visits every state `rule` can reach: how many there are, and the most requests that
    /// gained nothing before the victim's; or the events up to the first state that breaks the
    /// property.
    fn run<R: Rule>(&self, rule: R) -> Result<(usize, u8), Vec<Event>> {
        let start = World {
            rule,
            now: 0,
            out: None,
            good: false,
            passed_over: false,
            fruitless: 0,
            late: BTreeSet::new(),
            discarded: BTreeMap::new(),
            wrong_wait: false,
        };
        let mut most = 0;
        let mut seen = HashSet::from([self.key(&start)]);
        // How each state was first reached, by its number.
        let mut from: Vec<Option<(usize, Event)>> = vec![None];
        let mut to_visit = VecDeque::from([(0, start)]);
        while let Some((at, world)) = to_visit.pop_front() {
            for event in self.events(&world) {
                for next in self.step(&world, event) {
                    if self.broken(&next) {
                        let mut trace = vec![event];
                        let mut at = at;
                        while let Some((before, event)) = from[at] {
                            trace.push(event);
                            at = before;
                        }
                        trace.reverse();
                        return Err(trace);
                    }
                    most = most.max(next.fruitless);
                    if seen.insert(self.key(&next)) {
                        to_visit.push_back((from.len(), next));
                        from.push(Some((at, event)));
                    }
                }
            }
        }
        Ok((seen.len(), most))
    }
}

/// The property holds for a stream, for the uploads and for the deletions, whatever comes.
#[test]
fn a_transfer_that_is_good_is_sent_however_the_others_fail() {
    let larger: Option<u8> = std::env::var("CAIRNDB_SCHEDULE_STREAMS")
        .ok()
        .and_then(|n| n.parse().ok());
    let checks = match larger {
        Some(streams) => {
            let mut checks = [Who::Stream(0), Who::Upload, Who::Deletion]
                .map(|victim| Check::of_all(streams - 1, true, victim))
                .to_vec();
            checks.push(Check {
                uploads: false,
                ..Check::of_all(streams, false, Who::Stream(0))
            });
            checks.push(Check {
                answers: FEWER_ANSWERS,
                restarts: false,
                ..Check::of_all(streams, false, Who::Stream(0))
            });
            checks
        }
        None => vec![
            Check {
                answers: FEWER_ANSWERS,
                restarts: false,
                ..Check::of_all(2, false, Who::Stream(0))
            },
            Check {
                uploads: false,
                ..Check::of_all(2, false, Who::Stream(0))
            },
            Check::of_all(1, true, Who::Upload),
            Check::of_all(1, true, Who::Deletion),
        ],
    };
    for check in checks {
        match check.run(Schedule::default()) {
            Ok((states, most)) => println!(
                "{} streams, uploads {}, deletions {}, {:?}: {states} states, at most {most} \
                 requests that gained nothing, of {} allowed",
                check.streams,
                check.uploads,
                check.deletions,
                check.victim,
                check.most()
            ),
            Err(trace) => panic!("{check:?}: {trace:#?}"),
        }
    }
}

/// The check finds what was wrong with two earlier rules, which this one does right. A read's
/// stream, 0, may fail before it is good; the option wants two that never come. With the first
/// rule one that failed kept every other away; with the second the two took turns, and the
/// read's was never sent again.
#[test]
fn the_check_finds_the_faults_of_earlier_rules() {
    let check = Check {
        uploads: false,
        reads: &[0],
        option: &[1, 2],
        answers: &[Answer::Holds],
        restarts: false,
        ..Check::of_all(3, false, Who::Stream(0))
    };
    for trace in [
        check.run(FrontAgain::default()),
        check.run(OthersFirst::default()),
    ] {
        println!("{trace:?}");
        trace.unwrap_err();
    }
    check.run(Schedule::default()).unwrap();
}
