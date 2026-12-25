//! Tests of the connection's state machine on its own: the order of creating and logging in,
//! keepalive, backoff, `goodbye`, refused messages, and the results of `putBatches`. The
//! property test in `tests/protocol.rs` runs whole devices against a relay.

mod slow_links;

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, PrivateKeys, Seeds};

use super::{
    Action, Backoff, Body, Connection, ConnectionState, DatabaseHeads, DatabaseSync, Event,
    Message, NewDatabase, Notice, Outcome, SyncOptions, Value, check_login,
};
use crate::batch::test_transaction;
use crate::testing::{Counter, Scripted};

const ORIGIN: &str = "https://relay.example.org";
const SYNC_ID: [u8; 16] = [9; 16];
const DEVICE_ID: [u8; 16] = [0xa1; 16];

/// A connection for one new database, its device's keys, and a random source.
struct Fixture {
    random: Counter,
    connection: Connection,
    device: PrivateKeys,
    now: u64,
}

impl Fixture {
    fn new() -> Self {
        Self::with(SyncOptions::default())
    }

    fn with(options: SyncOptions) -> Self {
        let random = Counter::new();
        let identity = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
        let seeds = Seeds::generate(&random).unwrap();
        let db = DatabaseSync::create(
            NewDatabase {
                sync_id: SYNC_ID,
                identity: &identity,
                device: PrivateKeys::from_seeds(&seeds),
                device_ids: vec![DEVICE_ID],
                epoch_key: Key::from_bytes([1; 32]),
                admission: None,
            },
            &random,
        )
        .unwrap();
        let mut connection = Connection::new(ORIGIN, options).unwrap();
        connection.add(db);
        Self {
            random,
            connection,
            device: PrivateKeys::from_seeds(&seeds),
            now: 1_000_000,
        }
    }

    fn handle(&mut self, event: Event<'_>) -> Vec<Action> {
        self.connection
            .handle(event, self.now, &self.random)
            .unwrap()
    }

    fn receive(&mut self, id: u32, body: Body) -> Vec<Action> {
        let bytes = Message::new(id, body).encode();
        self.handle(Event::Received(&bytes))
    }

    /// Connects, creates the database and logs it in; returns the login's request id.
    fn logged_in(&mut self) {
        let start = self.handle(Event::Start);
        // The `create` and the device's grant are stored first.
        assert!(matches!(start[0], Action::StoreEntry { .. }));
        assert!(matches!(start[1], Action::StoreGrant { .. }));
        assert_eq!(start[2..], [Action::Connect]);
        let create = sent(&self.handle(Event::Connected));
        assert!(matches!(create[0].body, Body::CreateDatabase { .. }));
        let nonce = [5; 32];
        assert_eq!(
            sent(&self.receive(0, Body::Challenge { version: 1, nonce })),
            [],
            "no login before the database is created"
        );
        let created = self.receive(create[0].request_id, Body::Ok);
        assert!(created.contains(&Action::Created { sync_id: SYNC_ID }));
        let login = sent(&created);
        check_login(&login[0].body, ORIGIN, &nonce, self.device.public_keys()).unwrap();
        let heads = sent(&self.receive(
            login[0].request_id,
            Body::LoginResult {
                token: [0; 32],
                expires: u64::MAX,
                results: BTreeMap::from([(SYNC_ID, 0)]),
            },
        ));
        assert!(matches!(heads[0].body, Body::GetHeads { .. }));
        // Blob requests ask as the keys the login was signed with.
        assert_eq!(
            self.connection.session_signer(&SYNC_ID),
            Some(self.device.public_keys().fingerprint())
        );
        let heads_reply = self.reply_heads(heads[0].request_id, BTreeMap::new());
        assert_eq!(sent(&heads_reply), []);
        assert_eq!(self.connection.state(), ConnectionState::Live);
    }

    /// Lets `ms` pass in steps, answering the keepalive's pings; returns the other messages
    /// sent.
    fn wait(&mut self, ms: u64) -> Vec<Message> {
        let mut others = Vec::new();
        let end = self.now + ms;
        while self.now < end {
            self.now = (self.now + 20_000).min(end);
            for message in sent(&self.handle(Event::Timer)) {
                if message.body == Body::Ping {
                    self.receive(message.request_id, Body::Pong);
                } else {
                    others.push(message);
                }
            }
        }
        others
    }

