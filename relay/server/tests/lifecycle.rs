//! The relay as its server stops: `goodbye` `unavailable` to every connection, and tokens that
//! end 10 minutes later (`spec/sync.md` section 4.2).

mod common;

use std::collections::BTreeMap;
use std::net::IpAddr;

use cairndb_relay::{MemoryStore, Output, Relay, RelayStore, Settings};
use cairndb_sync::protocol::{Body, ErrorCode};
use common::*;
use sha2::{Digest, Sha256};

#[test]
fn stopping_says_goodbye_to_every_connection() {
    let mut world = World::new();
    let token = world.token(A);
    let out = world.relay.stop(world.now, 5_000);
    for connection in [A, B, X] {
        let wait = told_wait(&out, connection);
        assert!(
            (5_000..5_010).contains(&wait),
            "three come back at once: {wait}"
        );
        assert!(out.contains(&Output::Close {
            connection,
            code: 1001
        }));
    }
    // The goodbye comes before the close, and the relay has forgotten them.
    assert!(matches!(out[0], Output::Send { .. }));
    assert_eq!(world.relay.stop(world.now, 5_000), Vec::new());
    // A's token still serves a blob transfer for 10 minutes, then ends.
    let (address, stopped) = ([0; 32], world.now);
    let length = |world: &mut World, now| {
        world
            .relay
            .blob_length(&token, None, &SYNC_ID, &address, now)
    };
    assert_eq!(length(&mut world, stopped + 9 * 60_000), Ok(None));
    assert_eq!(
        length(&mut world, stopped + 10 * 60_000),
        Err(ErrorCode::Unauthenticated)
    );
}

/// The wait of the `goodbye` `unavailable` to `connection`.
fn told_wait(out: &[Output], connection: u64) -> u64 {
    match reply(out, connection, 0) {
        Some(Body::Goodbye { code, retry_after }) if code == ErrorCode::Unavailable.code() => {
            retry_after
        }
        other => panic!("a goodbye, not {other:?}"),
    }
}

/// The devices of a large relay that stops are told different waits, the longest 25 seconds more
/// than the least, so that they do not all log in at one moment (`spec/sync.md` section 4.2).
#[test]
fn the_devices_of_a_large_relay_come_back_spread_out() {
    for (connections, longest) in [(5_000, 15_000), (10_000, 25_000), (30_000, 30_000)] {
        let mut relay = Relay::new(Settings::new(ORIGIN), MemoryStore::new());
        for id in 1..=connections {
            let address = IpAddr::from([192, 0, 2, 1]);
            relay.connect(id, address, None, 1_000, &SEEDED).unwrap();
        }
        let out = relay.stop(2_000, 5_000);
        let mut each_second = BTreeMap::new();
        let mut last = 0;
        for message in &out {
            let Output::Send { to, message } = message else {
                continue;
            };
            let wait = told_wait(
                &[Output::Send {
                    to: *to,
                    message: message.clone(),
                }],
                *to,
            );
            assert!(wait >= 5_000);
            *each_second.entry(wait / 1_000).or_insert(0) += 1;
            last = last.max(wait);
        }
        assert!(
            last <= longest && last > longest - 100,
            "{connections}: {last}"
        );
        let most = each_second.values().max().unwrap();
        assert!(
            *most <= (connections / 25).max(500),
            "{connections}: {most}"
        );
    }
}

/// A relay whose process or host failed wrote no end of its connections' tokens: they end 10
/// minutes after its next start, as after any close (`spec/sync.md` section 7.1 step 4). The
/// start writes nothing, so that many sessions do not hold it up and no failed write matters.
#[test]
fn tokens_end_ten_minutes_after_a_start_that_follows_a_failure() {
    let mut world = World::new();
    let old = world.token(A);
    let row = |world: &World| {
        let hash = Sha256::digest(old).into();
        world.relay.store().session(&hash).unwrap().unwrap()
    };
    let before = row(&world);
    let started = world.now + 60_000;
    world.now = started;
    world.restart();
    world.relay.start(started);
    assert_eq!(row(&world), before, "nothing is written");
    // One made after the start lasts its day, or until 10 minutes after its connection closes.
    let new = world.token(B);
    let minute = |n: u64| started + n * 60_000;
    let length = |world: &mut World, token, now| {
        world
            .relay
            .blob_length(token, None, &SYNC_ID, &[0; 32], now)
    };
    let ended = Err(ErrorCode::Unauthenticated);
    assert_eq!(length(&mut world, &old, minute(9)), Ok(None));
    assert_eq!(length(&mut world, &old, minute(10)), ended);
    assert_eq!(length(&mut world, &new, minute(10)), Ok(None));
    for connection in [A, B] {
        world.relay.still_there(connection, minute(60));
    }
    world.relay.tick(minute(60));
    assert_eq!(length(&mut world, &new, minute(60)), Ok(None));
    world.relay.close(B, minute(60));
    world.relay.tick(minute(69));
    assert_eq!(length(&mut world, &new, minute(69)), Ok(None));
    assert_eq!(length(&mut world, &new, minute(70)), ended);
}

/// A connection that sends nothing for 90 seconds is closed, unless the server says that its
/// client is still there, as while it reads a long message.
#[test]
fn a_client_that_is_still_there_is_not_silent() {
    let mut world = World::new();
    let start = world.now;
    world.relay.still_there(A, start + 60_000);
    let closed = |out: &[Output], id| {
        out.iter()
            .any(|o| matches!(o, Output::Close { connection, .. } if *connection == id))
    };
    let out = world.relay.tick(start + 90_000);
    assert!(closed(&out, B) && !closed(&out, A));
    let out = world.relay.tick(start + 150_000);
    assert!(closed(&out, A), "90 seconds after that");
}

/// `fetchReports` gives the others' reports: a device made its own (`spec/sync.md` section 5.2).
#[test]
fn a_device_is_not_sent_its_own_report() {
    let mut world = World::new();
    let (of_a, of_b) = (report(&world.a), report(&world.b));
    for (connection, report) in [(A, &of_a), (B, &of_b)] {
        let put = Body::PutReport {
            sync_id: SYNC_ID,
            report: report.clone(),
        };
        assert_eq!(world.request(connection, put), Body::Ok);
    }
    for (connection, other) in [(A, of_b), (B, of_a)] {
        let reports = world.request(connection, Body::FetchReports { sync_id: SYNC_ID });
        assert_eq!(
            reports,
            Body::Reports {
                sync_id: SYNC_ID,
                reports: vec![other]
            }
        );
    }
}
