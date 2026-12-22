//! Downloads under random faults of the relay and the storage (`spec/sync.md` section 7.10,
//! "Downloading").

use std::collections::BTreeSet;

use cairndb::attachments::{Attachments, ContentState, ReadTry};
use cairndb::sync::AttachmentDownload;

use super::attachment_options::{devices_with, downloading};
use super::attachments::{cairndb_deadline, content};
use super::downloading::{INTERNAL, Step};
use super::*;

/// splitmix64, seeded, so that a run can be repeated.
pub(crate) struct Random(pub(crate) u64);

impl Random {
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

/// How long a download that can be had may take, in seconds, while `others` keep failing: two
/// requests of each that are never answered, and the one out, each with the wait after it, and
/// this download's own wait.
pub(crate) fn longest_wait(others: u64) -> u64 {
    (2 * others + 1) * (cairndb_deadline() / 1_000 + 61) + 61
}

/// Whatever the relay answers, the storage does and the app reads: a read that waits gets its
/// content, an error, or goes on while its host has a time to be called again; and once the
/// relay and the storage work, every file comes in a bounded time, but for two that keep failing
/// and an attachment that gives a false length, which hold back no other: also for a read that
/// asked before, and heard nothing yet.
///
/// The number of runs comes from `CAIRNDB_DOWNLOAD_CASES`: 2 by default, one with `all` and one on
/// demand, since each takes some seconds; `long-checks.yml` runs many.
#[test]
fn a_waiting_read_always_ends_whatever_the_relay_and_the_storage_do() {
    let cases = std::env::var("CAIRNDB_DOWNLOAD_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(2);
    for seed in 0..cases {
        random_downloads(seed);
    }
}

const KEYS: [&str; 4] = ["k1", "k2", "k3", "k4"];

/// Names the content of `k2` with a false length.
const FALSE: &str = "k5";

#[allow(
    clippy::too_many_lines,
    reason = "one step after another, each named in the failure"
)]
fn random_downloads(seed: u64) {
    let mut random = Random(seed);
    let all = seed.is_multiple_of(2);
    let (mut world, a, b) = devices_with(downloading(if all {
        AttachmentDownload::All
    } else {
        AttachmentDownload::OnDemand
    }));
    world.give_switches(b);
    world.pause(b);
    let mut addresses = BTreeMap::new();
    for (n, key) in KEYS.into_iter().enumerate() {
        // One of more than one part.
        let size = if n == 1 { 1_500_000 } else { 3_000 };
        addresses.insert(key, world.stored(a, key, &content(100 + n as u8, size)));
    }
    world.name_at_another_length(a, "k2", FALSE, 3_000_000);
    world.go_on(b);
    let mut waits = BTreeSet::new();
    let mut failing = None;
    let mut done = Vec::new();
    for _ in 0..40 {
        let key = KEYS[random.below(4) as usize];
        let address = addresses[key];
        // The false one is only read.
        let read = [key, FALSE][usize::from(random.below(5) == 0)];
        let step = match random.below(9) {
            0 | 1 => {
                waits.insert(read);
                let _ = world.look(b, read, ReadTry::First);
                format!("read {read}")
            }
            2 | 3 => {
                let part = |bytes: usize, size| BlobAnswer::Part {
                    bytes: vec![7; bytes],
                    size,
                    out_of_time: false,
                };
                let answer = match random.below(7) {
                    0 => None,
                    1 => Some(BlobAnswer::Failed),
                    2 => Some(BlobAnswer::Refused(ErrorCode::BlobNotFound)),
                    3 => Some(BlobAnswer::Refused(ErrorCode::RateLimited)),
                    4 => Some(part(0, 0)),
                    5 => Some(part(3, 3)),
                    _ => Some(INTERNAL),
                };
                let step = format!("{key} answers {answer:?}");
                world.bad_parts.insert(address, answer);
                step
            }
            4 => {
                world.bad_parts.remove(&address);
                format!("{key} answers rightly")
            }
            5 => {
                // A switch is itself content: it is thrown while the store works.
                if let Some(step) = failing.take() {
                    world.fail(b, step, false);
                    "the store works".to_owned()
                } else {
                    let step = [Step::Begin, Step::Part, Step::Drop][random.below(3) as usize];
                    failing = Some(step);
                    world.fail(b, step, true);
                    format!("{step:?} fails")
                }
            }
            6 => {
                let released = world.devices[b]
                    .db()
                    .release_attachment("items", key, "photo");
                format!("release {key}: {released:?}")
            }
            7 => {
                world.pass(1 + random.below(20));
                "a while".to_owned()
            }
            _ => {
                // The time a request may take, or a wait.
                world.now += random.below(cairndb_deadline());
                world.pass(1);
                "a long while".to_owned()
            }
        };
        done.push(step);
        waits.retain(|key| {
            let Some(error) = world.look(b, key, ReadTry::Again) else {
                return false;
            };
            if !error.contains("downloading") {
                return false;
            }
            let now = world.now;
            let wakes = world.devices[b].host.as_ref().unwrap().wakes_at();
            let bound = now + cairndb_deadline();
            assert!(
                wakes.is_some_and(|at| at > now && at <= bound),
                "seed {seed}: {key} waits, and its host wakes at {wakes:?}, now {now}: {done:#?}"
            );
            true
        });
    }
    // The storage works, and the relay but for one file, which it never gives.
    if let Some(step) = failing {
        world.fail(b, step, false);
    }
    world.storage_fails = false;
    world.bad_parts.clear();
    let first = random.below(4) as usize;
    let failing = [
        KEYS[first],
        KEYS[(first + 1 + random.below(3) as usize) % 4],
    ];
    let mut faults = Vec::new();
    for key in failing {
        let fault =
            [None, Some(BlobAnswer::Failed), Some(INTERNAL)][random.below(3) as usize].clone();
        world.bad_parts.insert(addresses[key], fault.clone());
        faults.push((key, fault));
    }
    // Two uploads fail as if every other would.
    for (n, key) in ["u1", "u2"].into_iter().enumerate() {
        world.put_photo(b, key, &content(110 + n as u8, 3_000));
        let address = world.address(b, key);
        world.bad_blobs.insert(address, BlobAnswer::Failed);
    }
    // A read that waits already goes on as it is.
    for key in KEYS {
        if !waits.contains(key) {
            let _ = world.look(b, key, ReadTry::First);
        }
    }
    // The two, the false length, and the uploads.
    world.pass(longest_wait(4));
    for key in KEYS.into_iter().filter(|key| !failing.contains(key)) {
        assert_eq!(
            world.photo_state(b, key),
            ContentState::Local,
            "seed {seed}: {key}, while {faults:?}: {done:#?}"
        );
    }
    world.bad_parts.clear();
    world.bad_blobs.clear();
    world.pass(longest_wait(2));
    for key in failing {
        assert_eq!(
            world.look(b, key, ReadTry::Again),
            None,
            "seed {seed}: {key}, after {faults:?}: {done:#?}"
        );
    }
    // The stream at its right length is held: the false one is no attachment's content.
    let said = world.look(b, FALSE, ReadTry::First).unwrap();
    assert!(!said.contains("downloading"), "seed {seed}: {said}");
}