    fn reply_heads(&mut self, id: u32, batch_heads: BTreeMap<[u8; 16], u64>) -> Vec<Action> {
        let entry_heads = self
            .connection
            .database(&SYNC_ID)
            .unwrap()
            .device_list()
            .state()
            .heads()
            .iter()
            .copied()
            .collect();
        self.receive(
            id,
            Body::Heads {
                databases: vec![DatabaseHeads {
                    sync_id: SYNC_ID,
                    batch_heads,
                    entry_heads,
                    reports: 0,
                    snapshot: None,
                }],
            },
        )
    }
}

/// The messages among `actions`.
fn sent(actions: &[Action]) -> Vec<Message> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Send(bytes) => Some(Message::decode(bytes).unwrap()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_new_database_is_created_then_logged_in() {
    Fixture::new().logged_in();
}

#[test]
fn the_first_login_waits_for_the_pushed_challenge() {
    let mut f = Fixture::new();
    f.handle(Event::Start);
    let create = sent(&f.handle(Event::Connected));
    // Created before the challenge pushed on opening came: the device waits for it.
    assert_eq!(sent(&f.receive(create[0].request_id, Body::Ok)), []);
    let pushed = Body::Challenge {
        version: 1,
        nonce: [1; 32],
    };
    let login = sent(&f.receive(0, pushed));
    check_login(&login[0].body, ORIGIN, &[1; 32], f.device.public_keys()).unwrap();
}

#[test]
fn a_stale_nonce_is_replaced_with_get_challenge() {
    let mut f = Fixture::new();
    f.handle(Event::Start);
    let create = sent(&f.handle(Event::Connected));
    let pushed = Body::Challenge {
        version: 1,
        nonce: [1; 32],
    };
    f.receive(0, pushed);
    f.now += 56_000;
    // The keepalive's ping, then a fresh challenge: the pushed one is too old.
    let ask = sent(&f.receive(create[0].request_id, Body::Ok));
    let ask: Vec<&Message> = ask
        .iter()
        .filter(|m| m.body == Body::GetChallenge)
        .collect();
    assert_eq!(ask.len(), 1);
    let fresh = Body::Challenge {
        version: 1,
        nonce: [2; 32],
    };
    let login = sent(&f.receive(ask[0].request_id, fresh));
    check_login(&login[0].body, ORIGIN, &[2; 32], f.device.public_keys()).unwrap();
}

#[test]
fn keepalive_and_a_dead_connection() {
    let mut f = Fixture::new();
    f.logged_in();
    f.now += 25_000;
    let ping = sent(&f.handle(Event::Timer));
    assert_eq!(ping[0].body, Body::Ping);
    f.receive(ping[0].request_id, Body::Pong);
    // A ping from the relay is answered with its own id, even one a request waits under.
    let fetch = sent(&f.handle(Event::SyncNow));
    let id = fetch[0].request_id;
    let answer = sent(&f.receive(id, Body::Ping));
    assert_eq!(answer, [Message::new(id, Body::Pong)]);
    f.reply_heads(id, BTreeMap::new());
    assert_eq!(
        f.connection.state(),
        ConnectionState::Live,
        "the reply was taken"
    );
    f.now += 60_000;
    assert_eq!(f.handle(Event::Timer), [Action::Close]);
    assert_eq!(f.connection.state(), ConnectionState::Waiting);
    let wakes = f.connection.wakes_at().unwrap();
    assert!(
        (f.now..=f.now + 1_000).contains(&wakes),
        "within the first backoff"
    );
}

#[test]
fn backoff_doubles_up_to_a_minute() {
    let mut f = Fixture::new();
    f.handle(Event::Start);
    for bound in [1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000] {
        f.handle(Event::Closed);
        let wakes = f.connection.wakes_at().unwrap();
        assert!(wakes <= f.now + bound, "at most {bound}");
        f.now = wakes;
        assert_eq!(f.handle(Event::Timer), [Action::Connect]);
    }
}

/// A connection that neither opens nor fails is closed after `replyTimeout`, and the machine
/// connects again after the backoff (4.2). What the closed one still says changes nothing.
#[test]
fn a_connection_that_never_opens_is_given_up() {
    let options = SyncOptions {
        reply_timeout: 40_000,
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.handle(Event::Start);
    // With no random bytes the machine waits the whole backoff, so each wait shows it.
    let no_random = Scripted::new(&[]);
    for backoff in [1_000, 2_000, 4_000] {
        let give_up = f.now + 40_000;
        assert_eq!(f.connection.wakes_at(), Some(give_up));
        f.now = give_up - 1;
        assert_eq!(f.handle(Event::SyncNow), [], "it may still open");
        assert_eq!(f.connection.state(), ConnectionState::Connecting);
        f.now = give_up;
        let actions = f.connection.handle(Event::Timer, f.now, &no_random);
        assert_eq!(actions.unwrap(), [Action::Close]);
        assert_eq!(f.connection.state(), ConnectionState::Waiting);
        for late in [Event::Connected, Event::Closed] {
            assert_eq!(f.handle(late), []);
            assert_eq!(f.connection.state(), ConnectionState::Waiting);
            assert_eq!(f.connection.wakes_at(), Some(give_up + backoff));
        }
        f.now = give_up + backoff;
        assert_eq!(f.handle(Event::Timer), [Action::Connect]);
    }
    f.handle(Event::Connected);
    assert_eq!(f.connection.state(), ConnectionState::CatchingUp);
}

/// A short `replyTimeout` leaves a slow network 30 seconds to open the connection.
#[test]
fn a_connection_gets_30_seconds_to_open_at_least() {
    let options = SyncOptions {
        reply_timeout: 10_000,
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.handle(Event::Start);
    assert_eq!(f.connection.wakes_at(), Some(f.now + 30_000));
    f.now += 29_999;
    assert_eq!(f.handle(Event::Timer), []);
}

/// The timers of section 4.2 follow `keepAlive`, `deadAfter`, `replyTimeout` and `reconnect`
/// when the app sets them.
#[test]
fn the_connection_timers_follow_their_options() {
    let options = SyncOptions {
        keep_alive: 10_000,
        dead_after: 20_000,
        reply_timeout: 40_000,
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.logged_in();
    let start = f.now;
    f.now = start + 9_999;
    assert_eq!(sent(&f.handle(Event::Timer)), []);
    f.now = start + 10_000;
    assert_eq!(sent(&f.handle(Event::Timer))[0].body, Body::Ping);
    // The ping is not answered: nothing from the relay for `deadAfter`.
    f.now = start + 19_999;
    assert_eq!(f.handle(Event::Timer), []);
    f.now = start + 20_000;
    assert_eq!(f.handle(Event::Timer), [Action::Close]);

    // A reply that never comes, while the relay still sends: `replyTimeout`.
    let options = SyncOptions {
        keep_alive: 10_000,
        dead_after: 60_000,
        reply_timeout: 20_000,
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.logged_in();
    let start = f.now;
    f.now = start + 10_000;
    assert_eq!(sent(&f.handle(Event::Timer))[0].body, Body::Ping);
    f.now = start + 25_000;
    f.receive(77, Body::Ping);
    f.now = start + 29_999;
    assert!(!f.handle(Event::Timer).contains(&Action::Close));
    f.now = start + 30_000;
    assert_eq!(f.handle(Event::Timer), [Action::Close]);

    // The backoff starts at `reconnect.first` and doubles up to `reconnect.max`.
    let options = SyncOptions {
        reconnect: Backoff {
            first: 2_500,
            max: 12_000,
        },
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.handle(Event::Start);
    // With no random bytes the machine waits the whole backoff, so each wait shows it.
    let no_random = Scripted::new(&[]);
    for backoff in [2_500, 5_000, 10_000, 12_000, 12_000] {
        f.connection
            .handle(Event::Closed, f.now, &no_random)
            .unwrap();
        assert_eq!(f.connection.wakes_at(), Some(f.now + backoff));
        f.now += backoff;
        assert_eq!(f.handle(Event::Timer), [Action::Connect]);
    }
}

/// An error to fix holds the database back for `retryLater`.
#[test]
fn a_refused_request_waits_retry_later() {
    let options = SyncOptions {
        retry_later: 5_000,
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.logged_in();
    let heads = sent(&f.handle(Event::SyncNow));
    let fetch = sent(&f.reply_heads(heads[0].request_id, BTreeMap::from([([7; 16], 1)])));
    let error = Body::Error {
        code: 14,
        value: Value::Bytes(vec![0; 32]),
    };
    assert_eq!(sent(&f.receive(fetch[0].request_id, error)), []);
    let error = f.connection.status(&SYNC_ID).unwrap().error.unwrap();
    assert_eq!(error.retry_at, Some(f.now + 5_000));
    f.now += 4_999;
    assert_eq!(sent(&f.handle(Event::Timer)), []);
    f.now += 1;
    let again = sent(&f.handle(Event::Timer));
    assert!(matches!(again[0].body, Body::FetchBatches { .. }));
}

/// A relay that deleted batches and has no snapshot to give is asked again after `retryLater`,
/// each time, and the machine does not ask to be woken for a time that is past.
#[test]
fn batches_are_asked_for_again_after_snapshot_required() {
    let mut f = Fixture::new();
    f.logged_in();
    let heads = sent(&f.handle(Event::SyncNow));
    let mut asked = sent(&f.reply_heads(heads[0].request_id, BTreeMap::from([([7; 16], 1)])));
    let retry_later = SyncOptions::default().retry_later;
    for _ in 0..3 {
        assert!(matches!(asked[0].body, Body::FetchBatches { .. }));
        let error = Body::Error {
            code: crate::protocol::ErrorCode::SnapshotRequired as u64,
            value: Value::Null,
        };
        f.receive(asked[0].request_id, error);
        let again = f.now + retry_later;
        assert_eq!(f.wait(retry_later - 1), []);
        f.now = again;
        asked = sent(&f.handle(Event::Timer));
        asked.retain(|message| message.body != Body::Ping);
        assert!(f.connection.wakes_at().unwrap() > f.now);
    }
    assert!(matches!(asked[0].body, Body::FetchBatches { .. }));
}

#[test]
fn goodbye_sets_the_least_wait() {
    let mut f = Fixture::new();
    f.logged_in();
    let goodbye = Body::Goodbye {
        code: 25,
        retry_after: 30_000,
    };
    assert_eq!(f.receive(0, goodbye), [Action::Close]);
    assert!(f.connection.wakes_at().unwrap() >= f.now + 30_000);
}

#[test]
fn a_message_that_is_not_valid_closes_the_connection() {
    let mut f = Fixture::new();
    f.logged_in();
    assert_eq!(f.handle(Event::Received(&[0x82, 0x18])), [Action::Close]);
    let mut f = Fixture::new();
    f.logged_in();
    // A reply of the wrong type for its request.
    let ping = {
        f.now += 25_000;
        sent(&f.handle(Event::Timer))
    };
    assert_eq!(f.receive(ping[0].request_id, Body::Ok), [Action::Close]);
}

/// Writes that cannot be sent yet wait together: a batch costs its signatures for good (7.5).
#[test]
fn writes_made_offline_or_while_a_batch_is_on_its_way_go_in_one_batch() {
    let mut f = Fixture::new();
    let write = |n| Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, n, 1)],
    };
    f.logged_in();
    f.handle(Event::Closed);
    for n in 1..=3 {
        f.now += 10;
        assert_eq!(f.handle(write(n)), []);
    }
    assert_eq!(f.connection.status(&SYNC_ID).unwrap().pending_up, 3);
    let batches = |messages: &[Message]| match &messages[0].body {
        Body::PutBatches { batches, .. } => batches.len(),
        other => panic!("putBatches, not {other:?}"),
    };
    let heads = f.reconnect();
    let put = sent(&f.reply_heads(heads, BTreeMap::new()));
    assert_eq!(batches(&put), 1);
    // More than a window later the first is still not acknowledged.
    for n in 4..=6 {
        f.now += 3_000;
        assert_eq!(sent(&f.handle(write(n))), []);
    }
    let acked = Body::Results {
        results: vec![Outcome {
            code: 0,
            value: Value::Uint(0),
        }],
    };
    let put = sent(&f.receive(put[0].request_id, acked.clone()));
    assert_eq!(batches(&put), 1);
    f.receive(put[0].request_id, acked.clone());
    // `flushSync` and `syncNow` do not wait for the window.
    assert_eq!(sent(&f.handle(write(7))), []);
    let put = sent(&f.handle(Event::Flush { sync_id: SYNC_ID }));
    assert_eq!(batches(&put), 1);
    f.receive(put[0].request_id, acked);
    assert_eq!(sent(&f.handle(write(8))), []);
    let now = f.handle(Event::SyncNow);
    assert!(
        now.iter()
            .any(|a| matches!(a, Action::RecordOwnBatch { .. }))
    );
}

#[test]
fn own_batches_go_in_order_and_a_conflict_is_judged_from_the_relays_bytes() {
    let mut f = Fixture::new();
    f.logged_in();
    let first = f.handle(Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
    });
    // Recorded before it is sent.
    assert!(matches!(first[0], Action::RecordOwnBatch { ref chain, .. } if chain.number == 1));
    let put = sent(&first);
    assert!(matches!(put[0].body, Body::PutBatches { ref batches, .. } if batches.len() == 1));
    // Acknowledged.
    let acked = f.receive(
        put[0].request_id,
        Body::Results {
            results: vec![Outcome {
                code: 0,
                value: Value::Uint(0),
            }],
        },
    );
    assert!(acked.contains(&Action::Acknowledged {
        sync_id: SYNC_ID,
        device_id: DEVICE_ID,
        number: 1
    }));
    // The window: the next transaction waits for it, then goes as batch 2.
    let waits = f.handle(Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, 2, 1)],
    });
    assert_eq!(sent(&waits), []);
    f.now += 2_000;
    let put = sent(&f.handle(Event::Timer));
    let conflict = f.receive(
        put[0].request_id,
        Body::Results {
            results: vec![Outcome {
                code: 11,
                value: Value::Bytes(vec![0; 32]),
            }],
        },
    );
    // The relay's bytes under batch 2 are fetched before anything is decided (7.5).
    let check = sent(&conflict);
    let Body::FetchBatches { ref since, .. } = check[0].body else {
        panic!("fetchBatches");
    };
    assert_eq!(since[&DEVICE_ID], 1);
    let Body::PutBatches { ref batches, .. } = put[0].body else {
        panic!("putBatches");
    };
    let own = batches[0].clone();
    // Junk under its number: the relay's fault; nothing goes for now, and it goes again later.
    let mut junk = own.clone();
    let last = junk.len() - 1;
    junk[last] ^= 1;
    let fault = f.receive(
        check[0].request_id,
        Body::Batches {
            sync_id: SYNC_ID,
            batches: vec![junk],
            more: false,
        },
    );
    assert_eq!(sent(&fault), []);
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(
        status.notices,
        [Notice::RelayFault {
            device_id: DEVICE_ID,
            number: 2
        }]
    );
    assert_eq!(status.pending_up, 1);
    let again = f.wait(60_000);
    let Body::PutBatches { ref batches, .. } = again[0].body else {
        panic!("sent again");
    };
    assert_eq!(batches[0], own);
    // `conflict` again, and this time the relay shows its own bytes: they were stored.
    let conflict = sent(&f.receive(
        again[0].request_id,
        Body::Results {
            results: vec![Outcome {
                code: 11,
                value: Value::Bytes(vec![0; 32]),
            }],
        },
    ));
    let stored = f.receive(
        conflict[0].request_id,
        Body::Batches {
            sync_id: SYNC_ID,
            batches: vec![own],
            more: false,
        },
    );
    assert!(stored.contains(&Action::Acknowledged {
        sync_id: SYNC_ID,
        device_id: DEVICE_ID,
        number: 2
    }));
    assert_eq!(f.connection.status(&SYNC_ID).unwrap().pending_up, 0);
}

