//! Sending the device's own transactions (`spec/sync.md` section 7.5): gathered by the batching
//! window, numbered and signed on the device id's chain, sealed under the current epoch, kept
//! as the same bytes until the relay acknowledges them, and sent in order.

use std::collections::{BTreeSet, VecDeque};

use cairndb_crypto::RandomSource;

use super::{DatabaseSync, RETRY_LATER, Requested};
use crate::SendError;
use crate::batch::{Header, OwnChain, Received, open, span};
use crate::device_list::{DeviceId, Hash};
use crate::error::Error;
use crate::protocol::codes::{ErrorCode, Handling};
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::message::{
    Body, MAX_FETCH_BYTES, MAX_MESSAGE_BYTES, MAX_PUT_BATCHES, Outcome, Value,
};
use crate::protocol::status::Notice;

/// Room left in a `putBatches` message for its other bytes.
const PUT_MESSAGE_ROOM: usize = 64 << 10;

/// The longest wait a relay's retry time may set: 24 hours (section 14).
pub(crate) const MAX_RETRY_WAIT: u64 = 24 * 60 * 60 * 1000;

/// What the relay's bytes under an own batch's number are (7.5).
enum Verdict {
    Stored,
    Conflict,
    Equivocation,
    RelayFault,
}

/// One of the device's own sealed batches, until the relay acknowledges it.
#[derive(Debug)]
pub(super) struct OwnBatch {
    device_id: DeviceId,
    number: u64,
    object: Vec<u8>,
    transactions: usize,
    /// The signed batch's hash, when known.
    hash: Option<Hash>,
    /// The hash of the batch before it under the same id, when known (zeros for batch 1).
    previous: Option<Hash>,
}

impl OwnBatch {
    pub(super) fn new(
        device_id: DeviceId,
        number: u64,
        object: Vec<u8>,
        transactions: usize,
        hash: Option<Hash>,
        previous: Option<Hash>,
    ) -> Self {
        Self {
            device_id,
            number,
            object,
            transactions,
            hash,
            previous,
        }
    }

    pub(super) fn previous(&self) -> Option<Hash> {
        self.previous
    }

    pub(super) fn number(&self) -> u64 {
        self.number
    }

    pub(super) fn device_id(&self) -> DeviceId {
        self.device_id
    }
}

impl DatabaseSync {
    /// The device made `transactions` (their canonical encodings, the core's own entries, in
    /// order) at `now`: they go into the batching window, and what is ready is sealed.
    ///
    /// # Errors
    ///
    /// The random source's error when it has none to give; the transactions not sealed yet
    /// stay in memory and are sealed at the next call.
    pub(crate) fn own_transactions<R: RandomSource + ?Sized>(
        &mut self,
        transactions: Vec<Vec<u8>>,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        for transaction in transactions {
            let ready = self.gatherer.add(transaction, now);
            self.unsealed.extend(ready);
        }
        self.seal(random, out)
    }

