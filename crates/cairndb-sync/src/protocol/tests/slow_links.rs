//! What the machine does on a slow link (`spec/sync.md` section 4.2, "Slow links"): how much it
//! asks for at once, how long it waits, and what a refusal holds back. The property tests' own
//! `slow_link` runs whole devices over one.

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::*;
use crate::protocol::ErrorCode;

const OTHER: [u8; 16] = [7; 16];

impl Fixture {
    /// Connects again after a close and logs in; returns the id of the `getHeads` that follows.
    pub(super) fn reconnect(&mut self) -> u32 {
        self.now = self.connection.wakes_at().unwrap();
        assert_eq!(self.handle(Event::Timer), [Action::Connect]);
        self.handle(Event::Connected);
        let nonce = [3; 32];
        let login = sent(&self.receive(0, Body::Challenge { version: 1, nonce }));
        let opened = Body::LoginResult {
            token: [0; 32],
            expires: u64::MAX,
            results: BTreeMap::from([(SYNC_ID, 0)]),
        };
        let heads = sent(&self.receive(login[0].request_id, opened));
        assert!(matches!(heads[0].body, Body::GetHeads { .. }));
        heads[0].request_id
    }

    /// Answers `getHeads` with one batch of another device to fetch.
    fn fetch(&mut self, heads: u32) -> Message {
        let mut fetch = sent(&self.reply_heads(heads, BTreeMap::from([(OTHER, 1)])));
        assert_eq!(fetch.len(), 1);
        fetch.remove(0)
    }

    /// Asks for the heads.
    fn ask(&mut self) -> u32 {
        let heads = sent(&self.handle(Event::SyncNow));
        assert!(matches!(heads[0].body, Body::GetHeads { .. }));
        heads[0].request_id
    }

    /// Lets time pass with nothing from the relay until the connection is closed; returns how
    /// long that took.
    fn until_closed(&mut self) -> u64 {
        let start = self.now;
        loop {
            self.now = self.connection.wakes_at().unwrap();
            if self.handle(Event::Timer).contains(&Action::Close) {
                return self.now - start;
            }
        }
    }

    /// Makes one transaction of this device; returns the id of the `putBatches` that sends it.
    fn put_one(&mut self) -> u32 {
        let own = Event::Transactions {
            sync_id: SYNC_ID,
            transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
        };
        let put = sent(&self.handle(own));
        assert!(matches!(put[0].body, Body::PutBatches { .. }), "{put:?}");
        put[0].request_id
    }

    /// Answers `getHeads` with a report counter.
    fn reply_reports(&mut self, id: u32, reports: u64) -> Vec<Message> {
        let list = self.connection.database(&SYNC_ID).unwrap().device_list();
        let entry_heads = list.state().heads().iter().copied().collect();
        let heads = DatabaseHeads {
            sync_id: SYNC_ID,
            batch_heads: BTreeMap::new(),
            entry_heads,
            reports,
            snapshot: None,
        };
        let databases = vec![heads];
        sent(&self.receive(id, Body::Heads { databases }))
    }
}

fn max_bytes(message: &Message) -> u64 {
    let Body::FetchBatches { max_bytes, .. } = message.body else {
        panic!("fetchBatches, not {:?}", message.body);
    };
    max_bytes
}

/// The answer to a `putBatches` of one batch that is to go again after `wait`.
fn refused_result(wait: u64) -> Body {
    let later = Outcome {
        code: ErrorCode::RateLimited.code(),
        value: Value::Uint(wait),
    };
    Body::Results {
        results: vec![later],
    }
}

fn refusal(wait: u64) -> Body {
    Body::Error {
        code: ErrorCode::RateLimited.code(),
        value: Value::Uint(wait),
    }
}

