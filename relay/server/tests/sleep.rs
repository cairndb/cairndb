//! A relay whose host drops its memory while the sockets stay open (`Relay::save_connection`
//! and the rest of the module `sleep`): a new relay goes on with each connection, a token whose
//! connection is gone ends within 10 minutes, and the relay says until when it must stay awake
//! so that no limit is passed by letting it sleep.

mod common;

use cairndb_relay::{Output, Relay, RelayStore, Settings};
use cairndb_sync::device_list::device_id;
use cairndb_sync::protocol::{Body, ErrorCode, Message, login};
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
    let Body::Challenge { nonce, .. } = world.request(X, Body::GetChallenge) else {
        panic!("a challenge");
    };
    world.now += MINUTE / 2;
    // A hears of B's first batch at once. The next, a moment later, waits for its second, and
    // the relay sleeps before that.
    let device = device_id(&SYNC_ID, &world.b.public_keys().fingerprint());
    let heads = |out: &[Output]| {
        out.iter()
            .filter(|o| matches!(o, Output::Send { to: A, .. }))
            .count()
    };
    let put = |world: &mut World, number| {
        let body = Body::PutBatches {
            sync_id: SYNC_ID,
            batches: vec![batch(device, number, 1, 5)],
        };
        let bytes = Message::new(900 + u32::try_from(number).unwrap(), body).encode();
        world.relay.receive(B, &bytes, world.now, &SEEDED)
    };
    let first = put(&mut world, 1);
    assert_eq!(heads(&first), 1, "{first:?}");
    let second = put(&mut world, 2);
    assert_eq!(heads(&second), 0, "held back");
    world.sleep(&[A, B, X]);
    world.now += 1_000;
    let out = world.relay.tick(world.now);
    assert_eq!(heads(&out), 1, "told after the sleep");
    // B is still logged in: its request is answered.
    let heads = world.request(
        B,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID],
        },
    );
    assert!(!matches!(heads, Body::Error { .. }), "{heads:?}");
    // X still is not.
    let refused = world.request(
        X,
        Body::GetHeads {
            sync_ids: vec![SYNC_ID],
        },
    );
    assert!(
        matches!(refused, Body::Error { code, .. } if code == ErrorCode::Unauthenticated.code())
    );
    // Its challenge from before the sleep still stands: it logs in with it.
    let login = login(&world.b.clone(), ORIGIN, &nonce, &[SYNC_ID], &SEEDED).unwrap();
    let logged_in = world.request(X, login);
    assert!(
        matches!(logged_in, Body::LoginResult { .. }),
        "{logged_in:?}"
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

/// A host that restores connections meets only bytes of its own form: a change of what is saved
/// needs a new form, and this test's bytes with it.
#[test]
fn the_saved_form_does_not_change_unnoticed() {
    let mut relay = Relay::new(Settings::new(ORIGIN), cairndb_relay::MemoryStore::new());
    let address = "0.0.18.52".parse().unwrap();
    relay
        .connect(7, address, None, 1_000, &Zeros)
        .expect("a place");
    let saved = relay.save_connection(7).unwrap();
    // The form, the connection's id, its address as a text, the nonce.
    let mut form = vec![1, 0, 0, 0, 0, 0, 0, 0, 9];
    form.extend(b"0.0.18.52");
    assert_eq!(saved[..18], form);
    assert_eq!(saved.len(), 133);
    // All of it, by its sum: each byte times its place.
    let sum: usize = saved
        .iter()
        .zip(1..)
        .map(|(b, at)| usize::from(*b) * at)
        .sum();
    assert_eq!(sum, 71_654);
}

/// No randomness, for bytes that are the same on every run.
struct Zeros;

impl cairndb_crypto::RandomSource for Zeros {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        bytes.fill(0);
        Ok(())
    }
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
            assert_eq!(world.relay.tick(world.now), Vec::new());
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

/// The host wakes the relay for a mailbox's end, though no connection is left.
#[test]
fn a_mailbox_wakes_the_relay_at_its_end() {
    let mut world = World::new();
    let put = |slot| Body::MailboxPut {
        mailbox: [3; 16],
        slot,
        body: vec![1; 40],
    };
    assert_eq!(world.request(X, put(1)), Body::Ok);
    let end = world.now + 10 * MINUTE;
    for connection in [A, B, X] {
        world.relay.close(connection, world.now);
    }
    world.sleep(&[]);
    // It may be asked for sooner than needed, never later.
    while let Some(at) = world.relay.wakes_at().filter(|at| *at < end) {
        world.relay.tick(at);
        assert!(
            world
                .relay
                .store()
                .mailbox_slot(&[3; 16], 1)
                .unwrap()
                .is_some()
        );
    }
    assert_eq!(world.relay.wakes_at(), Some(end));
    world.relay.tick(end);
    assert_eq!(
        world.relay.store().mailbox_slot(&[3; 16], 1).unwrap(),
        None,
        "deleted"
    );
    assert_eq!(world.relay.wakes_at(), None);
}
