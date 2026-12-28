//! Own batches that the relay lost and gets again (`spec/sync.md` section 7.5, "Made again"),
//! against a relay that lies, or that another holder of the keys wrote to.

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::super::tests::{heads_of, stored, two};
use super::super::{DatabaseSync, Requested};
use crate::batch::{Link, OwnChain, test_transaction};
use crate::device_list::{Entry, Kind, LastBatch};
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, LoggedBatch, NewKeysReason};
use crate::protocol::message::{Body, Outcome, Value};
use crate::protocol::options::SyncOptions;
use crate::protocol::status::Notice;
use crate::testing::{A_ID, SYNC_ID, World};

const COUNT: u64 = 5;
const NOW: u64 = 1_000_000;
const HOUR: u64 = 60 * 60 * 1_000;

/// A, whose batches the relay all took, with its log, and B.
struct Lost {
    world: World,
    a: DatabaseSync,
    b: DatabaseSync,
    log: Vec<LoggedBatch>,
}

impl Lost {
    fn new() -> Self {
        let (world, mut a, b) = two();
        let mut log = Vec::new();
        for number in 1..=COUNT {
            let before = a.chains.get(&A_ID).copied();
            let before = before.unwrap_or(OwnChain::new(A_ID));
            let transaction = test_transaction(A_ID, number, 1);
            a.own_transactions(vec![transaction.clone()], number);
            a.flush_window();
            a.seal(number, &world.random, &mut Vec::new()).unwrap();
            a.on_put_results(&[(A_ID, number)], &[stored()], number, &mut Vec::new());
            let link = Link {
                hash: a.chains[&A_ID].hash,
                previous: before.hash,
                first_write: number,
                last_write: number,
                quarantined: false,
            };
            log.push(LoggedBatch {
                number,
                link,
                transactions: vec![transaction],
            });
        }
        assert_eq!(a.chains[&A_ID].number, COUNT);
        Self { world, a, b, log }
    }

    /// A seals two more batches, 6 and 7. The first may be at the relay, which never answered.
    fn two_waiting(&mut self) {
        self.seal_two();
        self.a.batches_go(&[(A_ID, COUNT + 1)], &mut Vec::new());
        self.a.batches_lost();
    }

    /// The same, but the relay said that it did not take the first.
    fn one_refused(&mut self) {
        self.seal_two();
        let sent = [(A_ID, COUNT + 1)];
        self.a.batches_go(&sent, &mut Vec::new());
        let results = [refused(ErrorCode::RateLimited)];
        self.a.on_put_results(&sent, &results, NOW, &mut Vec::new());
        self.a.put_after = 0;
    }

    fn seal_two(&mut self) {
        for number in [COUNT + 1, COUNT + 2] {
            let waiting = std::mem::take(&mut self.a.unacked);
            let transaction = test_transaction(A_ID, number, 1);
            self.a.own_transactions(vec![transaction], number);
            self.a.flush_window();
            let mut out = Vec::new();
            self.a.seal(number, &self.world.random, &mut out).unwrap();
            for batch in waiting.into_iter().rev() {
                self.a.unacked.push_front(batch);
            }
        }
        assert_eq!(self.a.own_from(A_ID, 0), [COUNT + 1, COUNT + 2]);
    }

    /// The relay names `head` as A's last batch.
    fn heads(&mut self, head: u64) {
        let heads = heads_of(&self.a, &[A_ID], head);
        self.a.on_heads(heads, true);
    }

    /// What A next sends or looks at of its lost batches at `now`, if anything.
    fn next(&mut self, now: u64) -> Option<Requested> {
        for _ in 0..12 {
            let mut out = Vec::new();
            self.a.relay_losses_tick(now);
            self.a.prepare(now, &self.world.random, &mut out).unwrap();
            for action in out {
                if let Action::ReadOwnBatches { numbers, .. } = action {
                    let read =
                        |batch: &&LoggedBatch| (numbers.0..=numbers.1).contains(&batch.number);
                    let batches = self.log.iter().filter(read).cloned().collect();
                    self.a.own_batches_read(A_ID, batches);
                }
            }
            let request = self.a.next_request(now);
            if request.is_some() {
                self.a.reply_came();
            }
            match request {
                Some((_, again @ (Requested::PutAgain(_) | Requested::LookAgain(..)))) => {
                    return Some(again);
                }
                Some((Body::FetchEntries { .. }, _)) => {
                    self.a.on_entries(&[], false, now, &mut Vec::new());
                }
                _ => {}
            }
        }
        None
    }