/// Each connection that ends with batches asked for halves what the next asks for; at the
/// least, where one batch may still be large, the wait grows instead, and is bounded. A
/// connection with nothing large on its way is still found dead after `deadAfter`.
#[test]
fn a_fetch_cut_off_asks_for_less_then_waits_longer() {
    let mut f = Fixture::new();
    f.logged_in();
    let mut heads = f.ask();
    for (kib, wait) in [
        (1_024, 60_000),
        (512, 60_000),
        (256, 60_000),
        (256, 120_000),
        (256, 240_000),
        (256, 384_000),
        (256, 384_000),
    ] {
        let fetch = f.fetch(heads);
        assert_eq!(max_bytes(&fetch), kib << 10);
        assert_eq!(f.until_closed(), wait, "asking for {kib} KiB");
        heads = f.reconnect();
    }
    assert_eq!(f.until_closed(), 60_000, "only the heads are waited for");
    let heads = f.reconnect();
    let fetch = f.fetch(heads);
    let empty = Body::Batches {
        sync_id: SYNC_ID,
        batches: Vec::new(),
        more: false,
    };
    f.receive(fetch.request_id, empty);
    let heads = f.ask();
    f.fetch(heads);
    assert_eq!(f.until_closed(), 60_000, "all that was waited for came");
}

/// A relay that answers pings and never the fetch, as one that sends its reply a few bytes at a
/// time would look, is given up at the limit, however long the connection waits by then.
#[test]
fn pings_answered_do_not_make_a_fetch_wait_without_end() {
    let mut f = Fixture::new();
    f.logged_in();
    let mut heads = f.ask();
    for wait in [60_000, 60_000, 60_000, 120_000, 240_000, 384_000, 384_000] {
        f.fetch(heads);
        let start = f.now;
        loop {
            f.now = f.connection.wakes_at().unwrap();
            let actions = f.handle(Event::Timer);
            if actions.contains(&Action::Close) {
                break;
            }
            for ping in sent(&actions) {
                assert_eq!(ping.body, Body::Ping);
                f.receive(ping.request_id, Body::Pong);
            }
        }
        assert_eq!(f.now - start, wait);
        heads = f.reconnect();
    }
}

/// With short timers a message of 200 KiB may be too large as well: it is waited for longer,
/// and a small one is not.
#[test]
fn an_upload_that_cannot_be_smaller_is_waited_for_longer() {
    for (padding, waits) in [
        (256 << 10, [10_000, 20_000, 40_000, 80_000]),
        (32 << 10, [10_000; 4]),
    ] {
        let mut f = Fixture::with(SyncOptions {
            keep_alive: 5_000,
            dead_after: 10_000,
            reply_timeout: 10_000,
            padding_minimum: padding,
            ..SyncOptions::default()
        });
        f.logged_in();
        f.put_one();
        // One batch goes whole, so only its wait can grow.
        f.handle(Event::Closed);
        for wait in waits {
            let heads = f.reconnect();
            let put = sent(&f.reply_heads(heads, BTreeMap::new()));
            assert!(matches!(put[0].body, Body::PutBatches { .. }));
            assert_eq!(f.until_closed(), wait);
        }
    }
}

/// A wait after a refused `putBatches` that passes while another request is on its way, or while
/// everything is held back, does not ask for a wake in the past.
#[test]
fn a_wait_that_passes_during_a_request_or_a_hold_wakes_nothing() {
    for held in [false, true] {
        let mut f = Fixture::new();
        f.logged_in();
        let put = f.put_one();
        f.receive(put, refused_result(10_000));
        let heads = f.ask();
        if held {
            f.receive(heads, refusal(20_000));
            assert_eq!(f.connection.state(), ConnectionState::Live);
        } else {
            f.fetch(heads);
        }
        f.now += 15_000;
        f.handle(Event::Timer);
        assert!(f.connection.wakes_at().unwrap() > f.now, "held: {held}");
    }
}

