//! Own batches the relay has no room for (`spec/sync.md` section 7.5, "No room").

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::super::room_wait::RoomWait;
use super::super::tests::{next, two};
use super::super::{DatabaseSync, Requested};
use crate::batch::test_transaction;
use crate::device_list::DeviceId;
use crate::protocol::codes::ErrorCode;
use crate::protocol::message::{Body, DatabaseHeads, Outcome, Value};
use crate::protocol::options::SyncOptions;
use crate::protocol::status::{State, StatusError};
use crate::testing::{SYNC_ID, World};

const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;
const FULL: ErrorCode = ErrorCode::QuotaExceeded;

fn answer(code: u64) -> Outcome {
    let value = match code {
        0 => Value::Uint(0),
        _ => Value::Null,
    };
    Outcome { code, value }
}

/// B with `count` sealed batches, which the relay has not taken yet.
fn with_batches(count: u64) -> (World, DatabaseSync, DeviceId) {
    let (world, _, mut b) = two();
    let id = b.own_ids[0];
    for number in 1..=count {
        b.own_transactions(vec![test_transaction(id, number, 1)], 0);
        b.flush_window();
        // Sealed one after another only on a relay that answers: here each waits.
        let waiting = std::mem::take(&mut b.unacked);
        b.seal(0, &world.random, &mut Vec::new()).unwrap();
        for batch in waiting.into_iter().rev() {
            b.unacked.push_front(batch);
        }
    }
    assert_eq!(b.unacked.len() as u64, count);
    quiet(&mut b);
    (world, b, id)
}

/// Nothing is due but own batches.
fn quiet(b: &mut DatabaseSync) {
    b.heads_due = false;
    b.entries_due = false;
    b.grants_due = false;
    b.batches_due = false;
    b.reports.due = false;
}

/// The batches `b` sends at `now`, if any; the request waits for its answer.
fn puts(b: &mut DatabaseSync, now: u64) -> Option<Vec<(DeviceId, u64)>> {
    b.waits_tick(now);
    while let Some((_, requested)) = b.next_request(now) {
        b.reply_came();
        if let Requested::Put(sent) = requested {
            b.batches_go(&sent, &mut Vec::new());
            return Some(sent);
        }
    }
    None
}

/// The relay has no room for the first batch of `sent`, so expects it still.
fn refuse(b: &mut DatabaseSync, sent: &[(DeviceId, u64)], now: u64) {
    let mut results = vec![answer(FULL.code())];
    results.resize(
        sent.len(),
        Outcome {
            code: ErrorCode::Gap.code(),
            value: Value::Uint(sent[0].1),
        },
    );
    b.on_put_results(sent, &results, now, &mut Vec::new());
}

fn shown(b: &DatabaseSync) -> Option<(&'static str, Option<u64>)> {
    let error = b.status(State::Connecting).error;
    error.map(|error| (error.name, error.retry_at))
}

fn no_room(again_at: u64) -> (&'static str, Option<u64>) {
    (FULL.name(), Some(again_at))
}

#[test]
fn a_relay_with_no_room_for_a_day_is_asked_less_and_less_often() {
    let (_, mut b, id) = with_batches(1);
    let (mut now, mut asked) = (0, Vec::new());
    while now < DAY {
        if let Some(sent) = puts(&mut b, now) {
            assert_eq!(sent, [(id, 1)]);
            refuse(&mut b, &sent, now);
            asked.push(now / MINUTE);
        }
        assert_eq!(puts(&mut b, now), None);
        let wakes = b.wakes_at(true, true).expect("a time to try again");
        assert_eq!(shown(&b), Some(no_room(wakes)));
        assert!(wakes > now);
        now = wakes;
    }
    assert_eq!(asked[..8], [0, 1, 3, 7, 15, 31, 63, 123]);
    assert_eq!(asked.len(), 29);

    // Room at last: the wait after it is the first one again.
    let sent = puts(&mut b, now).unwrap();
    b.on_put_results(&sent, &[answer(0)], now, &mut Vec::new());
    assert_eq!((b.pending_up(), shown(&b)), (0, None));
    b.batch_has_no_room(id, now);
    assert_eq!(b.refused_batches.wait.ends_at(), Some(now + MINUTE));
}

#[test]
fn with_room_for_a_part_the_rest_waits_from_there() {
    let (_, mut b, id) = with_batches(4);
    let sent = puts(&mut b, 0).unwrap();
    assert_eq!(sent.len(), 4);
    let gap = Outcome {
        code: ErrorCode::Gap.code(),
        value: Value::Uint(2),
    };
    let results = [answer(0), answer(FULL.code()), gap.clone(), gap];
    b.on_put_results(&sent, &results, 0, &mut Vec::new());
    assert_eq!(b.own_from(id, 0), [2, 3, 4]);
    assert!(
        !b.has_batches_to_send(&id),
        "a removal of the id does not wait"
    );
    assert_eq!(puts(&mut b, MINUTE - 1), None);

    // One batch asks for room; once it is stored, the others go together.
    let sent = puts(&mut b, MINUTE).unwrap();
    assert_eq!(sent, [(id, 2)]);
    refuse(&mut b, &sent, MINUTE);
    let sent = puts(&mut b, 3 * MINUTE).unwrap();
    assert_eq!(sent, [(id, 2)]);
    b.on_put_results(&sent, &[answer(0)], 3 * MINUTE, &mut Vec::new());
    let sent = puts(&mut b, 3 * MINUTE).unwrap();
    assert_eq!(sent, [(id, 3), (id, 4)]);
}