    /// Batch `number` of A's id, signed with the keys of `signer`, over another write.
    fn another(&self, number: u64, by_a: bool) -> Vec<u8> {
        let before = self.log.iter().find(|batch| batch.number + 1 == number);
        let mut chain = OwnChain::new(A_ID);
        chain.number = number - 1;
        chain.hash = before.map_or([0; 32], |batch| batch.link.hash);
        chain.last_write = number - 1;
        let keys = if by_a {
            &self.a.device
        } else {
            self.world.device('C')
        };
        let write = vec![test_transaction(A_ID, number, 2)];
        let packing = SyncOptions::default().packing();
        let signed = chain.sign_next(SYNC_ID, write, packing, keys, &self.world.random);
        let key = self.a.keys.batch_key(&World::epoch_key(1), 1);
        let (batch, _) = signed.unwrap();
        batch.seal(1, &key, 4_096, &self.world.random).unwrap()
    }
}

fn numbers(requested: Option<Requested>) -> Vec<u64> {
    match requested {
        Some(Requested::PutAgain(sent)) => sent.into_iter().map(|(_, number)| number).collect(),
        other => panic!("batches made again, not {other:?}"),
    }
}

fn refused(code: ErrorCode) -> Outcome {
    let value = Value::Null;
    let code = code.code();
    Outcome { code, value }
}

/// A relay that says in turn that it has all and that it lost all, on one connection, gets the
/// batches once in each wait, though it takes one of them each time.
#[test]
fn heads_that_go_up_and_down_get_no_batches_without_a_wait() {
    let mut lost = Lost::new();
    let mut puts = 0;
    let mut round = |lost: &mut Lost, now: u64| {
        lost.heads(COUNT);
        assert!(lost.next(now).is_none(), "nothing is lost");
        lost.heads(0);
        if let Some(Requested::PutAgain(sent)) = lost.next(now) {
            let mut results = vec![refused(ErrorCode::Internal); sent.len()];
            results[0] = stored();
            lost.a
                .on_again_results(&sent, &results, now, &mut Vec::new());
            lost.a.put_after = 0;
            puts += 1;
        }
    };
    for _ in 0..100 {
        round(&mut lost, NOW);
    }
    for minute in 1..=6 * 60 {
        round(&mut lost, NOW + minute * 60_000);
    }
    assert!((3..=16).contains(&puts), "{puts}");
}

/// A connection that drops before the relay answers does not make the next try wait, however often.
#[test]
fn dropped_connections_do_not_hold_lost_batches_back() {
    let mut lost = Lost::new();
    for times in 0..20 {
        lost.heads(0);
        let sent = numbers(lost.next(NOW + times));
        assert_eq!(sent, [1, 2, 3, 4, 5], "{times}");
        lost.a.again_connection_closed();
        lost.a.put_after = 0;
    }
    // What was taken before it dropped stays, and the rest goes on.
    lost.heads(0);
    assert_eq!(numbers(lost.next(NOW + 20)), [1, 2, 3, 4, 5]);
    lost.a.relay_has_again(A_ID, 2);
    lost.a.again_connection_closed();
    lost.heads(2);
    let Some(Requested::LookAgain(_, 2)) = lost.next(NOW + 21) else {
        panic!("the batch that the others chain on");
    };
    // A relay that lost those again waits its turn.
    lost.a.again_connection_closed();
    lost.heads(0);
    assert!(lost.next(NOW + 22).is_none());
    let error = lost.a.shown_error().unwrap();
    assert_eq!(error.name, "relayLostData");
    let retry_at = error.retry_at.expect("the app sees when they go");
    assert!((NOW + 22..=NOW + HOUR).contains(&retry_at));
    assert_eq!(lost.a.again_wakes_at(), Some(retry_at));
}

