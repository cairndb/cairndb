//! Grants the relay has no room for (`spec/sync.md` section 7.5, "No room").

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{GrantHeader, PrivateKeys, Seeds};

use super::super::DatabaseSync;
use super::super::tests::two;
use crate::device_list::KeyBytes;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::Action;
use crate::protocol::message::{Body, Outcome, Value};
use crate::protocol::options::SyncOptions;
use crate::protocol::status::State;
use crate::testing::World;

const MINUTE: u64 = 60_000;

fn answer(code: u64) -> Outcome {
    Outcome {
        code,
        value: Value::Null,
    }
}

/// A removes C, and the relay takes the removal but has no room for the new key's grants, asked at
/// `now`. What A keeps for its next start.
fn removed_without_room(world: &World, a: &mut DatabaseSync, now: u64) -> Vec<Vec<u8>> {
    let c = world.fingerprint('C');
    a.remove_now(&[c], &world.random, &mut Vec::new()).unwrap();
    let grants = a.outbox_grants.len();
    assert!(grants > 0);
    refuse(a, 1, now)
}

/// The relay takes the `entries` sent and refuses every grant with `quotaExceeded`.
fn refuse(a: &mut DatabaseSync, entries: usize, now: u64) -> Vec<Vec<u8>> {
    let grants = a.outbox_grants.len();
    let mut results = vec![answer(0); entries];
    results.extend(vec![answer(ErrorCode::QuotaExceeded.code()); grants]);
    let mut out = Vec::new();
    a.appended(entries, grants, &results, now, &mut out);
    let kept = out.into_iter().rev().find_map(|action| match action {
        Action::Outbox { grants, .. } => Some(grants),
        _ => None,
    });
    kept.expect("the outbox kept")
}

/// The next grants `a` sends within a day, asked at `now`, and when.
fn sent_again(a: &mut DatabaseSync, now: u64) -> (u64, Vec<Vec<u8>>) {
    let mut at = now;
    while at <= now + 24 * 60 * MINUTE {
        a.waits_tick(at);
        while let Some((body, _)) = a.next_request(at) {
            a.reply_came();
            if let Body::AppendEntries { grants, .. } = body {
                return (at, grants);
            }
        }
        at = a
            .wakes_at(true, true)
            .filter(|&wake| wake > at)
            .expect("a time to wake");
    }
    panic!("not sent again");
}

#[test]
fn a_grant_the_relay_has_no_room_for_is_sent_again() {
    let (world, mut a, _) = two();
    let kept = removed_without_room(&world, &mut a, 1_000);
    assert!(!kept.is_empty(), "a restart does not lose them");
    let error = a.status(State::Connecting).error;
    let error = error.expect("the app is told");
    assert_eq!(error.code, Some(ErrorCode::QuotaExceeded));
    let later = SyncOptions::default().retry_later;
    assert_eq!(error.retry_at, Some(1_000 + later));
    let (at, grants) = sent_again(&mut a, 1_000);
    assert_eq!((at, &grants), (1_000 + later, &kept));
    // Refused each time, they go less and less often, an hour apart at most.
    let (mut last, mut wait) = (at, 0);
    for _ in 0..8 {
        assert_eq!(refuse(&mut a, 0, last), kept);
        let (at, grants) = sent_again(&mut a, last);
        assert_eq!(grants, kept);
        assert!(at - last >= wait);
        (last, wait) = (at, at - last);
    }
    assert_eq!(wait, 60 * MINUTE);
    // Stored at last: nothing is left to send.
    let count = a.outbox_grants.len();
    let mut out = Vec::new();
    a.appended(0, count, &vec![answer(0); count], last, &mut out);
    assert!(a.outbox_grants.is_empty());
    assert!(matches!(&out[0], Action::Outbox { grants, .. } if grants.is_empty()));
}

#[test]
fn an_entry_does_not_wait_for_them() {
    let (world, mut a, b) = two();
    let kept = removed_without_room(&world, &mut a, 1_000);
    let b = b.fingerprint;
    a.remove_now(&[b], &world.random, &mut Vec::new()).unwrap();
    while let Some((body, _)) = a.next_request(1_001) {
        a.reply_came();
        if let Body::AppendEntries {
            entries, grants, ..
        } = body
        {
            assert_eq!(entries.len(), 1);
            assert!(!grants.iter().any(|grant| kept.contains(grant)));
            return;
        }
    }
    panic!("the removal waits");
}

#[test]
fn an_exchange_the_app_asks_for_sends_them_at_once() {
    let (world, mut a, _) = two();
    let kept = removed_without_room(&world, &mut a, 1_000);
    a.sync_now();
    let (at, grants) = sent_again(&mut a, 2_000);
    assert_eq!((at, &grants), (2_000, &kept));
    // Asked again and again, the next try by itself comes no later.
    for now in 2_000..2_006 {
        refuse(&mut a, 0, now);
        a.sync_now();
        assert_eq!(sent_again(&mut a, now).0, now);
    }
    refuse(&mut a, 0, 3_000);
    let later = SyncOptions::default().retry_later;
    assert_eq!(sent_again(&mut a, 3_000).0, 3_000 + later);
}

#[test]
fn a_grant_to_a_device_removed_since_is_let_go() {
    let (world, mut a, b) = two();
    removed_without_room(&world, &mut a, 1_000);
    let b = b.fingerprint;
    a.remove_now(&[b], &world.random, &mut Vec::new()).unwrap();
    let (_, grants) = sent_again(&mut a, 1_000 + SyncOptions::default().retry_later);
    let to_b = |grant: &Vec<u8>| GrantHeader::read(grant).unwrap().recipient == b;
    assert!(!grants.iter().any(to_b));
}

/// Grants for which there was no room are on their way again, and new ones for a device whose
/// entry the relay does not take yet are refused with it: that says nothing about the room.
#[test]
fn grants_that_wait_for_their_device_say_nothing_about_the_room() {
    let (world, mut a, _) = two();
    let kept = removed_without_room(&world, &mut a, 1_000);
    let (at, _) = sent_again(&mut a, 1_000);
    refuse(&mut a, 0, at);
    let next = a.refused_grants_wake_at();
    a.refused_grants_tick(next.unwrap());
    let shown = a.refused_grants_shown_at();
    assert!(shown.is_some() && a.outbox_grants.len() == kept.len());
    // Those go; then only the new device's are left.
    a.outbox_grants.clear();
    let new = PrivateKeys::from_seeds(&Seeds::generate(&world.random).unwrap());
    let keys = KeyBytes::of(new.public_keys());
    a.add_paired_device(&keys, &world.random, &mut Vec::new())
        .unwrap();
    assert_eq!(a.refused_grants_shown_at(), None);
    let grants = a.outbox_grants.len();
    let mut results = vec![answer(ErrorCode::RateLimited.code())];
    results.extend(vec![answer(ErrorCode::InvalidEntry.code()); grants]);
    a.appended(1, grants, &results, 5_000, &mut Vec::new());
    assert_eq!(a.outbox_grants.len(), grants);
    assert!(a.refused_grants.wait.shown_at().is_some(), "no new start");
}