#[test]
fn a_report_follows_the_first_acknowledged_batch() {
    let mut f = Fixture::new();
    f.logged_in();
    // No report goes before the core has said what it holds.
    f.handle(Event::CoreState {
        sync_id: SYNC_ID,
        version_vector: BTreeMap::new(),
        schema: 1,
        quarantined: 0,
        refused: Vec::new(),
        set_aside: BTreeMap::new(),
        copied: Vec::new(),
        brought: BTreeMap::new(),
    });
    let put = sent(&f.handle(Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
    }));
    let ok = Outcome {
        code: 0,
        value: Value::Uint(0),
    };
    let acked = f.receive(put[0].request_id, Body::Results { results: vec![ok] });
    // Its sequence is kept before it goes (8.1), and it goes last in the exchange.
    let at = |want: fn(&Action) -> bool| acked.iter().position(want).unwrap();
    assert!(
        at(|a| matches!(a, Action::ReportSequence { sequence, .. } if *sequence >= 1_000_000))
            < at(|a| matches!(a, Action::Send(_)))
    );
    let report = sent(&acked);
    let report_id = report[0].request_id;
    let Body::PutReport { ref report, .. } = report[0].body else {
        panic!("putReport");
    };
    let header = crate::report::ReportHeader::read(report).unwrap();
    assert_eq!(header.fingerprint, f.device.public_keys().fingerprint());
    assert_eq!(header.epoch, 1);
    // The relay holds a report with a sequence as high (another copy's): the refusal is noted,
    // and the report is not sent again (8.1).
    let conflict = super::codes::ErrorCode::Conflict;
    let refused = f.receive(
        report_id,
        Body::Error {
            code: conflict.code(),
            value: Value::Bytes(vec![0; 32]),
        },
    );
    assert_eq!(sent(&refused), []);
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(status.error.map(|e| e.name), Some("conflict"));
    assert_eq!(status.state, super::State::UpToDate);
    assert_eq!(f.wait(5_000), []);
}

