//! Creating a database on the relay, and the admission value the app is asked for
//! (`spec/sync.md` section 7.2 step 3).

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::*;
use crate::protocol::{AdmissionValue, ErrorCode, State};

/// The relay's `error` with `code`.
fn refusal(code: ErrorCode) -> Body {
    Body::Error {
        code: code.code(),
        value: Value::Null,
    }
}

#[test]
fn a_create_the_relay_refuses_waits_for_the_app() {
    for refused in [ErrorCode::AdmissionRefused, ErrorCode::QuotaExceeded] {
        a_create_refused_with(refused);
    }
}

fn a_create_refused_with(refused: ErrorCode) {
    let mut f = Fixture::new();
    f.handle(Event::Start);
    let create = sent(&f.handle(Event::Connected));
    let nonce = [5; 32];
    f.receive(0, Body::Challenge { version: 1, nonce });
    assert_eq!(
        sent(&f.receive(create[0].request_id, refusal(refused))),
        [],
        "not sent again by itself"
    );
    let later = 2 * SyncOptions::default().retry_later;
    assert_eq!(f.wait(later), [], "nor later");
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(status.state, State::Stopped);
    assert_eq!(status.error.map(|e| e.name), Some(refused.name()));
    let again = sent(&f.handle(Event::SyncNow));
    assert!(matches!(again[0].body, Body::CreateDatabase { .. }));

    // Stopping and starting sync tries again too.
    f.receive(again[0].request_id, refusal(refused));
    f.handle(Event::Stop);
    f.handle(Event::Start);
    let again = sent(&f.handle(Event::Connected));
    assert!(matches!(again[0].body, Body::CreateDatabase { .. }));
}

/// A new database whose app is asked for the admission value, connected; the actions of that.
fn asking() -> (Fixture, Vec<Action>) {
    let mut f = Fixture::with(SyncOptions {
        ask_admission: true,
        ..SyncOptions::default()
    });
    f.handle(Event::Start);
    let actions = f.handle(Event::Connected);
    let nonce = [5; 32];
    f.receive(0, Body::Challenge { version: 1, nonce });
    (f, actions)
}

const ASKS: Action = Action::AdmissionNeeded { sync_id: SYNC_ID };

fn answer(admission: Option<&[u8]>) -> Event<'static> {
    Event::Admission {
        sync_id: SYNC_ID,
        admission: admission.map(|value| AdmissionValue::new(value.to_vec())),
    }
}

/// The admission value of the only message in `actions`, a `createDatabase`, and its request id.
fn created_with(actions: &[Action]) -> (Option<Vec<u8>>, u32) {
    let [message] = &sent(actions)[..] else {
        panic!("one message: {actions:?}");
    };
    let Body::CreateDatabase { admission, .. } = &message.body else {
        panic!("a createDatabase: {message:?}");
    };
    (admission.clone(), message.request_id)
}

#[test]
fn the_app_is_asked_for_the_admission_value_before_each_create() {
    let (mut f, actions) = asking();
    assert!(actions.contains(&ASKS));
    assert_eq!(sent(&actions), [], "nothing goes before the answer");
    let (value, id) = created_with(&f.handle(answer(Some(b"one"))));
    assert_eq!(value.as_deref(), Some(&b"one"[..]));
    // A second tab's answer is not needed.
    assert_eq!(f.handle(answer(Some(b"other"))), []);

    // Refused: it waits for the app, then asks for another value.
    let refused = ErrorCode::AdmissionRefused;
    assert_eq!(f.receive(id, refusal(refused)), []);
    let again = f.handle(Event::SyncNow);
    assert_eq!(again, [ASKS]);
    let (value, id) = created_with(&f.handle(answer(Some(b"two"))));
    assert_eq!(value.as_deref(), Some(&b"two"[..]));

    // The reply is lost: a fresh value for the next connection.
    f.handle(Event::Closed);
    f.now += 60_000;
    f.handle(Event::Timer);
    let actions = f.handle(Event::Connected);
    assert!(actions.contains(&ASKS));
    let (_, next) = created_with(&f.handle(answer(Some(b"three"))));
    assert_ne!(id, next);
    let exists = ErrorCode::DatabaseExists;
    let created = f.receive(next, refusal(exists));
    assert!(created.contains(&Action::Created { sync_id: SYNC_ID }));
}

