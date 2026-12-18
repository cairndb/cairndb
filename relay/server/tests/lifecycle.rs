//! The relay as its server stops: `goodbye` `unavailable` to every connection, and tokens that
//! end 10 minutes later (`spec/sync.md` section 4.2).

mod common;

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