/// With 32 requests waiting, nothing asks for a wake in the past, and pings leave the last place
/// for a request.
#[test]
fn with_no_room_for_a_request_nothing_wakes_until_a_reply() {
    let mut f = Fixture::with(SyncOptions {
        keep_alive: 5_000,
        dead_after: 600_000,
        reply_timeout: 600_000,
        ..SyncOptions::default()
    });
    f.logged_in();
    let heads = f.ask();
    f.receive(heads, refusal(300_000));
    let mut waiting = Vec::new();
    let mut written = false;
    loop {
        let at = f.connection.wakes_at().unwrap();
        assert!(at > f.now, "a wake at {at}, now {}", f.now);
        f.now = at;
        let actions = f.handle(Event::Timer);
        if actions.contains(&Action::Close) {
            break;
        }
        waiting.extend(sent(&actions));
        if waiting.len() == 32 && !written {
            written = true;
            let own = Event::Transactions {
                sync_id: SYNC_ID,
                transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
            };
            assert_eq!(f.handle(own), [], "sealed once it can be sent");
        }
    }
    assert!(written);
    assert_eq!(waiting.len(), 32);
    let last = waiting.pop().unwrap();
    assert!(waiting.iter().all(|ping| ping.body == Body::Ping));
    assert!(matches!(last.body, Body::GetHeads { .. }), "{last:?}");
}

/// The database whose request was waited for when the connection closed goes last on the next
/// one: its large message does not keep the others from syncing.
#[test]
fn a_database_that_lost_the_connection_lets_the_others_go_first() {
    for lost_by_other in [true, false] {
        let mut f = Fixture::new();
        f.logged_in();
        let other = [4; 16];
        let joining = crate::protocol::Joining {
            sync_id: other,
            identity: [1; 32],
            device: PrivateKeys::from_seeds(&Seeds::generate(&f.random).unwrap()),
            target: BTreeMap::new(),
            added_by: None,
            added_before: None,
        };
        f.connection.add(DatabaseSync::join(joining));
        if lost_by_other {
            let ask = sent(&f.handle(Event::Timer));
            let nonce = [6; 32];
            let challenge = Body::Challenge { version: 1, nonce };
            let login = sent(&f.receive(ask[0].request_id, challenge));
            let opened = Body::LoginResult {
                token: [0; 32],
                expires: u64::MAX,
                results: BTreeMap::from([(other, 0)]),
            };
            let heads = sent(&f.receive(login[0].request_id, opened));
            assert!(matches!(&heads[0].body, Body::GetHeads { sync_ids } if sync_ids == &[other]));
        }
        f.handle(Event::Closed);
        f.now = f.connection.wakes_at().unwrap();
        f.handle(Event::Timer);
        f.handle(Event::Connected);
        let nonce = [3; 32];
        let login = sent(&f.receive(0, Body::Challenge { version: 1, nonce }));
        let first = if lost_by_other { SYNC_ID } else { other };
        assert!(matches!(&login[0].body, Body::Login { sync_ids, .. } if sync_ids == &[first]));
    }
}

/// The longer wait lasts while an upload waits after a refusal: it is still to come through.
/// Once it is stored, the wait is the normal one again.
#[test]
fn a_refused_upload_keeps_the_longer_wait() {
    let mut f = Fixture::new();
    f.logged_in();
    let put = f.put_one();
    f.connection.patience_up.longer(60_000);
    assert_eq!(f.connection.patience_up.stretch(0), 120_000);
    f.receive(put, refused_result(10_000));
    assert_eq!(f.connection.patience_up.stretch(0), 120_000, "refused");
    f.now += 10_000;
    let again = sent(&f.handle(Event::Timer));
    assert!(matches!(again[0].body, Body::PutBatches { .. }));
    let ok = Outcome {
        code: 0,
        value: Value::Uint(0),
    };
    let results = vec![ok];
    f.receive(again[0].request_id, Body::Results { results });
    assert_eq!(f.connection.patience_up.stretch(0), 0, "stored");
}

/// A link may be fast one way only: a large reply that came fast ends the longer wait for
/// replies, not the one for uploads.
#[test]
fn each_way_has_its_own_longer_wait() {
    let mut f = Fixture::new();
    f.logged_in();
    let heads = f.ask();
    let fetch = f.fetch(heads);
    f.connection.patience_up.longer(60_000);
    f.connection.patience_down.longer(60_000);
    let large = Body::Batches {
        sync_id: SYNC_ID,
        batches: vec![vec![0; 1 << 20]],
        more: true,
    };
    f.receive(fetch.request_id, large);
    assert_eq!(f.connection.patience_down.stretch(0), 0);
    assert_eq!(f.connection.patience_up.stretch(0), 120_000);
}