#[test]
fn without_an_admission_value_sync_asks_again_later() {
    let error = |f: &Fixture| {
        let error = f.connection.status(&SYNC_ID).unwrap().error.unwrap();
        (error.name, error.retry_at)
    };
    let later = SyncOptions::default().retry_later;

    let (mut f, _) = asking();
    assert_eq!(f.handle(answer(None)), []);
    let at = f.now + later;
    assert_eq!(error(&f), ("admissionUnavailable", Some(at)));
    // Another tab has one after all.
    created_with(&f.handle(answer(Some(b"late"))));

    // No answer: given up after 30 seconds, and asked again after the wait.
    let (mut f, _) = asking();
    assert_eq!(f.wait(29_999), []);
    f.now += 1;
    assert_eq!(f.connection.wakes_at(), Some(f.now));
    let actions = f.handle(Event::Timer);
    assert!(!actions.contains(&ASKS));
    let at = f.now + later;
    assert_eq!(error(&f), ("admissionUnavailable", Some(at)));
    f.wait(later - 1);
    f.now = at;
    assert!(f.handle(Event::Timer).contains(&ASKS));

    // An answer that comes once the connection closed is not kept: it may expire.
    let (mut f, _) = asking();
    f.handle(Event::Closed);
    assert_eq!(f.handle(answer(Some(b"old"))), []);
    f.now += 60_000;
    f.handle(Event::Timer);
    assert!(f.handle(Event::Connected).contains(&ASKS));
}

/// A relay that refuses each time for now, with the shortest wait it may name, does not make the
/// device ask the app's server without pause.
#[test]
fn a_relay_cannot_make_the_app_be_asked_without_pause() {
    let later = SyncOptions::default().retry_later;
    let (mut f, _) = asking();
    let mut asked = vec![f.now];
    let (_, mut id) = created_with(&f.handle(answer(Some(b"token"))));
    while asked.len() < 10 {
        let busy = Body::Error {
            code: ErrorCode::RateLimited.code(),
            value: Value::Uint(0),
        };
        let mut actions = f.receive(id, busy);
        while !actions.contains(&ASKS) {
            // The next wake is a retry, or the keepalive, which the relay answers.
            f.now = f.connection.wakes_at().unwrap();
            let error = f.connection.status(&SYNC_ID).unwrap().error.unwrap();
            assert!(error.retry_at >= Some(f.now), "the status says when");
            actions = f.handle(Event::Timer);
            for message in sent(&actions) {
                assert_eq!(message.body, Body::Ping);
                f.receive(message.request_id, Body::Pong);
            }
        }
        asked.push(f.now);
        id = created_with(&f.handle(answer(Some(b"token")))).1;
    }
    let waits: Vec<u64> = asked.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(waits.windows(2).all(|w| w[0] <= w[1]), "{waits:?}");
    assert!(waits[7..].iter().all(|wait| *wait >= later), "{waits:?}");
}

#[test]
fn the_value_the_app_gives_replaces_a_fixed_one_and_is_not_shown() {
    let (mut f, _) = asking();
    let event = answer(Some(b"secret"));
    assert!(format!("{event:?}").contains("AdmissionValue(..)"));
    let (value, _) = created_with(&f.handle(event));
    assert_eq!(value.as_deref(), Some(&b"secret"[..]));
}

/// Nor does one that closes each connection once the app was asked; the app's own start asks at
/// once.
#[test]
fn closing_connections_does_not_make_the_app_be_asked_more_often() {
    let mut f = Fixture::with(SyncOptions {
        ask_admission: true,
        retry_later: 600_000,
        ..SyncOptions::default()
    });
    let mut asked = Vec::new();
    let mut actions = f.handle(Event::Start);
    while asked.len() < 14 {
        if actions.contains(&Action::Connect) {
            actions = f.handle(Event::Connected);
            let nonce = [5; 32];
            f.receive(0, Body::Challenge { version: 1, nonce });
        }
        if actions.contains(&ASKS) {
            asked.push(f.now);
        }
        f.handle(Event::Closed);
        f.now = f.connection.wakes_at().unwrap();
        actions = f.handle(Event::Timer);
    }
    let waits: Vec<u64> = asked.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(waits[10..].iter().all(|wait| *wait >= 600_000), "{waits:?}");

    f.handle(Event::Stop);
    f.handle(Event::Start);
    assert!(f.handle(Event::Connected).contains(&ASKS));
}