#[test]
fn a_new_connection_neither_shortens_the_wait_nor_hides_it() {
    let (_, mut b, _) = with_batches(1);
    let sent = puts(&mut b, 0).unwrap();
    refuse(&mut b, &sent, 0);
    b.connection_closed();
    b.logged_in();
    quiet(&mut b);
    assert_eq!(shown(&b), Some(no_room(MINUTE)));
    assert_eq!(puts(&mut b, MINUTE - 1), None);
    assert!(puts(&mut b, MINUTE).is_some());
}

/// However often the app asks, the next try by itself is a minute later. Each try the app asks for
/// sends one batch, not all that wait.
#[test]
fn an_app_that_asks_for_sync_or_starts_it_need_not_wait() {
    for ask in [DatabaseSync::sync_now, DatabaseSync::started] {
        let (_, mut b, id) = with_batches(3);
        let sent = puts(&mut b, 0).unwrap();
        refuse(&mut b, &sent, 0);
        for now in 1..=6 {
            ask(&mut b);
            assert_eq!(shown(&b), None);
            let sent = puts(&mut b, now).unwrap();
            assert_eq!(sent, [(id, 1)]);
            refuse(&mut b, &sent, now);
            assert_eq!(puts(&mut b, now), None, "no loop");
            assert_eq!(shown(&b), Some(no_room(now + MINUTE)));
        }
        let sent = puts(&mut b, 6 + MINUTE).unwrap();
        refuse(&mut b, &sent, 6 + MINUTE);
        assert_eq!(shown(&b), Some(no_room(6 + 3 * MINUTE)));
    }
}

/// A refusal that comes once the wait before it is over, with no timer in between, starts another.
#[test]
fn a_refusal_never_names_a_time_already_past() {
    let mut wait = RoomWait::default();
    assert_eq!(wait.refused(0, MINUTE), MINUTE);
    assert_eq!(wait.refused(1, MINUTE), MINUTE, "under way");
    assert_eq!(wait.refused(5 * MINUTE, MINUTE), 7 * MINUTE);
}

#[test]
fn other_devices_batches_are_fetched_meanwhile() {
    let (_, mut b, _) = with_batches(1);
    let sent = puts(&mut b, 0).unwrap();
    refuse(&mut b, &sent, 0);
    let heads = DatabaseHeads {
        sync_id: SYNC_ID,
        batch_heads: [([7; 16], 1)].into(),
        entry_heads: b.list.state().heads().iter().copied().collect(),
        reports: 0,
        snapshot: None,
    };
    b.on_heads(heads, true);
    assert!(matches!(next(&mut b), Body::FetchBatches { .. }));
}

/// An error that came since is shown until it is over, and then this one again.
#[test]
fn a_later_error_is_shown_first() {
    let (_, mut b, _) = with_batches(1);
    let sent = puts(&mut b, 0).unwrap();
    refuse(&mut b, &sent, 0);
    let later = StatusError {
        name: "internal",
        code: Some(ErrorCode::Internal),
        retry_at: Some(1_000),
    };
    b.error = Some(later);
    assert_eq!(b.status(State::Connecting).error, Some(later));
    b.heads_due = true;
    assert_eq!(puts(&mut b, 1_000), None, "the exchange ends");
    assert_eq!(shown(&b), Some(no_room(MINUTE)));
}

/// The relay refuses the whole request, not each batch: the database goes on all the same.
#[test]
fn a_put_refused_whole_for_lack_of_room_goes_again_too() {
    let (_, mut b, _) = with_batches(2);
    let sent = puts(&mut b, 0).unwrap();
    b.put_has_no_room(&sent, 0);
    assert_eq!(shown(&b), Some(no_room(MINUTE)));
    assert_ne!(b.status(State::Connecting).state, State::Stopped);
    assert_eq!(puts(&mut b, MINUTE - 1), None);
    assert!(puts(&mut b, MINUTE).is_some());
}

/// The wait is no larger than an hour, unless `retryLater` is.
#[test]
fn a_longer_retry_later_counts() {
    let (_, mut b, _) = with_batches(1);
    b.options = SyncOptions {
        retry_later: 2 * 60 * MINUTE,
        ..SyncOptions::default()
    };
    let mut now = 0;
    for _ in 0..3 {
        let sent = puts(&mut b, now).unwrap();
        refuse(&mut b, &sent, now);
        now += 2 * 60 * MINUTE;
        assert_eq!(shown(&b), Some(no_room(now)));
    }
}