/// A request's time starts when its turn comes: a reply to one before it shows the connection
/// lives. A reply to one after it does not: the relay passed it over.
#[test]
fn a_reply_is_waited_for_from_its_turn() {
    let mut f = Fixture::new();
    f.logged_in();
    f.now += 25_000;
    let ping = sent(&f.handle(Event::Timer))[0].request_id;
    f.ask();
    f.now += 50_000;
    f.receive(ping, Body::Pong);
    assert_eq!(f.until_closed(), 60_000, "from the reply before it");

    let mut f = Fixture::new();
    f.logged_in();
    f.ask();
    let asked = f.now;
    f.now += 25_000;
    let ping = sent(&f.handle(Event::Timer))[0].request_id;
    f.now += 25_000;
    f.receive(ping, Body::Pong);
    f.until_closed();
    assert_eq!(f.now, asked + 60_000, "passed over");
}

/// `rateLimited` for batches holds back only the fetching: the device's own changes go at once,
/// and the next fetch asks for less.
#[test]
fn a_refused_fetch_does_not_hold_the_devices_own_changes() {
    let mut f = Fixture::new();
    f.logged_in();
    let heads = f.ask();
    let fetch = f.fetch(heads);
    assert_eq!(sent(&f.receive(fetch.request_id, refusal(20_000))), []);
    let until = f.now + 20_000;
    let status = f.connection.status(&SYNC_ID).unwrap();
    assert_eq!(status.state, super::super::State::Syncing);
    assert_eq!(status.error.unwrap().retry_at, Some(until));

    let own = Event::Transactions {
        sync_id: SYNC_ID,
        transactions: vec![test_transaction(DEVICE_ID, 1, 1)],
    };
    let put = sent(&f.handle(own));
    assert!(matches!(put[0].body, Body::PutBatches { .. }), "{put:?}");
    let ok = Outcome {
        code: 0,
        value: Value::Uint(0),
    };
    let stored = f.receive(put[0].request_id, Body::Results { results: vec![ok] });
    assert_eq!(sent(&stored), [], "batches still wait");
    f.now = until - 1;
    assert_eq!(sent(&f.handle(Event::Timer)), []);
    assert_eq!(f.connection.wakes_at(), Some(until));
    f.now = until;
    let again = sent(&f.handle(Event::Timer));
    assert_eq!(max_bytes(&again[0]), 512 << 10);
}

/// Reports that were refused, or whose connection closed, are asked for again; once they came,
/// the same counter asks for nothing.
#[test]
fn reports_that_did_not_come_are_asked_for_again() {
    let fetch_reports = Body::FetchReports { sync_id: SYNC_ID };
    let mut f = Fixture::new();
    f.logged_in();
    let heads = f.ask();
    let fetch = f.reply_reports(heads, 5);
    assert_eq!(fetch[0].body, fetch_reports);
    assert_eq!(sent(&f.receive(fetch[0].request_id, refusal(20_000))), []);
    f.now += 20_000;
    let fetch = sent(&f.handle(Event::Timer));
    assert_eq!(fetch[0].body, fetch_reports, "after the refusal");

    f.handle(Event::Closed);
    let heads = f.reconnect();
    let fetch = f.reply_reports(heads, 5);
    assert_eq!(fetch[0].body, fetch_reports, "after the close");
    let reports = Body::Reports {
        sync_id: SYNC_ID,
        reports: Vec::new(),
    };
    assert_eq!(sent(&f.receive(fetch[0].request_id, reports)), []);
    let heads = f.ask();
    assert_eq!(f.reply_reports(heads, 5), []);
    let heads = f.ask();
    assert_eq!(f.reply_reports(heads, 6)[0].body, fetch_reports);
}