/// A cut-off that comes while the batches are on their way holds back those above it.
#[test]
fn a_cutoff_during_the_pass_ends_it() {
    let mut lost = Lost::new();
    lost.heads(0);
    assert_eq!(numbers(lost.next(NOW)), [1, 2, 3, 4, 5]);
    // B removes A, and names A's batch 2 as the last one that counts.
    let gone = lost.a.fingerprint;
    lost.b
        .remove_now(&[gone], &lost.world.random, &mut Vec::new())
        .unwrap();
    let removal = Entry::decode(&lost.b.outbox_entries[0]).unwrap();
    let mut kind = removal.body().kind.clone();
    if let Kind::RemoveDevice { cutoffs, .. } = &mut kind {
        let kept = LastBatch {
            number: 2,
            hash: Some(lost.log[1].link.hash),
        };
        *cutoffs = [(A_ID, kept)].into();
    }
    let heads = lost.a.list.state().heads();
    let parents = lost.a.list.entries().filter(|e| heads.contains(&e.hash()));
    let parents: Vec<&Entry> = parents.collect();
    let number = removal.body().number;
    let removal = lost.world.sign(&lost.b.device, number, &parents, kind);
    lost.a.list.receive(&removal.encode()).unwrap();
    assert_eq!(lost.a.list.state().cutoffs()[&A_ID].number, 2);
    let sent = lost.a.put_again_request();
    let Some((_, requested)) = sent else {
        panic!("those up to the cut-off");
    };
    assert_eq!(numbers(Some(requested)), [1, 2]);
    lost.a
        .bring_batches_back(NOW, &lost.world.random, &mut Vec::new())
        .unwrap();
    let pass = lost.a.again.pass.as_ref().unwrap();
    assert_eq!((pass.last, pass.ready.len()), (2, 2));
}

/// The relay has another batch where it lost one. The device keeps it as proof, tells the app and
/// asks for new keys, but the lost writes stay where they are. That they are lost is told of also
/// once the relay has as many batches as before.
#[test]
fn another_batch_at_a_lost_number_leads_to_new_keys() {
    for by_a in [true, false] {
        let mut lost = Lost::new();
        lost.heads(2);
        let Some(Requested::LookAgain(_, 2)) = lost.next(NOW) else {
            panic!("the relay's last batch is looked at");
        };
        let theirs = lost.another(2, by_a);
        let mut out = Vec::new();
        lost.a
            .on_look_again(A_ID, 2, std::slice::from_ref(&theirs), &mut out);
        assert!(out.contains(&Action::StoreProof {
            sync_id: SYNC_ID,
            device_id: A_ID,
            number: 2,
            object: theirs,
        }));
        let (device_id, number) = (A_ID, 2);
        let (notice, why) = if by_a {
            let notice = Notice::Equivocation { device_id, number };
            (notice, NewKeysReason::Equivocation)
        } else {
            let notice = Notice::BatchConflict { device_id, number };
            (notice, NewKeysReason::BatchConflict)
        };
        assert_eq!(lost.a.notices, [notice]);
        let asks = |action: &Action| matches!(action, Action::NewKeysNeeded { reason, .. } if *reason == why);
        assert!(out.iter().any(asks), "{out:?}");
        let moves = |action: &Action| matches!(action, Action::OwnBatchesDropped { .. });
        assert!(!out.iter().any(moves), "others may hold them: {out:?}");
        assert_eq!(lost.a.chains[&A_ID].number, COUNT);
        for head in [2, COUNT, COUNT + 3] {
            lost.heads(head);
            assert!(!matches!(
                lost.next(NOW + HOUR),
                Some(Requested::PutAgain(_))
            ));
            let error = lost.a.shown_error().map(|error| error.name);
            assert_eq!(error, Some("relayLostData"), "{head}");
        }
    }
}

/// Bytes that nobody can have made at the number of a lost batch are the relay's fault: it is asked
/// again later, and no keys change.
#[test]
fn bytes_that_do_not_open_at_a_lost_number_are_the_relays_fault() {
    let mut lost = Lost::new();
    lost.heads(2);
    assert!(matches!(lost.next(NOW), Some(Requested::LookAgain(_, 2))));
    let mut theirs = lost.another(2, true);
    *theirs.last_mut().unwrap() ^= 1;
    let mut out = Vec::new();
    lost.a.on_look_again(A_ID, 2, &[theirs], &mut out);
    let (device_id, number) = (A_ID, 2);
    assert_eq!(lost.a.notices, [Notice::RelayFault { device_id, number }]);
    assert_eq!(out, []);
    assert!(lost.next(NOW + 1).is_none(), "later");
    let retry_at = lost.a.again_retry_at().unwrap();
    assert!(lost.next(retry_at).is_some());
}