    /// The batching window may have ended at `now`; or the app ended it (`flushSync`).
    pub(crate) fn poll_window<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        flush: bool,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        let ready = if flush {
            self.gatherer.flush(now)
        } else {
            self.gatherer.poll(now)
        };
        self.unsealed.extend(ready);
        self.seal(random, out)
    }

    /// Seals the groups of own transactions that wait, under the current epoch's key. Nothing
    /// is sealed while the list has no current epoch (it needs a rotation, 6.5) or this device
    /// lacks its key: the groups wait. A group that cannot be signed (not under one of this
    /// device's ids, or not continuing its chain) is not dropped (12.1): it and the later
    /// groups of its device id stay, in order, with the error in the status.
    pub(crate) fn seal<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        // A removed device seals nothing more; one that needs new keys seals nothing under its
        // id, and one changing its keys seals under the new id once the relay holds the entry
        // that adds it (7.9).
        if self.list.state().removed().contains(&self.fingerprint)
            || !self.lifecycle.is_settled()
            || self.lifecycle.is_new_keys_needed()
            || self.lifecycle.is_epoch_refused()
        {
            return Ok(());
        }
        let mut kept: VecDeque<Vec<Vec<u8>>> = VecDeque::new();
        let mut stuck: BTreeSet<Option<DeviceId>> = BTreeSet::new();
        let result = loop {
            let Some(transactions) = self.unsealed.pop_front() else {
                break Ok(());
            };
            let Some((epoch, key)) = self.keys.current(&self.list) else {
                self.unsealed.push_front(transactions);
                break Ok(());
            };
            let batch_key = self.keys.batch_key(key, epoch);
            let device_id = transactions
                .first()
                .and_then(|t| span(t))
                .map(|s| s.device_id)
                .filter(|id| self.own_ids.contains(id));
            if device_id.is_none() || stuck.contains(&device_id) {
                // Not an id of this device in the list: others would never take it in.
                if device_id.is_none() {
                    self.set_error("invalidValue", None, None);
                }
                stuck.insert(device_id);
                kept.push_back(transactions);
                continue;
            }
            let device_id = device_id.expect("checked above");
            let chain = self
                .chains
                .get(&device_id)
                .copied()
                .unwrap_or_else(|| OwnChain::new(device_id));
            let count = transactions.len();
            let (batch, next) =
                match chain.sign_next(self.sync_id, transactions.clone(), &self.device, random) {
                    Ok(signed) => signed,
                    Err(SendError::Random(error)) => {
                        self.unsealed.push_front(transactions);
                        break Err(error);
                    }
                    Err(SendError::Refused(error)) => {
                        self.set_error(error.name(), None, None);
                        stuck.insert(Some(device_id));
                        kept.push_back(transactions);
                        continue;
                    }
                };
            let object = match batch.seal(epoch, &batch_key, self.options.padding_minimum, random) {
                Ok(object) => object,
                Err(error) => {
                    self.unsealed.push_front(transactions);
                    break Err(error);
                }
            };
            self.chains.insert(device_id, next);
            self.fetched.insert(device_id, next.number);
            self.processed.insert(device_id, next.number);
            out.push(Action::RecordOwnBatch {
                sync_id: self.sync_id,
                chain: next,
                object: object.clone(),
                transactions: count,
            });
            self.unacked.push_back(OwnBatch::new(
                device_id,
                next.number,
                object,
                count,
                Some(next.hash),
                Some(chain.hash),
            ));
        };
        // The groups kept go back first, in their order, before those not tried.
        while let Some(group) = kept.pop_back() {
            self.unsealed.push_front(group);
        }
        result
    }

    /// The hash of own batch `number` of `device_id` while it waits for acknowledgement.
    pub(super) fn unacked_hash(&self, device_id: DeviceId, number: u64) -> Option<Hash> {
        self.unacked
            .iter()
            .find(|b| b.device_id == device_id && b.number == number)
            .and_then(|b| b.hash)
    }

    /// Whether every own transaction past the batching window is sealed, and the relay has
    /// acknowledged every batch under this device's current ids: batches under the ids of keys
    /// replaced after a conflict do not hold reports or a leave back (7.9).
    pub(super) fn own_batches_settled(&self) -> bool {
        self.unsealed.iter().all(Vec::is_empty)
            && self
                .unacked
                .iter()
                .all(|batch| !self.own_ids.contains(&batch.device_id))
    }

    /// Own transactions not yet acknowledged: waiting in the window, waiting to be sealed, or
    /// sealed and not acknowledged.
    pub(super) fn pending_up(&self) -> usize {
        self.gatherer.waiting()
            + self.unsealed.iter().map(Vec::len).sum::<usize>()
            + self.unacked.iter().map(|b| b.transactions).sum::<usize>()
    }

    /// A `putBatches` with the own batches not acknowledged, each device id in increasing
    /// number, up to 256 and the message limit; at least one.
    pub(super) fn put_request(&self) -> Option<(Body, Requested)> {
        let mut size = 0;
        let mut sent = Vec::new();
        let mut batches = Vec::new();
        for batch in &self.unacked {
            if self.blocked.contains_key(&batch.device_id) {
                continue;
            }
            if !batches.is_empty()
                && (batches.len() == MAX_PUT_BATCHES
                    || size + batch.object.len() > MAX_MESSAGE_BYTES - PUT_MESSAGE_ROOM)
            {
                break;
            }
            size += batch.object.len();
            sent.push((batch.device_id, batch.number));
            batches.push(batch.object.clone());
        }
        if batches.is_empty() {
            return None;
        }
        let body = Body::PutBatches {
            sync_id: self.sync_id,
            batches,
        };
        Some((body, Requested::Put(sent)))
    }

    /// The relay's `results` for a `putBatches` (7.5, "Results").
    ///
    /// - stored: the batch is acknowledged.
    /// - `gap`: the relay holds the numbers below the one it expects; those of this request
    ///   are acknowledged, and the one it expects goes again.
    /// - `beyondCutoff`: dropped when this device's own list holds the cut-off.
    /// - `conflict`: the device id's batches wait and go again later. Whether the relay's bytes
    ///   are another holder's or the relay's fault is left to the check of 7.5, so nothing is
    ///   reported to the app as a conflict on the relay's word.
    /// - `unknownEpoch`, `unknownDevice`, and retry codes: every batch waits and goes again
    ///   later.
    /// - anything else: the device id's batches are not sent again in this session.
    pub(crate) fn on_put_results(
        &mut self,
        sent: &[(DeviceId, u64)],
        results: &[Outcome],
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let later = now.saturating_add(RETRY_LATER);
        for (&(device_id, number), outcome) in sent.iter().zip(results) {
            if outcome.code == 0 {
                self.acknowledge(device_id, number, out);
                continue;
            }
            let code = ErrorCode::from_code(outcome.code).unwrap_or(ErrorCode::Internal);
            match (code, &outcome.value) {
                (ErrorCode::Gap, &Value::Uint(expected)) => {
                    // Only batches of this request count: the relay's word moves nothing else.
                    for &(id, below) in sent {
                        if id == device_id && below < expected {
                            self.acknowledge(id, below, out);
                        }
                    }
                    // A number this device sealed and no longer holds cannot go again.
                    let sealed = self.chains.get(&device_id).map_or(0, |c| c.number);
                    if expected <= sealed
                        && !self
                            .unacked
                            .iter()
                            .any(|b| b.device_id == device_id && b.number == expected)
                    {
                        self.blocked.insert(device_id, u64::MAX);
                        self.set_error(code.name(), Some(code), None);
                    }
                }
                (ErrorCode::BeyondCutoff, _) if self.beyond_own_cutoff(device_id, number) => {
                    // Dropped: the caller need not keep its bytes either.
                    self.acknowledge(device_id, number, out);
                    self.set_error(code.name(), Some(code), None);
                }
                (ErrorCode::UnknownEpoch | ErrorCode::UnknownDevice, _) => {
                    // The relay lacks an entry that another device sent first; the batches go
                    // again later.
                    self.put_after = later;
                    self.set_error(code.name(), Some(code), Some(later));
                    break;
                }
                (_, value) if code.handling() == Handling::Retry => {
                    let wait = match value {
                        Value::Uint(wait) => (*wait).clamp(1, MAX_RETRY_WAIT),
                        _ => RETRY_LATER,
                    };
                    self.put_after = now.saturating_add(wait);
                    self.set_error(code.name(), Some(code), Some(self.put_after));
                    break;
                }
                // The relay's bytes are fetched and judged before anything is reported.
                (ErrorCode::Conflict, _) => {
                    self.blocked.insert(device_id, u64::MAX);
                    self.conflicts.insert((device_id, number));
                    self.set_error(code.name(), Some(code), None);
                }
                // A `beyondCutoff` the device's own list does not bear out: tried again later.
                (ErrorCode::BeyondCutoff, _) => {
                    self.blocked.insert(device_id, later);
                    self.set_error(code.name(), Some(code), Some(later));
                }
                _ => {
                    self.blocked.insert(device_id, u64::MAX);
                    self.set_error(code.name(), Some(code), None);
                }
            }
        }
    }

    /// A `fetchBatches` for the relay's bytes under own batch `number` of `device_id`: every
    /// other device id is asked from the relay's head, so nothing else comes.
    pub(super) fn conflict_request(&self, device_id: DeviceId, number: u64) -> (Body, Requested) {
        let mut since = self
            .relay
            .as_ref()
            .map(|relay| relay.batch_heads.clone())
            .unwrap_or_default();
        for (id, &fetched) in &self.fetched {
            let at = since.entry(*id).or_insert(0);
            *at = (*at).max(fetched);
        }
        since.insert(device_id, number.saturating_sub(1));
        let body = Body::FetchBatches {
            sync_id: self.sync_id,
            since,
            max_bytes: MAX_FETCH_BYTES,
        };
        (body, Requested::Conflict(device_id, number))
    }

    /// The relay's bytes under own batch `number` of `device_id` after `conflict` (7.5,
    /// "Results" step 1):
    ///
    /// - the same signed batch (sealed again, or the same bytes): it is stored;
    /// - one that opens under the epoch's key but whose signature does not check: another
    ///   holder of the key wrote under this number (`batchConflict`);
    /// - one signed by this device's keys that is not this batch: its keys signed two
    ///   (`equivocation`);
    /// - anything else, or nothing: the relay's fault (`relayFault`); the batch goes again
    ///   later.
    ///
    /// After `batchConflict` or `equivocation` the device id's batches are not sent again: the
    /// relay's bytes are kept as proof, and the device asks for new keys (7.9).
    pub(crate) fn on_conflict_batches(
        &mut self,
        device_id: DeviceId,
        number: u64,
        batches: &[Vec<u8>],
        now: u64,
        out: &mut Vec<Action>,
    ) {
        self.conflicts.remove(&(device_id, number));
        let Some(own) = self
            .unacked
            .iter()
            .find(|b| b.device_id == device_id && b.number == number)
        else {
            self.blocked.remove(&device_id);
            return;
        };
        let (own_object, own_hash) = (own.object.clone(), own.hash);
        let theirs = batches.iter().find(|object| {
            Header::read(object).is_ok_and(|h| {
                h.sync_id == self.sync_id && h.device_id == device_id && h.number == number
            })
        });
        let verdict = theirs.map_or(Verdict::RelayFault, |object| {
            if *object == own_object {
                return Verdict::Stored;
            }
            match open(object, &self.keys, &self.list) {
                Ok(Received::Ready(opened)) if Some(opened.hash) == own_hash => Verdict::Stored,
                Ok(Received::Ready(_)) => Verdict::Equivocation,
                Err(Error::BadSignature) => Verdict::Conflict,
                _ => Verdict::RelayFault,
            }
        });
        match verdict {
            Verdict::Stored => {
                self.blocked.remove(&device_id);
                self.acknowledge(device_id, number, out);
                self.error = None;
            }
            Verdict::Conflict | Verdict::Equivocation => {
                let (notice, reason) = if matches!(verdict, Verdict::Conflict) {
                    (
                        Notice::BatchConflict { device_id, number },
                        NewKeysReason::BatchConflict,
                    )
                } else {
                    (
                        Notice::Equivocation { device_id, number },
                        NewKeysReason::Equivocation,
                    )
                };
                if let Some(object) = theirs {
                    out.push(Action::StoreProof {
                        sync_id: self.sync_id,
                        device_id,
                        number,
                        object: object.clone(),
                    });
                }
                self.notice(notice);
                // Under an id of keys already replaced, new keys were made: nothing more to ask.
                if self.own_ids.contains(&device_id) {
                    self.needs_new_keys(reason);
                }
                // `NewKeysNeeded` goes before the chain goes back: a caller that stored the
                // lowered chain has stored that nothing is sealed under the id any more.
                out.append(&mut self.queued);
                self.drop_own_batches(device_id, number, out);
            }
            Verdict::RelayFault => {
                let later = now.saturating_add(RETRY_LATER);
                self.blocked.insert(device_id, later);
                self.notice(Notice::RelayFault { device_id, number });
                self.set_error("relayFault", None, Some(later));
            }
        }
    }

    /// Own batches from `number` on under `device_id` that the relay will never take: it holds
    /// another batch at `number` (`batchConflict`, `equivocation`), and the later ones chain on
    /// this device's. They leave the batches to send, and the id's chain goes back to the last
    /// batch the relay holds, so that cut-offs name it ([`Action::OwnBatchesDropped`]). Nothing
    /// is sealed under the id again: new keys are asked for, or were made.
    fn drop_own_batches(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        let previous = self
            .unacked
            .iter()
            .find(|b| b.device_id == device_id && b.number == number)
            .and_then(OwnBatch::previous);
        self.unacked
            .retain(|b| !(b.device_id == device_id && b.number >= number));
        self.blocked.remove(&device_id);
        let mut chain = self
            .chains
            .get(&device_id)
            .copied()
            .unwrap_or_else(|| OwnChain::new(device_id));
        if let Some(previous) = previous {
            chain.number = number - 1;
            chain.hash = previous;
            self.chains.insert(device_id, chain);
        }
        out.push(Action::OwnBatchesDropped {
            sync_id: self.sync_id,
            device_id,
            from: number,
            chain,
        });
    }

    /// Whether this device's list holds a cut-off for `device_id` below `number`.
    fn beyond_own_cutoff(&self, device_id: DeviceId, number: u64) -> bool {
        self.list
            .state()
            .cutoffs()
            .get(&device_id)
            .is_some_and(|cutoff| number > cutoff.number)
    }

    fn acknowledge(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        let before = self.unacked.len();
        self.unacked
            .retain(|b| !(b.device_id == device_id && b.number == number));
        if self.unacked.len() < before {
            self.reports.wanted = true;
            out.push(Action::Acknowledged {
                sync_id: self.sync_id,
                device_id,
                number,
            });
        }
    }
}