#[test]
fn a_refused_create_and_a_refused_heads_are_sent_again() {
    let mut f = Fixture::new();
    f.handle(Event::Start);
    let create = sent(&f.handle(Event::Connected));
    let busy = Body::Error {
        code: 21,
        value: Value::Uint(1_000),
    };
    assert_eq!(sent(&f.receive(create[0].request_id, busy.clone())), []);
    f.now += 1_000;
    let again = sent(&f.handle(Event::Timer));
    assert!(matches!(again[0].body, Body::CreateDatabase { .. }));
    f.receive(
        0,
        Body::Challenge {
            version: 1,
            nonce: [4; 32],
        },
    );
    let login = sent(&f.receive(again[0].request_id, Body::Ok));
    let heads = sent(&f.receive(
        login[0].request_id,
        Body::LoginResult {
            token: [0; 32],
            expires: u64::MAX,
            results: BTreeMap::from([(SYNC_ID, 0)]),
        },
    ));
    assert_eq!(sent(&f.receive(heads[0].request_id, busy)), []);
    f.now += 1_000;
    let heads = sent(&f.handle(Event::Timer));
    assert!(matches!(heads[0].body, Body::GetHeads { .. }));
}

#[test]
fn an_error_to_fix_holds_the_database_back_and_does_not_stop_it() {
    let mut f = Fixture::new();
    f.logged_in();
    let heads = sent(&f.handle(Event::SyncNow));
    let fetch = sent(&f.reply_heads(heads[0].request_id, BTreeMap::from([([7; 16], 1)])));
    assert!(matches!(fetch[0].body, Body::FetchBatches { .. }));
    let error = Body::Error {
        code: 14,
        value: Value::Bytes(vec![0; 32]),
    };
    assert_eq!(sent(&f.receive(fetch[0].request_id, error)), []);
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(status.error.unwrap().name, "unknownParent");
    assert_ne!(status.state, super::State::Stopped);
    let again = f.wait(60_000);
    assert!(
        matches!(again[0].body, Body::FetchBatches { .. }),
        "tried again"
    );
}