/// The relay has some of the batches after all. The highest one that it refuses, once it is the
/// same, settles all before it, and those it took after it.
#[test]
fn one_look_settles_every_conflict_of_a_reply() {
    let mut lost = Lost::new();
    lost.heads(0);
    let Some(Requested::PutAgain(sent)) = lost.next(NOW) else {
        panic!("all go");
    };
    let conflict = refused(ErrorCode::Conflict);
    let results = [
        conflict.clone(),
        conflict.clone(),
        conflict,
        stored(),
        stored(),
    ];
    lost.a
        .on_again_results(&sent, &results, NOW, &mut Vec::new());
    let ready = lost.a.again.pass.as_ref().unwrap().ready.iter();
    let ready = ready.map(|(number, _, object)| (*number, object.clone()));
    let own: Vec<(u64, Vec<u8>)> = ready.collect();
    assert!(matches!(lost.next(NOW), Some(Requested::LookAgain(_, 3))));
    let mut out = Vec::new();
    lost.a.on_look_again(A_ID, 3, &[own[2].1.clone()], &mut out);
    assert!(lost.a.again.pass.is_none(), "the relay has them all");
    assert!(!lost.a.waits_for_lost());
}

/// Whether `out` drops the batches of A's id from `from` on, and no others.
fn drops_from(out: &[Action], from: u64) -> bool {
    let mut dropped = out.iter().filter_map(|action| match action {
        Action::OwnBatchesDropped { from, .. } => Some(*from),
        _ => None,
    });
    dropped.next() == Some(from) && dropped.next().is_none()
}

/// Batches that wait behind lost ones whose place is taken: one that the relay never took moves
/// under the new keys. One that it may have had before the loss does not, as another device may
/// hold it, and the app is told.
#[test]
fn what_waits_behind_a_taken_place_moves_unless_the_relay_may_have_had_it() {
    let mut lost = Lost::new();
    lost.two_waiting();
    lost.heads(2);
    assert!(matches!(lost.next(NOW), Some(Requested::LookAgain(_, 2))));
    let theirs = lost.another(2, true);
    let mut out = Vec::new();
    lost.a.on_look_again(A_ID, 2, &[theirs], &mut out);
    let place = |wanted: fn(&Action) -> bool| out.iter().position(wanted).unwrap();
    let proof = place(|action| matches!(action, Action::StoreProof { .. }));
    let keys = place(|action| matches!(action, Action::NewKeysNeeded { .. }));
    let dropped = place(|action| matches!(action, Action::OwnBatchesDropped { .. }));
    assert!(proof < keys && keys < dropped, "{out:?}");
    assert!(drops_from(&out, COUNT + 2), "{out:?}");
    assert!(lost.a.unacked.is_empty());
    assert_eq!(lost.a.chains[&A_ID].number, COUNT + 1);
    assert!(left_out(&lost, 1), "{:?}", lost.a.notices);
}

fn left_out(lost: &Lost, batches: u64) -> bool {
    let device = lost.a.fingerprint;
    let told = Notice::BatchesLeftOut { device, batches };
    lost.a.notices.contains(&told)
}

/// The relay refused a batch, and then shows one of another holder of the epoch's key where it
/// lost an earlier one. It may work with that holder, and have given the refused one to others: it
/// stays, and the app is told. One never sent moves. A copy's batch needs this device's own keys,
/// so there the refusal counts.
#[test]
fn a_refused_batch_moves_only_behind_a_batch_of_the_own_keys() {
    for by_a in [true, false] {
        let mut lost = Lost::new();
        lost.one_refused();
        lost.heads(2);
        assert!(matches!(lost.next(NOW), Some(Requested::LookAgain(_, 2))));
        let theirs = lost.another(2, by_a);
        let mut out = Vec::new();
        lost.a.on_look_again(A_ID, 2, &[theirs], &mut out);
        assert!(lost.a.unacked.is_empty());
        let first_moved = if by_a { COUNT + 1 } else { COUNT + 2 };
        assert!(drops_from(&out, first_moved), "{out:?}");
        assert_eq!(left_out(&lost, 1), !by_a, "{:?}", lost.a.notices);
        if !by_a {
            // An app that ends in between must not move the refused one once it has new keys.
            let place = |wanted: fn(&Action) -> bool| out.iter().position(wanted).unwrap();
            let settled = place(|action| matches!(action, Action::Acknowledged { .. }));
            let keys = place(|action| matches!(action, Action::NewKeysNeeded { .. }));
            let dropped = place(|action| matches!(action, Action::OwnBatchesDropped { .. }));
            assert!(settled < keys && keys < dropped, "{out:?}");
        }
    }
}

