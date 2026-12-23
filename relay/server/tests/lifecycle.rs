//! The relay as its server stops: `goodbye` `unavailable` to every connection, and tokens that
//! end 10 minutes later (`spec/sync.md` section 4.2).

mod common;

use cairndb_crypto::PrivateKeys;
use cairndb_relay::Output;
use cairndb_sync::protocol::{Body, ErrorCode};
use common::*;

#[test]
fn stopping_says_goodbye_to_every_connection() {
    let mut world = World::new();
    let token = world.token(A);
    let out = world.relay.stop(world.now, 5_000);
    for connection in [A, B, X] {
        let goodbye = Body::Goodbye {
            code: ErrorCode::Unavailable.code(),
            retry_after: 5_000,
        };
        assert_eq!(reply(&out, connection, 0), Some(goodbye));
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
    let report = |keys: &PrivateKeys| {
        // The relay reads the clear header; filler stands for the seal.
        let mut report = vec![0x04, 0, 1];
        report.extend(SYNC_ID);
        report.extend(1_u32.to_be_bytes());
        report.extend(keys.public_keys().fingerprint());
        report.extend(1_u64.to_be_bytes());
        report.extend([7; 200]);
        report
    };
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