#[test]
fn a_push_starts_no_exchange_in_manual_mode() {
    let mut f = Fixture::new();
    let options = SyncOptions {
        when: super::When::Manual,
        ..SyncOptions::default()
    };
    f.connection = Connection::new(ORIGIN, options).unwrap();
    let random = Counter::new();
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
    let seeds = Seeds::generate(&random).unwrap();
    f.device = PrivateKeys::from_seeds(&seeds);
    let db = DatabaseSync::create(
        NewDatabase {
            sync_id: SYNC_ID,
            identity: &identity,
            device: PrivateKeys::from_seeds(&seeds),
            device_ids: vec![DEVICE_ID],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        },
        &random,
    )
    .unwrap();
    f.connection.add(db);
    f.logged_in();
    let push = f.reply_heads(0, BTreeMap::from([([7; 16], 3)]));
    assert_eq!(sent(&push), []);
    assert_eq!(f.connection.status(&SYNC_ID).unwrap().pending_down, 3);
    let heads = sent(&f.handle(Event::SyncNow));
    let fetch = sent(&f.reply_heads(heads[0].request_id, BTreeMap::from([([7; 16], 3)])));
    assert!(matches!(fetch[0].body, Body::FetchBatches { .. }));
}

#[test]
fn a_batch_whose_reply_was_lost_goes_again_as_the_same_bytes() {
    let mut f = Fixture::new();
    f.logged_in();
    let first = sent(&f.handle(Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
    }));
    let Body::PutBatches { ref batches, .. } = first[0].body else {
        panic!("putBatches");
    };
    let original = batches.clone();
    // The connection drops before the reply, and comes back.
    f.handle(Event::Closed);
    f.now = f.connection.wakes_at().unwrap();
    assert_eq!(f.handle(Event::Timer), [Action::Connect]);
    f.handle(Event::Connected);
    let pushed = Body::Challenge {
        version: 1,
        nonce: [3; 32],
    };
    let login = sent(&f.receive(0, pushed));
    let heads = sent(&f.receive(
        login[0].request_id,
        Body::LoginResult {
            token: [0; 32],
            expires: u64::MAX,
            results: BTreeMap::from([(SYNC_ID, 0)]),
        },
    ));
    let again = sent(&f.reply_heads(heads[0].request_id, BTreeMap::new()));
    let Body::PutBatches { ref batches, .. } = again[0].body else {
        panic!("putBatches");
    };
    assert_eq!(*batches, original, "the same sealed bytes");
    // `gap` 1: the relay lacks it still; it goes again.
    let after_gap = sent(&f.receive(
        again[0].request_id,
        Body::Results {
            results: vec![Outcome {
                code: 10,
                value: Value::Uint(1),
            }],
        },
    ));
    let Body::PutBatches { ref batches, .. } = after_gap[0].body else {
        panic!("putBatches");
    };
    assert_eq!(*batches, original);
    // `gap` 2 says that the relay had a batch 1 and deleted it. No snapshot shows that it was this
    // one, so it is not counted as stored.
    let after = f.receive(
        after_gap[0].request_id,
        Body::Results {
            results: vec![Outcome {
                code: 10,
                value: Value::Uint(2),
            }],
        },
    );
    let is_stored = |action: &Action| matches!(action, Action::Acknowledged { .. });
    assert!(!after.iter().any(is_stored));
    assert_eq!(f.connection.status(&SYNC_ID).unwrap().pending_up, 1);
}

