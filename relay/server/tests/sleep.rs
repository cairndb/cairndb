//! A relay whose host drops its memory while the sockets stay open (`Relay::save_connection`
//! and the rest of the module `sleep`): a new relay goes on with each connection, a token whose
//! connection is gone ends within 10 minutes, and the relay says until when it must stay awake
//! so that no limit is passed by letting it sleep.

mod common;

use cairndb_relay::{Relay, RelayStore, Settings};
use cairndb_sync::protocol::{Body, ErrorCode};
use common::*;

/// How long the host waits before it drops the relay's memory.
const QUIET: u64 = 10_000;
const MINUTE: u64 = 60_000;

impl World {
    /// The host drops the relay's memory and builds it again with the connections `kept`.
    fn sleep(&mut self, kept: &[u64]) {
        let saved: Vec<_> = kept
            .iter()
            .map(|id| (*id, self.relay.save_connection(*id).expect("open")))
            .collect();
        self.relay = Relay::new(Settings::new(ORIGIN), self.relay.store().clone());
        for (id, bytes) in saved {
            assert!(self.relay.restore_connection(id, &bytes));
        }
        self.relay.woke(self.now).unwrap();
    }
}

#[test]
fn a_connection_goes_on_after_a_sleep() {
    let mut world = World::new();
    world.now += MINUTE / 2;
    world.sleep(&[A, B, X]);
    // B is still logged in: its request is answered, and A hears of its batch.
    let heads = world.request(
        B,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID],
        },
    );
    assert!(!matches!(heads, Body::Error { .. }), "{heads:?}");
    // X still is not, and its challenge from before the sleep is not lost.
    let refused = world.request(
        X,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID],
        },
    );
    assert!(
        matches!(refused, Body::Error { code, .. } if code == ErrorCode::Unauthenticated.code())
    );
    // Saved again, a connection is the same bytes.
    let before = world.relay.save_connection(A).unwrap();
    world.sleep(&[A, B, X]);
    assert_eq!(world.relay.save_connection(A).unwrap(), before);
}

#[test]
fn silence_counts_across_a_sleep() {
    let mut world = World::new();
    world.sleep(&[A, B]);
    let due = world.relay.wakes_at().expect("the silence of A and B");
    assert_eq!(due, world.now + 90_000);
    world.now = due;
    assert_eq!(world.relay.tick(world.now).len(), 2, "both are closed");
}

#[test]
fn a_token_whose_connection_is_gone_ends_in_ten_minutes() {
    let mut world = World::new();
    let hours = |world: &World| {
        world
            .relay
            .store()
            .sessions_after(world.now + 11 * MINUTE)
            .unwrap()
    };
    assert_eq!(hours(&world).len(), 2, "A's and B's");
    // B's connection is lost without a word while the relay sleeps.
    world.sleep(&[A]);
    assert_eq!(hours(&world).len(), 1, "only A's goes on");
    let ending = world
        .relay
        .store()
        .sessions_after(world.now + 9 * MINUTE)
        .unwrap();
    assert_eq!(ending.len(), 2, "B's still ends as after any close");
}

#[test]
fn a_relay_stays_awake_while_forgetting_would_pass_a_limit() {
    let mut world = World::new();
    world.sleep(&[A, B, X]);
    assert_eq!(
        world.relay.awake_until(QUIET, world.now),
        None,
        "nothing counts"
    );
    // One login in 10 seconds is 6 a minute, below 10: it may be forgotten. Two may not.
    world.log_in(A, &world.a.clone());
    assert_eq!(world.relay.awake_until(QUIET, world.now), None);
    world.now += 1_000;
    world.log_in(A, &world.a.clone());
    let until = world.now + MINUTE;
    assert_eq!(world.relay.awake_until(QUIET, world.now), Some(until));
    assert_eq!(world.relay.awake_until(QUIET, until), None);
}

#[test]
fn bytes_that_are_no_connection_are_not_taken() {
    let mut world = World::new();
    let saved = world.relay.save_connection(A).unwrap();
    assert!(world.relay.save_connection(99).is_none());
    for end in 0..saved.len() {
        assert!(!world.relay.restore_connection(9, &saved[..end]), "{end}");
    }
    let mut longer = saved.clone();
    longer.push(0);
    assert!(!world.relay.restore_connection(9, &longer));
    let mut other_form = saved;
    other_form[0] = 0;
    assert!(!world.relay.restore_connection(9, &other_form));
    assert!(world.relay.save_connection(9).is_none());
}

#[test]
fn silence_is_checked_only_as_often_as_the_setting_says() {
    let mut settings = Settings::new(ORIGIN);
    settings.silence_check = 10 * MINUTE + 1;
    assert!(settings.check().is_err(), "at most 10 minutes");
    settings.silence_check = 10 * MINUTE;
    settings.check().unwrap();

    let mut world = World::new();
    let saved = world.relay.save_connection(A).unwrap();
    world.relay = Relay::new(settings, world.relay.store().clone());
    assert!(world.relay.restore_connection(A, &saved));
    world.relay.woke(world.now).unwrap();
    // A pings every 25 seconds for 5 minutes. After the first check the next is 10 minutes on.
    let start = world.now;
    let mut ticks = 0;
    while world.now < start + 5 * MINUTE {
        world.now += 25_000;
        assert!(!matches!(world.request(A, Body::Ping), Body::Error { .. }));
        if world.relay.wakes_at().is_some_and(|at| at <= world.now) {
            assert!(world.relay.tick(world.now).is_empty());
            ticks += 1;
        }
    }
    assert_eq!(ticks, 1);
    // A goes silent: it is closed at that check, not later.
    let due = world.relay.wakes_at().unwrap();
    assert!(due <= start + 100_000 + 10 * MINUTE);
    assert_eq!(world.relay.tick(due).len(), 1);
    assert!(world.relay.save_connection(A).is_none());
}