/// The same after a restart: the file says of a refused batch what it says of one never sent, so
/// both stay.
#[test]
fn after_a_restart_every_sealed_batch_counts_as_sent_behind_anothers() {
    let mut lost = Lost::new();
    lost.one_refused();
    let waiting = std::mem::take(&mut lost.a.unacked).into_iter();
    lost.a.unacked = waiting.map(|batch| batch.kept(false)).collect();
    lost.heads(2);
    assert!(matches!(lost.next(NOW), Some(Requested::LookAgain(_, 2))));
    let theirs = lost.another(2, false);
    let mut out = Vec::new();
    lost.a.on_look_again(A_ID, 2, &[theirs], &mut out);
    assert!(lost.a.unacked.is_empty());
    let moves = |action: &Action| matches!(action, Action::OwnBatchesDropped { .. });
    assert!(!out.iter().any(moves), "{out:?}");
    assert!(left_out(&lost, 2), "{:?}", lost.a.notices);
    let asks = |action: &Action| matches!(action, Action::NewKeysNeeded { .. });
    assert!(out.iter().any(asks), "{out:?}");
}

/// The relay refuses a new batch, as it has one of another copy there. If it is known to have lost
/// batches of the id, one that went without an answer may be at another device, and stays. If not,
/// the relay never stored it, and it moves.
#[test]
fn a_copys_batch_at_a_new_number_moves_what_waits_unless_the_relay_lost_batches() {
    for head in [2, COUNT] {
        let mut lost = Lost::new();
        lost.two_waiting();
        lost.heads(head);
        let theirs = lost.another(COUNT + 1, true);
        let mut out = Vec::new();
        lost.a
            .on_conflict_batches(A_ID, COUNT + 1, &[theirs], false, NOW, &mut out);
        let (device_id, number) = (A_ID, COUNT + 1);
        let told = Notice::Equivocation { device_id, number };
        assert!(lost.a.notices.contains(&told), "{:?}", lost.a.notices);
        assert!(lost.a.unacked.is_empty());
        let is_lost = head < COUNT;
        let first_moved = if is_lost { COUNT + 2 } else { COUNT + 1 };
        assert!(drops_from(&out, first_moved), "{head}: {out:?}");
        assert_eq!(left_out(&lost, 1), is_lost, "{:?}", lost.a.notices);
    }
}

/// The app ended before the batches were dropped, and has new keys since: the lost ones of the
/// earlier keys never come back, so those behind them are decided about in the same way.
#[test]
fn what_waits_behind_lost_batches_of_earlier_keys_is_decided_about() {
    let mut lost = Lost::new();
    lost.two_waiting();
    lost.a.own_ids = vec![[9; 16]];
    lost.a.reports.core_known = true;
    lost.a.outbox_entries.clear();
    lost.heads(2);
    lost.a.heads_due = false;
    lost.a.entries_due = false;
    let mut out = Vec::new();
    lost.a.settle_unreachable(&mut out);
    let moves = |action: &Action| {
        let why = NewKeysReason::IdNotOwned;
        matches!(action, Action::NewKeysNeeded { reason, .. } if *reason == why)
    };
    assert!(out.iter().any(moves), "{out:?}");
    assert!(drops_from(&out, COUNT + 2), "{out:?}");
    assert!(lost.a.unacked.is_empty());
    // Nothing is decided while the relay lacks nothing.
    let mut whole = Lost::new();
    whole.two_waiting();
    whole.a.own_ids = vec![[9; 16]];
    whole.a.reports.core_known = true;
    whole.heads(COUNT);
    whole.a.heads_due = false;
    whole.a.entries_due = false;
    whole.a.settle_unreachable(&mut Vec::new());
    assert_eq!(whole.a.unacked.len(), 2);
}