#[test]
fn a_group_that_cannot_be_signed_is_kept_not_dropped() {
    let mut f = Fixture::new();
    f.logged_in();
    // Not under one of this device's ids: kept, counted, and the error is in the status.
    let other = f.handle(Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction([0xb2; 16], 1, 1)],
    });
    assert_eq!(sent(&other), []);
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(status.pending_up, 1);
    assert_eq!(status.error.unwrap().name, "invalidValue");
    // The device's own transactions still go.
    let own = f.wait(2_000);
    assert_eq!(own, []);
    let own = sent(&f.handle(Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
    }));
    assert!(matches!(own[0].body, Body::PutBatches { .. }));
    assert_eq!(f.connection.status(&SYNC_ID).unwrap().pending_up, 2);
}

#[test]
#[allow(clippy::too_many_lines)] // one story, from the refusal to the login after the wait
fn a_rate_limited_login_holds_that_database_alone() {
    let options = SyncOptions {
        retry_later: 7_000,
        ..SyncOptions::default()
    };
    let mut f = Fixture::with(options);
    f.logged_in();
    // A second database joins on the same connection.
    let other: [u8; 16] = [4; 16];
    let joining = super::Joining {
        sync_id: other,
        identity: [1; 32],
        device: PrivateKeys::from_seeds(&Seeds::generate(&f.random).unwrap()),
        target: BTreeMap::new(),
        added_by: None,
        added_before: None,
    };
    f.connection.add(DatabaseSync::join(joining));
    let refuse = |f: &mut Fixture, error: Body| {
        let ask = sent(&f.handle(Event::Timer));
        assert_eq!(ask[0].body, Body::GetChallenge);
        let nonce = [6; 32];
        let login = sent(&f.receive(ask[0].request_id, Body::Challenge { version: 1, nonce }));
        assert!(matches!(&login[0].body, Body::Login { sync_ids, .. } if sync_ids == &[other]));
        f.receive(login[0].request_id, error)
    };
    // `rateLimited` with its wait: the connection stays open, and the first database goes on.
    let limited = Body::Error {
        code: 21,
        value: Value::Uint(5_000),
    };
    let actions = refuse(&mut f, limited);
    assert!(
        !actions.contains(&Action::Close),
        "the shared connection stays open"
    );
    let error = f.connection.status(&other).unwrap().error.unwrap();
    assert_eq!(error.retry_at, Some(f.now + 5_000));
    // A push of the first database's heads starts its exchange at once.
    let fetch = sent(&f.reply_heads(0, BTreeMap::from([([7; 16], 1)])));
    assert!(
        matches!(
            fetch[..],
            [Message {
                body: Body::FetchBatches { .. },
                ..
            }]
        ),
        "the first database syncs: {fetch:?}"
    );
    let empty = Body::Batches {
        sync_id: SYNC_ID,
        batches: Vec::new(),
        more: false,
    };
    f.receive(fetch[0].request_id, empty);
    assert_eq!(f.wait(4_000), []);
    // After the wait it logs in again; a retry code in the login's results, which carries no
    // wait, holds it for `retryLater`.
    f.now += 1_000;
    let actions = refuse(
        &mut f,
        Body::LoginResult {
            token: [0; 32],
            expires: u64::MAX,
            results: BTreeMap::from([(other, 23)]),
        },
    );
    assert!(!actions.contains(&Action::Close));
    let error = f.connection.status(&other).unwrap().error.unwrap();
    assert_eq!(error.retry_at, Some(f.now + 7_000));
    let held_until = f.now + 7_000;
    f.handle(Event::Closed);
    assert_eq!(f.connection.state(), ConnectionState::Waiting);
    f.now += 2_000;
    f.handle(Event::Timer);
    let challenge = f.handle(Event::Connected);
    assert_eq!(sent(&challenge), []);
    let login = sent(&f.receive(
        0,
        Body::Challenge {
            version: 1,
            nonce: [8; 32],
        },
    ));
    assert!(
        matches!(&login[0].body, Body::Login { sync_ids, .. } if sync_ids == &[SYNC_ID]),
        "only the first database logs in before the wait is over"
    );
    // Once the wait is over, the held database logs in on this new connection.
    f.receive(
        login[0].request_id,
        Body::LoginResult {
            token: [0; 32],
            expires: u64::MAX,
            results: BTreeMap::from([(SYNC_ID, 0)]),
        },
    );
    assert_eq!(
        f.connection.wakes_at().map(|at| at <= held_until),
        Some(true)
    );
    f.now = held_until;
    let ask = sent(&f.handle(Event::Timer));
    assert!(
        matches!(
            ask[..],
            [Message {
                body: Body::GetChallenge,
                ..
            }]
        ),
        "{ask:?}"
    );
    // The hold is over: while the login goes, it no longer wakes the caller.
    assert!(f.connection.wakes_at().is_none_or(|at| at > f.now));
    let again = sent(&f.receive(
        ask[0].request_id,
        Body::Challenge {
            version: 1,
            nonce: [9; 32],
        },
    ));
    assert!(
        again
            .iter()
            .any(|m| matches!(&m.body, Body::Login { sync_ids, .. } if sync_ids == &[other])),
        "{again:?}"
    );
}

/// The relay's `error` with `code`.
fn refusal(code: super::codes::ErrorCode) -> Body {
    Body::Error {
        code: code.code(),
        value: Value::Null,
    }
}

#[test]
fn a_create_the_relay_refuses_waits_for_the_app() {
    let refused = super::codes::ErrorCode::AdmissionRefused;
    let mut f = Fixture::new();
    f.handle(Event::Start);
    let create = sent(&f.handle(Event::Connected));
    assert_eq!(
        sent(&f.receive(create[0].request_id, refusal(refused))),
        [],
        "not sent again by itself"
    );
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(status.state, super::State::Stopped);
    assert_eq!(status.error.map(|e| e.name), Some("admissionRefused"));
    let again = sent(&f.handle(Event::SyncNow));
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
        admission: admission.map(<[u8]>::to_vec),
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
    let refused = super::codes::ErrorCode::AdmissionRefused;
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
    let exists = super::codes::ErrorCode::DatabaseExists;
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
