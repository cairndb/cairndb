//! Sending the device's own transactions (`spec/sync.md` section 7.5): gathered by the batching
//! window, numbered and signed on the device id's chain, sealed under the current epoch, kept
//! as the same bytes until the relay acknowledges them, and sent in order.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cairndb_crypto::RandomSource;

use super::room_wait::LONGEST_WAIT;
use super::{DatabaseSync, Requested, Session};
use crate::SendError;
use crate::batch::{Header, OwnChain, Received, Waiting, open, span};
use crate::device_list::{DeviceId, Entry, Fingerprint, Hash, Kind};
use crate::error::Error;
use crate::protocol::codes::{ErrorCode, Handling};
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::message::{Body, DatabaseHeads, MAX_PUT_BATCHES, Outcome, Value};
use crate::protocol::options::MAX_RETRY_WAIT;
use crate::protocol::state::RelayFaults;
use crate::protocol::status::Notice;

/// The exchanges the relay's bytes after `conflict` wait for their epoch's grant before they
/// count as the relay's fault (7.5 step 1).
const CONFLICT_GRANT_EXCHANGES: u64 = 3;

/// How often the relay may show bytes that nobody can have made in place of an own batch, before
/// this device gives the batch's number up (7.5 step 1).
const FAULTS: u64 = 3;

/// How many numbers this device gives up within [`GIVE_UP_TIME`], in milliseconds. A relay alone
/// can show such bytes, and each time costs new keys.
const GIVE_UPS: usize = 3;
const GIVE_UP_TIME: u64 = 24 * 60 * 60 * 1000;
/// How often the relay is asked again about a number that cannot be given up yet.
const GIVE_UP_WAIT: u64 = 60 * 60 * 1000;

/// How often a fetch of own batches that the relay shows may fail before a removal of its device
/// does not wait for it any more.
const LOOKS: u64 = 3;

/// Own batches of one id that the relay's heads show, and that no answer came for: they are
/// fetched, and the own bytes of each say that it is stored (7.5, "A lost answer").
#[derive(Debug, Default)]
pub(super) struct Look {
    /// The last number the relay shows.
    last: u64,
    /// Whether they are to be fetched.
    due: bool,
    /// How often the fetch was refused or cut off.
    failed: u64,
}

/// What the relay's bytes under an own batch's number are (7.5).
enum Verdict {
    Stored,
    Conflict,
    Equivocation,
    RelayFault,
    /// They need a key this device lacks: entries and grants are fetched, and they are judged
    /// again at the next exchange.
    Waits,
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
    /// The batch before it under the same id, when known: its hash (zeros for batch 1) and
    /// its last write number (0 for batch 1).
    previous: Option<(Hash, u64)>,
    /// Whether the relay may hold it, or another device: it was sent, and no answer to that said
    /// that the relay did not take it.
    may_be_there: bool,
    /// Whether it was ever sent, whatever the relay answered. The file does not keep that, so one
    /// read from it counts as sent.
    was_sent: bool,
    /// While it is on its way: what `may_be_there` was before.
    asked: Option<bool>,
}

impl OwnBatch {
    pub(super) fn new(
        device_id: DeviceId,
        number: u64,
        object: Vec<u8>,
        transactions: usize,
        hash: Option<Hash>,
        previous: Option<(Hash, u64)>,
    ) -> Self {
        Self {
            device_id,
            number,
            object,
            transactions,
            hash,
            previous,
            may_be_there: false,
            was_sent: false,
            asked: None,
        }
    }

    /// As kept: `sent` says whether the relay may hold it.
    pub(super) fn kept(self, sent: bool) -> Self {
        Self {
            may_be_there: sent,
            was_sent: true,
            ..self
        }
    }

    pub(super) fn previous(&self) -> Option<Hash> {
        self.previous.map(|(hash, _)| hash)
    }

    /// The batch before it: its hash and last write number, when known.
    pub(super) fn before(&self) -> Option<(Hash, u64)> {
        self.previous
    }

    pub(super) fn number(&self) -> u64 {
        self.number
    }

    pub(super) fn device_id(&self) -> DeviceId {
        self.device_id
    }

    #[cfg(test)]
    pub(super) fn object(&self) -> &[u8] {
        &self.object
    }

    #[cfg(test)]
    pub(super) fn set_refused(&mut self) {
        self.may_be_there = false;
    }
}

impl DatabaseSync {
    /// The device made `transactions` (their canonical encodings, the core's own entries, in
    /// order) at `now`: they wait for the batching window, and until they can be sent.
    pub(crate) fn own_transactions(&mut self, transactions: Vec<Vec<u8>>, now: u64) {
        for transaction in transactions {
            // Read from the core's log, so the core holds it. Nothing else may tell so: a device
            // that receives nothing gets no `Applied`, and no frontier could name its batches.
            if let Some(span) = span(&transaction) {
                let held = self.core_vector.entry(span.device_id).or_insert(0);
                *held = (*held).max(span.last);
            }
            self.gatherer.add(transaction, now);
        }
    }

    /// The app ended the batching window (`flushSync`): what waits goes as soon as it can.
    pub(crate) fn flush_window(&mut self) {
        self.gatherer.flush();
    }

    /// Whether own transactions may be sealed now. Only when the batch can be sent: logged in,
    /// the list's news fetched, under a current epoch, with every batch sealed before
    /// acknowledged. Until then they wait together, since each batch costs its signature for
    /// good (7.5, "Batching").
    ///
    /// Nothing is sealed under a key that a device about to be removed holds. A removed device
    /// seals nothing more; one that needs new keys seals nothing under its id,
    /// and one changing its keys seals under the new id once the relay holds the entry that adds
    /// it (7.9).
    pub(super) fn may_seal(&self) -> bool {
        self.may_seal_anything() && self.own_batches_acknowledged() && !self.waits_for_lost()
    }

    /// Whether a batch may be sealed now, a new one or one that the relay lost.
    pub(super) fn may_seal_anything(&self) -> bool {
        self.session == Session::Open
            && self.list_fetched
            && !self.lifecycle.is_identity_session()
            && !self.list.state().removed().contains(&self.fingerprint)
            && self.lifecycle.is_settled()
            && !self.lifecycle.is_new_keys_needed()
            && !self.lifecycle.is_epoch_refused()
            && !self.own_epoch_unstored()
            && !self.is_new_epoch_pending()
            && !self.lifecycle.rotation_outdated
            && self.keys.current(&self.list).is_some()
    }

    /// Whether the current epoch was started by an entry of this device that the relay has not
    /// stored yet: nothing is sealed under its key before, since the relay may refuse it, and
    /// then the key must not have been used (7.9).
    fn own_epoch_unstored(&self) -> bool {
        let Some(epoch) = self.list.state().epoch() else {
            return false;
        };
        self.outbox_entries
            .iter()
            .any(|bytes| Entry::decode(bytes).is_ok_and(|entry| entry.hash() == epoch.entry))
    }

    /// Seals the own transactions whose window has ended at `now`, if they can be sent
    /// ([`DatabaseSync::may_seal`]), under the current epoch's key. Nothing
    /// is sealed while the list has no current epoch (it needs a rotation, 6.5) or this device
    /// lacks its key: the groups wait. A group that cannot be signed (not under one of this
    /// device's ids, or not continuing its chain) is not dropped (12.1): it and the later
    /// groups of its device id stay, in order, with the error in the status.
    pub(crate) fn seal<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if !self.may_seal() {
            return Ok(());
        }
        // Its own removal waits for what this device wrote (7.7).
        if self.is_leaving() {
            self.gatherer.flush();
        }
        let most = usize::try_from(self.transfers.put.bytes()).unwrap_or(usize::MAX);
        let ready = self.gatherer.take(now, most);
        self.unsealed.extend(ready);
        let mut kept: VecDeque<Vec<Vec<u8>>> = VecDeque::new();
        let mut stuck: BTreeSet<Option<DeviceId>> = BTreeSet::new();
        let mut sealed = false;
        let packing = self.options.packing();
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
            let (batch, next) = match chain.sign_next(
                self.sync_id,
                transactions.clone(),
                packing,
                &self.device,
                random,
            ) {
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
            sealed = true;
            self.chains.insert(device_id, next);
            self.snapshots
                .own
                .insert((device_id, next.number), (next.hash, next.last_write));
            self.snapshot_sizes(device_id, next.number, count, object.len());
            self.fetched.insert(device_id, next.number);
            self.processed.insert(device_id, next.number);
            out.push(Action::RecordOwnBatch {
                sync_id: self.sync_id,
                chain: next,
                object: object.clone(),
                transactions: count,
                sent: false,
            });
            self.unacked.push_back(OwnBatch::new(
                device_id,
                next.number,
                object,
                count,
                Some(next.hash),
                Some((chain.hash, chain.last_write)),
            ));
        };
        // The groups kept go back first, in their order, before those not tried.
        while let Some(group) = kept.pop_back() {
            self.unsealed.push_front(group);
        }
        if sealed && self.gatherer.waiting() == 0 && self.unsealed.is_empty() {
            self.claim_held(now);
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

    /// Whether every own transaction is sealed, and the relay has acknowledged every own batch
    /// ([`Self::own_batches_acknowledged`]). A report says so of what came before it (8.1): a transaction
    /// sealed after it must have seen all it names.
    pub(super) fn own_batches_settled(&self) -> bool {
        !self.has_unsealed() && self.own_batches_acknowledged()
    }

    /// Whether own transactions wait to be sealed.
    pub(super) fn has_unsealed(&self) -> bool {
        self.gatherer.waiting() > 0 || !self.unsealed.iter().all(Vec::is_empty)
    }

    /// Whether the relay has acknowledged every own batch, those under the ids of replaced keys
    /// too: if the relay refuses one of these for good, its writes move to another id, and a
    /// write sealed meanwhile that saw them would wait on every device for good (7.9). An
    /// earlier id that the relay's own word stops, against what this device knows, holds nothing
    /// back.
    fn own_batches_acknowledged(&self) -> bool {
        self.unacked.iter().all(|batch| {
            let id = &batch.device_id;
            !self.own_ids.contains(id)
                && self.holds_nothing_back.contains(id)
                && self.is_not_sent_again(id)
        })
    }

    /// Whether no batch of `id` is sent again in this session, for another reason than a
    /// conflict still being judged.
    fn is_not_sent_again(&self, id: &DeviceId) -> bool {
        self.blocked.get(id) == Some(&u64::MAX)
            && !self
                .conflicts
                .iter()
                .chain(self.conflict_waits.keys())
                .any(|(judged, _)| judged == id)
    }

    /// Whether the relay shows an own batch of `id` that is fetched to see whether it is stored: a
    /// removal of its device waits for that, a few times at most.
    pub(super) fn is_looked_for(&self, id: &DeviceId) -> bool {
        self.look_due(id).is_some()
    }

    /// Whether own batches of `id` are on their way to the relay: a removal of its device waits
    /// for them (7.7). Not for those the relay had no room for: a thief with the device's keys can
    /// have filled it, and what the removal's cut-off leaves out so moves under a new id
    /// ([`DatabaseSync::settle_unreachable`]).
    pub(super) fn has_batches_to_send(&self, id: &DeviceId) -> bool {
        self.unacked.iter().any(|batch| batch.device_id == *id)
            && !self.is_not_sent_again(id)
            && !self.refused_batches.contains(id)
    }

    /// Own transactions not yet acknowledged: waiting in the window, waiting to be sealed, or
    /// sealed and not acknowledged.
    pub(super) fn pending_up(&self) -> usize {
        self.gatherer.waiting()
            + self.unsealed.iter().map(Vec::len).sum::<usize>()
            + self.unacked.iter().map(|b| b.transactions).sum::<usize>()
    }

    /// A `putBatches` with the own batches not acknowledged, each device id in increasing
    /// number, up to 256 and 4 MiB, or less on a slow link; at least one, and only one after the
    /// relay had no room.
    pub(super) fn put_request(&self) -> Option<(Body, Requested)> {
        let most = usize::try_from(self.transfers.put.bytes()).unwrap_or(usize::MAX);
        let most_batches = if self.refused_batches.asks_for_room() {
            1
        } else {
            MAX_PUT_BATCHES
        };
        let mut size = 0;
        let mut sent = Vec::new();
        let mut batches = Vec::new();
        for batch in &self.unacked {
            // One above a cut-off counts nowhere (`settle_unreachable`).
            // One that follows a batch the relay lost is refused without it.
            if self.blocked.contains_key(&batch.device_id)
                || self.refused_batches.holds_back(&batch.device_id)
                || self.is_lost_own_id(&batch.device_id)
                || self.beyond_own_cutoff(batch.device_id, batch.number)
            {
                continue;
            }
            if !batches.is_empty()
                && (batches.len() == most_batches || size + batch.object.len() > most)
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

    /// The batches `sent` go to the relay now, and the caller keeps that before they do: from
    /// here on it may hold them, whatever becomes of the answer. Those recorded in this step,
    /// in `out`, are recorded as sent.
    pub(crate) fn batches_go(&mut self, sent: &[(DeviceId, u64)], out: &mut Vec<Action>) {
        let mut kept = Vec::new();
        for batch in &mut self.unacked {
            let slot = (batch.device_id, batch.number);
            if !sent.contains(&slot) {
                continue;
            }
            batch.asked = Some(batch.may_be_there);
            batch.was_sent = true;
            if !std::mem::replace(&mut batch.may_be_there, true) {
                kept.push(slot);
            }
        }
        for action in out.iter_mut() {
            if let Action::RecordOwnBatch {
                sync_id,
                chain,
                sent,
                ..
            } = action
                && *sync_id == self.sync_id
                && let Some(at) = kept
                    .iter()
                    .position(|slot| *slot == (chain.device_id, chain.number))
            {
                *sent = true;
                kept.swap_remove(at);
            }
        }
        self.keep_sent(kept, true, out);
    }

    fn keep_sent(&self, batches: Vec<(DeviceId, u64)>, sent: bool, out: &mut Vec<Action>) {
        if !batches.is_empty() {
            out.push(Action::OwnBatchesSent {
                sync_id: self.sync_id,
                batches,
                sent,
            });
        }
    }

    /// The relay's `heads` may show batches that this device sent and got no answer for. Under an
    /// earlier id, or while this device leaves, a cut-off that names the last batch known to be
    /// stored would leave them out: they are fetched, from the first that waits. Not if that one
    /// was never sent or refused each time, since then the bytes there are not this device's,
    /// nor while the relay's answer stops the id, which decides.
    pub(super) fn look_for_own_batches(&mut self, heads: &DatabaseHeads) {
        let leaves = self.is_leaving();
        let mut seen = BTreeSet::new();
        for batch in &self.unacked {
            let id = batch.device_id;
            let there = heads.batch_heads.get(&id).copied().unwrap_or(0);
            // The first of each id: they wait in the order of their numbers.
            if !seen.insert(id)
                || !batch.may_be_there
                || batch.asked.is_some()
                || batch.number > there
                || self.blocked.contains_key(&id)
                || self.refused_batches.holds_back(&id)
                || self.own_ids.contains(&id) && !leaves
                || self.beyond_own_cutoff(id, batch.number)
            {
                continue;
            }
            let look = self.looks.entry(id).or_default();
            look.due = look.failed < LOOKS;
            look.last = there;
        }
    }

    /// The first number of the own batches of `id` to fetch, if any are to be ([`Look`]).
    fn look_due(&self, id: &DeviceId) -> Option<u64> {
        let look = self.looks.get(id).filter(|look| look.due)?;
        let first = self.own_from(*id, 0).into_iter().min()?;
        let is_judged = self.conflicts.contains(&(*id, first));
        (first <= look.last && !is_judged).then_some(first)
    }

    /// The first own batch to fetch, by [`Look`].
    pub(super) fn next_look(&self) -> Option<(DeviceId, u64)> {
        let mut ids = self.looks.keys();
        ids.find_map(|id| Some((*id, self.look_due(id)?)))
    }

    /// The fetch of own batches of `id` was refused, or its answer did not come.
    pub(super) fn look_failed(&mut self, id: &DeviceId) {
        if let Some(look) = self.looks.get_mut(id) {
            look.failed = look.failed.saturating_add(1);
            look.due &= look.failed < LOOKS;
        }
    }

    /// The relay's `batches` from own batch `number` of `id` on, which its heads showed. Those that
    /// are this device's own are stored, up to the first that is missing or another's: the relay
    /// can hold a later one though it refused that one. From there on the batches are sent
    /// again, and the answer to that decides. If the reply had no room for all (`more`), the rest
    /// is asked for.
    fn on_look(
        &mut self,
        id: DeviceId,
        number: u64,
        batches: &[Vec<u8>],
        more: bool,
        out: &mut Vec<Action>,
    ) {
        let mut theirs = BTreeMap::new();
        for object in batches {
            if let Ok(header) = Header::read(object)
                && header.sync_id == self.sync_id
                && header.device_id == id
            {
                theirs.entry(header.number).or_insert(object);
            }
        }
        let own = self.unacked.iter();
        let own = own.filter(|batch| batch.device_id == id && batch.number >= number);
        let stored: Vec<u64> = own
            .take_while(|own| theirs.get(&own.number).is_some_and(|b| self.is_own(own, b)))
            .map(OwnBatch::number)
            .collect();
        let last = theirs.keys().next_back().copied();
        let goes_on = more && !stored.is_empty() && stored.last().copied() == last;
        if !goes_on {
            self.looks.remove(&id);
        }
        for number in stored {
            self.acknowledge_stored(id, number, out);
        }
    }

    /// Whether `object`, from the relay, is the signed batch `own`, sealed again or not.
    fn is_own(&self, own: &OwnBatch, object: &[u8]) -> bool {
        own.object == object
            || matches!(open(object, &self.keys, &self.list),
                Ok(Received::Ready(opened)) if Some(opened.hash) == own.hash)
    }

    /// The connection closed, or the relay refused the request as a whole: no answer to a batch on
    /// its way comes any more. The relay may have it.
    pub(super) fn batches_lost(&mut self) {
        for batch in &mut self.unacked {
            batch.asked = None;
        }
    }

    /// A new session: the relay may take now what it refused in the last one, but for a number
    /// whose `conflict` is still judged.
    pub(super) fn batches_go_again(&mut self) {
        let judged: BTreeSet<DeviceId> = self
            .conflicts
            .iter()
            .chain(self.conflict_waits.keys())
            .map(|(id, _)| *id)
            .collect();
        self.blocked
            .retain(|id, until| *until < u64::MAX || judged.contains(id));
        self.holds_nothing_back.clear();
    }

    /// Notes which batches the relay's answer says it did not take: those were not sent, as far
    /// as this device knows, unless an earlier time had no answer.
    fn note_refused(
        &mut self,
        sent: &[(DeviceId, u64)],
        results: &[Outcome],
        out: &mut Vec<Action>,
    ) {
        let refused: BTreeSet<(DeviceId, u64)> = sent
            .iter()
            .zip(results)
            .filter(|((_, number), outcome)| match outcome.value {
                _ if outcome.code == 0 => false,
                Value::Uint(expected) if outcome.code == ErrorCode::Gap.code() => {
                    *number >= expected
                }
                _ => true,
            })
            .map(|(slot, _)| *slot)
            .collect();
        let mut kept = Vec::new();
        for batch in &mut self.unacked {
            let slot = (batch.device_id, batch.number);
            if let Some(before) = batch.asked.take()
                && refused.contains(&slot)
                && !before
            {
                batch.may_be_there = false;
                kept.push(slot);
            }
        }
        self.keep_sent(kept, false, out);
    }

    /// The relay's `results` for a `putBatches` (7.5, "Results").
    ///
    /// - stored: the batch is acknowledged.
    /// - `gap`: the relay holds the numbers below the one it expects; those of this request
    ///   are acknowledged, and the one it expects goes again.
    /// - `beyondCutoff`: when this device's own list holds the cut-off,
    ///   [`DatabaseSync::settle_unreachable`] decides.
    /// - `conflict`: the device id's batches wait and go again later. Whether the relay's bytes
    ///   are another holder's or the relay's fault is left to the check of 7.5, so nothing is
    ///   reported to the app as a conflict on the relay's word.
    /// - `unknownEpoch`, `unknownDevice`, and retry codes: every batch waits and goes again
    ///   later.
    /// - `quotaExceeded`: the device id's batches go again later, and later each time
    ///   ([`RoomWait`](super::room_wait::RoomWait)).
    /// - anything else: the device id's batches are not sent again in this session.
    pub(crate) fn on_put_results(
        &mut self,
        sent: &[(DeviceId, u64)],
        results: &[Outcome],
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let later = now.saturating_add(self.options.retry_later);
        self.note_refused(sent, results, out);
        if sent
            .iter()
            .zip(results)
            .any(|(_, outcome)| outcome.code == 0)
        {
            self.refused_batches.room_found();
        }
        for (&(device_id, number), outcome) in sent.iter().zip(results) {
            if outcome.code == 0 {
                // The relay sends its new heads to the other devices only, and a snapshot's
                // frontier names no batch beyond the heads known here (8.4).
                if let Some(relay) = &mut self.relay {
                    let head = relay.batch_heads.entry(device_id).or_insert(0);
                    *head = (*head).max(number);
                }
                self.acknowledge_stored(device_id, number, out);
                continue;
            }
            let code = ErrorCode::from_code(outcome.code).unwrap_or(ErrorCode::Internal);
            match (code, &outcome.value) {
                (ErrorCode::Gap, &Value::Uint(expected)) => {
                    // Only batches of this request count: the relay's word moves nothing else. One
                    // that it refused beside these, for another reason than its number, is not
                    // known to be stored.
                    // Nor is one that no snapshot shows: the relay deletes only what one covers,
                    // and another copy may have sent others at those numbers (7.9).
                    let mut unproven = false;
                    for (&(id, below), outcome) in sent.iter().zip(results) {
                        let is_gap = outcome.code == ErrorCode::Gap.code();
                        if id == device_id && below < expected && is_gap {
                            if self.is_shown_by_a_snapshot(id, below) {
                                self.acknowledge(id, below, out);
                            } else {
                                unproven = true;
                            }
                        }
                    }
                    if unproven {
                        self.on_unproven(device_id, number, now);
                        continue;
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
                        self.holds_nothing_back.insert(device_id);
                        // Told apart in the status when the relay's heads show the loss too.
                        if !self.relay_lost_batches_of(&device_id) {
                            self.set_error(code.name(), Some(code), None);
                        }
                    }
                }
                (ErrorCode::BeyondCutoff, _) if self.beyond_own_cutoff(device_id, number) => {
                    // Dropped: the caller need not keep its bytes either.
                    if self.own_ids.contains(&device_id) || !self.is_current_device() {
                        self.acknowledge(device_id, number, out);
                    }
                    self.set_error(code.name(), Some(code), None);
                }
                (ErrorCode::UnknownEpoch | ErrorCode::UnknownDevice, _) => {
                    // The relay lacks an entry: those this device holds and the relay's heads
                    // do not cover go first, and the batches again later.
                    self.put_after = later.max(self.entries_go_again(now, out));
                    self.set_error(code.name(), Some(code), Some(self.put_after));
                    break;
                }
                (_, value) if code.handling() == Handling::Retry => {
                    let wait = match value {
                        Value::Uint(wait) => (*wait).clamp(1, MAX_RETRY_WAIT),
                        _ => self.options.retry_later,
                    };
                    self.put_after = now.saturating_add(wait);
                    self.set_error(code.name(), Some(code), Some(self.put_after));
                    break;
                }
                // The relay's bytes are fetched and judged before anything is reported. The lowest
                // number decides, as the later batches follow it: judged side by side, each fault
                // would start the count of the other again, and neither would be given up.
                (ErrorCode::Conflict, _) => {
                    self.blocked.insert(device_id, u64::MAX);
                    let mut lower = self.conflicts.range((device_id, 0)..(device_id, number));
                    if lower.next().is_none() {
                        self.conflicts.insert((device_id, number));
                    }
                    self.set_error(code.name(), Some(code), None);
                }
                // A `beyondCutoff` the device's own list does not bear out: tried again later. An
                // earlier id holds what is written now back only for a few tries (7.5).
                (ErrorCode::BeyondCutoff, _) => {
                    let times = self.beyond_unborne.entry(device_id).or_default();
                    *times = times.saturating_add(1);
                    let gives_up = *times >= FAULTS && !self.own_ids.contains(&device_id);
                    let until = if gives_up { u64::MAX } else { later };
                    self.blocked.insert(device_id, until);
                    if gives_up {
                        self.holds_nothing_back.insert(device_id);
                    }
                    self.set_error(code.name(), Some(code), (!gives_up).then_some(later));
                }
                (ErrorCode::QuotaExceeded, _) => self.batch_has_no_room(device_id, now),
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
            max_bytes: self.transfers.fetch.bytes(),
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
    /// relay's bytes are kept as proof, and the device asks for new keys (7.9). After
    /// `batchConflict` it gives the number up.
    pub(crate) fn on_conflict_batches(
        &mut self,
        device_id: DeviceId,
        number: u64,
        batches: &[Vec<u8>],
        more: bool,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let is_judged = self.conflicts.contains(&(device_id, number));
        if self.looks.contains_key(&device_id) && !is_judged {
            return self.on_look(device_id, number, batches, more, out);
        }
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
        let waited = self
            .conflict_waits
            .get(&(device_id, number))
            .copied()
            .unwrap_or(0);
        let verdict = theirs.map_or(Verdict::RelayFault, |object| {
            if *object == own_object {
                return Verdict::Stored;
            }
            match open(object, &self.keys, &self.list) {
                Ok(Received::Ready(opened)) if Some(opened.hash) == own_hash => Verdict::Stored,
                Ok(Received::Ready(_)) => Verdict::Equivocation,
                Err(Error::BadSignature) => Verdict::Conflict,
                // No key of the epoch the header names: an entry that starts it may come, then
                // its grant, for three exchanges (7.5 step 1). Bytes naming an epoch no entry
                // starts once entries were fetched are the relay's fault.
                Ok(Received::Waiting(Waiting::Key { epoch })) => {
                    let started = !self.list.opening_key_checks(epoch).is_empty();
                    if waited < CONFLICT_GRANT_EXCHANGES && (started || waited == 0) {
                        Verdict::Waits
                    } else {
                        Verdict::RelayFault
                    }
                }
                _ => Verdict::RelayFault,
            }
        });
        if !matches!(verdict, Verdict::Waits) {
            self.conflict_waits.remove(&(device_id, number));
        }
        match verdict {
            Verdict::Waits => {
                self.conflict_waits.insert((device_id, number), waited);
                self.entries_due = true;
                self.grants_due = true;
            }
            Verdict::Stored => {
                self.blocked.remove(&device_id);
                self.acknowledge_stored(device_id, number, out);
                self.error = None;
            }
            Verdict::Conflict | Verdict::Equivocation => {
                if let Some(object) = theirs {
                    out.push(Action::StoreProof {
                        sync_id: self.sync_id,
                        device_id,
                        number,
                        object: object.clone(),
                    });
                }
                if matches!(verdict, Verdict::Conflict) {
                    self.notice(Notice::BatchConflict { device_id, number });
                    let faults = RelayFaults {
                        number,
                        times: FAULTS,
                    };
                    self.keep_faults(device_id, faults, out);
                    self.give_up(device_id, number, out);
                    return;
                }
                self.on_copys_batch(device_id, number, out);
            }
            Verdict::RelayFault => self.on_relay_fault(device_id, number, now, out),
        }
    }

    /// The relay has another batch, signed with this device's own keys, at own batch `number` of
    /// `device_id`, which it refused: another copy of the machine sent it (7.9).
    ///
    /// A relay that lost nothing never stored this device's batch, so its writes move. One known to
    /// have lost batches of the id may have had it, and given it to another device: then what waits
    /// is decided about as behind a lost batch. A loss that the other copy made good before this
    /// device came back shows in nothing here (7.5, "Another batch there").
    fn on_copys_batch(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        self.notice(Notice::Equivocation { device_id, number });
        // Also under an id of keys already replaced: what is dropped moves only with a change of
        // keys.
        self.needs_newer_keys(NewKeysReason::Equivocation);
        // `NewKeysNeeded` goes before the chain goes back: a caller that stored the lowered chain
        // has stored that nothing is sealed under the id any more.
        out.append(&mut self.queued);
        let from = if self.relay_lost_batches_of(&device_id) {
            self.losses.slot_taken(device_id, number);
            let waiting = self.own_from(device_id, 0);
            self.move_or_leave_out(device_id, waiting, NewKeysReason::Equivocation, out);
            self.last_stored(&device_id).saturating_add(1)
        } else {
            self.drop_own_batches(device_id, number, out);
            number
        };
        // The heads known here may be from before it.
        if let Some(relay) = &mut self.relay {
            let head = relay.batch_heads.entry(device_id).or_insert(0);
            *head = (*head).max(number);
        }
        self.compare_from(device_id, from);
    }

    /// The relay showed bytes that nobody can have made at own batch `number` of `device_id`: it
    /// is asked again later, or the number is given up.
    fn on_relay_fault(
        &mut self,
        device_id: DeviceId,
        number: u64,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        self.notice(Notice::RelayFault { device_id, number });
        let may_give_up = self.is_current_device() && self.may_give_up_again(now);
        let times = self.count_fault(device_id, number, may_give_up, out);
        if times >= FAULTS {
            self.give_up(device_id, number, out);
            self.count_forced_change(now, out);
            self.set_error("relayFault", None, None);
            return;
        }
        let waits = times >= FAULTS - 1 && !may_give_up;
        let wait = if waits {
            GIVE_UP_WAIT
        } else {
            self.options.retry_later
        };
        let later = now.saturating_add(wait);
        self.blocked.insert(device_id, later);
        self.set_error("relayFault", None, Some(later));
    }

    /// Counts a change of keys that others could cause, as a number given up.
    pub(super) fn count_forced_change(&mut self, now: u64, out: &mut Vec<Action>) {
        self.gave_up_at.push(now);
        out.push(Action::GaveUpAt {
            sync_id: self.sync_id,
            times: self.gave_up_at.clone(),
        });
    }

    /// The own batches of each id that waited for a snapshot which shows them go again.
    pub(super) fn send_proven(&mut self) {
        let shown = |id: &DeviceId| {
            let first = self.own_from(*id, 0).first().copied();
            first.is_some_and(|number| self.is_shown_by_a_snapshot(*id, number))
        };
        let ids: Vec<DeviceId> = self.unproven.keys().copied().filter(shown).collect();
        for id in ids {
            self.blocked.remove(&id);
        }
    }

    /// The relay says that it had own batch `number` of `device_id` and deleted it, and no snapshot
    /// known here shows it: the batch waits, and the current snapshot is judged. After
    /// [`FAULTS`] times the app is told.
    fn on_unproven(&mut self, device_id: DeviceId, number: u64, now: u64) {
        if self.own_from(device_id, 0).first() != Some(&number) {
            return;
        }
        let later = now.saturating_add(self.options.retry_later);
        self.blocked.insert(device_id, later);
        let times = self.unproven.entry(device_id).or_insert(0);
        *times = times.saturating_add(1);
        if *times >= FAULTS {
            self.notice(Notice::RelayFault { device_id, number });
            self.set_error("relayFault", None, Some(later));
        } else {
            self.set_error(ErrorCode::Gap.name(), Some(ErrorCode::Gap), Some(later));
        }
        self.heads_due = true;
        match self.relay.as_ref().and_then(|relay| relay.snapshot) {
            Some(id) => self.judge_own_in(id),
            // Its header is served all the same: the last one, whose signer was removed.
            None => self.fetch_last_header(),
        }
    }

    /// The hash of own batch `number` of `device_id`, while it is known.
    pub(super) fn own_hash(&self, device_id: DeviceId, number: u64) -> Option<Hash> {
        let own = self.unacked.iter();
        let mut own = own.filter(|b| b.device_id == device_id && b.number == number);
        let kept = self.snapshots.own.get(&(device_id, number));
        let chain = self.chains.get(&device_id);
        own.find_map(|b| b.hash)
            .or(kept.map(|(hash, _)| *hash))
            .or(chain.filter(|c| c.number == number).map(|c| c.hash))
    }

    /// Whether a snapshot names an own batch of `device_id` at `number` or after it, with the hash
    /// this device signed: whoever signed the snapshot held it, and all before it.
    pub(super) fn is_shown_by_a_snapshot(&self, device_id: DeviceId, number: u64) -> bool {
        self.known_frontiers().any(|frontier| {
            let named = frontier.get(&device_id).filter(|(n, _)| *n >= number);
            named.is_some_and(|(n, hash)| self.own_hash(device_id, *n) == Some(*hash))
        })
    }

    /// Whether another number may be given up now: [`GIVE_UPS`] within [`GIVE_UP_TIME`]. A time
    /// ahead of the clock, which was put back, does not count.
    pub(super) fn may_give_up_again(&mut self, now: u64) -> bool {
        self.gave_up_at
            .retain(|at| *at <= now && now - *at < GIVE_UP_TIME);
        self.gave_up_at.len() < GIVE_UPS
    }

    /// Notes that the relay showed bytes that are no batch at `number` of `device_id`. How often
    /// it did, also before a restart; the last time, which gives the number up, only counts with
    /// `may_give_up`.
    fn count_fault(
        &mut self,
        device_id: DeviceId,
        number: u64,
        may_give_up: bool,
        out: &mut Vec<Action>,
    ) -> u64 {
        let most = if may_give_up { FAULTS } else { FAULTS - 1 };
        let before = self.relay_faults.get(&device_id);
        let before = before.filter(|faults| faults.number == number);
        let faults = RelayFaults {
            number,
            times: before.map_or(1, |faults| faults.times.saturating_add(1).min(most)),
        };
        self.keep_faults(device_id, faults, out);
        faults.times
    }

    fn keep_faults(&mut self, device_id: DeviceId, faults: RelayFaults, out: &mut Vec<Action>) {
        self.relay_faults.insert(device_id, faults);
        out.push(Action::RelayFaults {
            sync_id: self.sync_id,
            device_id,
            faults: Some(faults),
        });
    }

    /// The first number of `id` that this device gave up: the batch it sealed there never counts,
    /// though the relay shows it later. What was in it moved under a new id.
    pub(super) fn given_up(&self, id: &DeviceId) -> Option<u64> {
        self.stopped_at(id)
            .filter(|_| !self.copied_ids.contains_key(id))
    }

    /// The first number of `id` that this device gave up, also where the writes were left to
    /// another copy of the files.
    pub(super) fn stopped_at(&self, id: &DeviceId) -> Option<u64> {
        let faults = self.relay_faults.get(id);
        let faults = faults.filter(|faults| faults.times >= FAULTS);
        faults.map(|faults| faults.number)
    }

    /// The relay holds bytes at `number` of `device_id` that this device did not sign, so it takes
    /// none of this device there: new keys are asked for, and the writes from there on move under
    /// their id (7.9). They must not count under the old id as well, if the relay did store this
    /// device's batch: before anything is sealed again, the old keys are removed with a cut-off
    /// below it ([`DatabaseSync::remove_given_up_keys`]). Where another copy of the files may hold
    /// the batch too, the writes are left to that copy, and the app is told: of the later ones the
    /// relay took as well, since they chain on that batch.
    fn give_up(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        // Those above a cut-off that no longer wait were told of before.
        let sealed = self.chains.get(&device_id).map_or(0, |chain| chain.number);
        let waiting = self.own_from(device_id, number);
        let batches = (number..=sealed)
            .filter(|n| !self.beyond_own_cutoff(device_id, *n) || waiting.contains(n))
            .count();
        // What only another copy can send reaches nobody either, as it would follow them. After a
        // cut-off it was told of before.
        let is_cut_off = self.list.state().cutoffs().contains_key(&device_id);
        let unsealed = !is_cut_off && self.copy_wrote_more(&device_id);
        let batches = batches + usize::from(unsealed);
        self.needs_newer_keys(NewKeysReason::BatchConflict);
        out.append(&mut self.queued);
        self.drop_own_batches(device_id, number, out);
        if self.copied_ids.contains_key(&device_id) {
            self.left_out_own(&device_id, batches, out);
        }
    }

    /// The ids of the own batches that wait for the relay.
    pub(super) fn waiting_own_ids(&self) -> BTreeSet<DeviceId> {
        self.unacked.iter().map(|batch| batch.device_id).collect()
    }

    /// The numbers from `number` on of the own batches of `device_id` that wait for the relay.
    pub(super) fn own_from(&self, device_id: DeviceId, number: u64) -> Vec<u64> {
        let own = self.unacked.iter().filter(|b| b.device_id == device_id);
        own.map(OwnBatch::number).filter(|n| *n >= number).collect()
    }

    /// The ids that this device wrote under with earlier keys, each with its cut-off's number.
    fn earlier_cutoffs(&self) -> BTreeMap<DeviceId, u64> {
        let cutoffs = self.list.state().cutoffs().iter();
        let earlier = cutoffs.filter(|(id, _)| {
            (self.chains.contains_key(*id) || self.copied_ids.contains_key(*id))
                && !self.own_ids.contains(*id)
        });
        earlier.map(|(id, cutoff)| (*id, cutoff.number)).collect()
    }

    /// The list changed: batches of this device's earlier keys that the relay has, and that a
    /// new cut-off of another device or the identity excludes, are told of. Those the relay may
    /// not have go to [`DatabaseSync::settle_unreachable`]. While an entry of this device is on
    /// its way, all this waits for the answer: the relay may refuse it.
    pub(super) fn own_after_list_change(&mut self, out: &mut Vec<Action>) {
        if self.is_current_device() && self.outbox_entries.is_empty() {
            let removed = self.removed_others();
            if !removed.is_subset(&self.gone) {
                self.give_up_again(out);
            }
            self.gone = removed;
            let now = self.earlier_cutoffs();
            let before = std::mem::replace(&mut self.own_cut, now.clone());
            let told = std::mem::take(&mut self.told_beyond);
            for (id, cutoff) in now {
                let sealed = self.chains.get(&id).map_or(0, |chain| chain.number);
                let counted = before.get(&id).map_or(sealed, |before| sealed.min(*before));
                let above = usize::try_from(counted.saturating_sub(cutoff)).unwrap_or(usize::MAX);
                let told = told
                    .range((id, 0)..=(id, u64::MAX))
                    .map(|(_, number)| *number);
                let elsewhere = self.own_from(id, 0).into_iter().chain(told);
                let elsewhere = elsewhere
                    .filter(|n| (cutoff.saturating_add(1)..=counted).contains(n))
                    .count();
                let last = sealed.max(self.last_held(id, u64::MAX).number);
                let unsealed =
                    !before.contains_key(&id) && cutoff <= last && self.has_unsealed_of_a_copy(&id);
                let left_out = above.saturating_sub(elsewhere) + usize::from(unsealed);
                self.left_out_own(&id, left_out, out);
            }
        }
        self.settle_unreachable(out);
    }

    /// The relay stored `entry`, a removal or a reset of this device's: what its cut-offs leave
    /// out, the change tells, and [`DatabaseSync::own_after_list_change`] does not. If it removes
    /// another device, that is over.
    pub(super) fn own_removal_stored(&mut self, entry: &Entry, out: &mut Vec<Action>) {
        let (Kind::RemoveDevice { cutoffs, .. } | Kind::Reset { cutoffs, .. }) = &entry.body().kind
        else {
            return;
        };
        for (id, last) in cutoffs {
            let told = self.own_cut.entry(*id).or_insert(last.number);
            *told = (*told).min(last.number);
        }
        let of_own = matches!(&entry.body().kind, Kind::RemoveDevice { device, .. }
            if self.is_own_key(device));
        if !of_own {
            self.give_up_again(out);
        }
    }

    /// The devices removed, but for this one's keys.
    fn removed_others(&self) -> BTreeSet<Fingerprint> {
        let removed = self.list.state().removed().iter();
        removed
            .filter(|device| !self.is_own_key(device))
            .copied()
            .collect()
    }

    /// Another device was removed, which may be the one that put junk under this device's
    /// numbers: what was given up before does not count any more, and a number that waits for that
    /// is asked for again at once.
    fn give_up_again(&mut self, out: &mut Vec<Action>) {
        if self.gave_up_at.is_empty() {
            return;
        }
        self.gave_up_at.clear();
        out.push(Action::GaveUpAt {
            sync_id: self.sync_id,
            times: Vec::new(),
        });
        let faults = &self.relay_faults;
        self.blocked
            .retain(|id, until| *until == u64::MAX || !faults.contains_key(id));
    }

    /// Whether the files hold writes under `id` that were in no batch when they were copied: only
    /// the other copy can send them (`spec/storage.md` section 4.5), and no batch received since
    /// has them. Not once a number of `id` was given up: the app was told of them then.
    pub(super) fn has_unsealed_of_a_copy(&self, id: &DeviceId) -> bool {
        self.stopped_at(id).is_none() && self.copy_wrote_more(id)
    }

    /// Whether the files hold writes under `id`, an id left to another copy, that are in no batch
    /// sealed or received here.
    fn copy_wrote_more(&self, id: &DeviceId) -> bool {
        self.copied_ids.contains_key(id) && self.has_writes_in_no_batch(id)
    }

    /// Whether the core holds writes under `id`, an own id, that are in no batch sealed or
    /// received here, and that no other device is known to hold.
    pub(super) fn has_writes_in_no_batch(&self, id: &DeviceId) -> bool {
        let sealed = self.chains.get(id).map_or(0, |chain| chain.last_write);
        // The highest, also while one before it is still to come: what the core holds up to its last
        // write came with it.
        let mut received = self.held.range((*id, 0)..=(*id, u64::MAX));
        let received = received.next_back().map_or(0, |(_, link)| link.last_write);
        let brought = self.brought.get(id).copied().unwrap_or(0);
        let held = self.core_vector.get(id).copied().unwrap_or(0);
        held > sealed.max(received).max(brought)
    }

    /// After a restart: only what the list says from now on is new. But while an entry of this
    /// device is on its way, a cut-off may have come that nothing was told of yet: then all are told
    /// of, some perhaps again.
    pub(super) fn resume_own_cutoffs(&mut self) {
        self.own_cut = if self.outbox_entries.is_empty() {
            self.earlier_cutoffs()
        } else {
            BTreeMap::new()
        };
        self.gone = self.removed_others();
    }

    /// Decides about the batches that this device sealed with earlier keys and that wait for the
    /// relay in vain: those above the keys' cut-off count nowhere under that id, and those that
    /// follow batches the relay lost are never taken, as the lost ones are made again under present
    /// keys only (7.5, "Made again").
    ///
    /// Not while an entry of this device is on its way, since the relay may refuse the cut-off,
    /// nor before the answer to batches on their way.
    pub(super) fn settle_unreachable(&mut self, out: &mut Vec<Action>) {
        if self.unacked.is_empty()
            || !self.is_current_device()
            || !self.reports.core_known
            || !self.outbox_entries.is_empty()
            || self.unacked.iter().any(|batch| batch.asked.is_some())
        {
            return;
        }
        for (device_id, cutoff) in self.earlier_cutoffs() {
            let beyond = self.own_from(device_id, cutoff.saturating_add(1));
            self.move_or_leave_out(device_id, beyond, NewKeysReason::IdNotOwned, out);
        }
        let is_known = self.session == Session::Open
            && self.lifecycle.is_settled()
            && !self.heads_due
            && !self.entries_due;
        let waiting = self.waiting_own_ids().into_iter().filter(|_| is_known);
        let lost =
            waiting.filter(|id| !self.own_ids.contains(id) && self.relay_lost_batches_of(id));
        for device_id in lost.collect::<Vec<_>>() {
            let after = self.own_from(device_id, 0);
            self.move_or_leave_out(device_id, after, NewKeysReason::IdNotOwned, out);
        }
    }

    /// The own batches `numbers` of `device_id` wait for the relay in vain. What it never took, by
    /// its own answer or since it was never sent, goes under a new id (7.9), and is dropped here.
    /// What it may have taken stays where it is, and the app is told: another device may hold it,
    /// and a later reset can raise a cut-off, so it could count twice. So does what another copy of
    /// the files may hold or send, and what the relay shows a batch for. What was written after it
    /// moves either way (`spec/storage.md` section 15.1).
    ///
    /// After `BatchConflict` the relay's answer proves nothing: a relay that works with another
    /// holder of the epoch's key can refuse a batch and give it to others all the same, and here no
    /// cut-off of the old keys guards against that. So every batch that was ever sent stays.
    pub(super) fn move_or_leave_out(
        &mut self,
        device_id: DeviceId,
        numbers: Vec<u64>,
        reason: NewKeysReason,
        out: &mut Vec<Action>,
    ) {
        if numbers.is_empty() {
            return;
        }
        let there = self.relay.as_ref().map(|relay| &relay.batch_heads);
        // Where the relay has others' batches, its head shows nothing about these.
        let shown = there
            .and_then(|heads| heads.get(&device_id))
            .copied()
            .filter(|_| !self.losses.is_slot_taken(&device_id));
        let is_copied = self.copied_ids.contains_key(&device_id);
        let trusts_answers = reason != NewKeysReason::BatchConflict;
        let own = self.unacked.iter().filter(|b| b.device_id == device_id);
        let sent = own
            .filter(|batch| batch.may_be_there || batch.was_sent && !trusts_answers)
            .map(|batch| batch.number);
        // The later ones chain on it.
        let stays = sent.chain(shown).max().unwrap_or(0);
        let (stay, move_): (Vec<u64>, Vec<u64>) =
            numbers.into_iter().partition(|n| is_copied || *n <= stays);
        if !stay.is_empty() {
            // Told first: an app that ends in between tells it again.
            self.left_out_own(&device_id, stay.len(), out);
        }
        // Before the others move: an app that ends in between must not move these too, as the file
        // does not say of a refused one that it was sent.
        for number in stay {
            self.acknowledge(device_id, number, out);
        }
        if let Some(&first) = move_.first() {
            self.needs_newer_keys(reason);
            out.append(&mut self.queued);
            self.drop_own_batches(device_id, first, out);
        }
        self.blocked.remove(&device_id);
    }

    /// The app learns that `batches` own ones of `device_id` reach nobody.
    pub(super) fn left_out_own(
        &mut self,
        device_id: &DeviceId,
        batches: usize,
        out: &mut Vec<Action>,
    ) {
        let mut known = self.list.state().known_device_ids().iter();
        let device = known.find(|(_, ids)| ids.contains(device_id));
        if let Some((&device, _)) = device
            && batches > 0
        {
            let batches = u64::try_from(batches).unwrap_or(u64::MAX);
            self.notice(Notice::BatchesLeftOut { device, batches });
            self.keep_notices(out);
        }
    }

    /// Own batches from `number` on under `device_id` that the relay will never take: it holds
    /// another batch at `number` (`batchConflict`, `equivocation`), and the later ones chain on
    /// this device's. They leave the batches to send, and the id's chain goes back to the last
    /// batch the relay holds, so that cut-offs name it ([`Action::OwnBatchesDropped`]). Nothing
    /// is sealed under the id again: new keys are asked for, or were made.
    pub(super) fn drop_own_batches(
        &mut self,
        device_id: DeviceId,
        number: u64,
        out: &mut Vec<Action>,
    ) {
        let previous = self
            .unacked
            .iter()
            .find(|b| b.device_id == device_id && b.number == number)
            .and_then(OwnBatch::before);
        let mut chain = self
            .chains
            .get(&device_id)
            .copied()
            .unwrap_or_else(|| OwnChain::new(device_id));
        if let Some((hash, last_write)) = previous {
            (chain.number, chain.hash, chain.last_write) = (number - 1, hash, last_write);
        }
        self.forget_own_batches(number, chain, out);
    }

    /// The own batches from `number` on leave the batches to send, and `chain` is their id's.
    fn forget_own_batches(&mut self, number: u64, chain: OwnChain, out: &mut Vec<Action>) {
        let device_id = chain.device_id;
        self.unacked
            .retain(|b| !(b.device_id == device_id && b.number >= number));
        self.blocked.remove(&device_id);
        self.refused_batches.forget(&device_id);
        // It may name batches dropped here, which no other device will ever hold.
        self.reports.claim = None;
        // The relay's batches at those numbers are the ones; this device's hashes are not.
        self.snapshots
            .own
            .retain(|(id, at), _| *id != device_id || *at < number);
        // The chain goes back whole: number, hash and last write, as the file keeps it after
        // the batches are forgotten, so a restart finds the same chain.
        self.chains.insert(device_id, chain);
        out.push(Action::OwnBatchesDropped {
            sync_id: self.sync_id,
            device_id,
            from: number,
            chain,
        });
    }

    /// How long the entries wait after the relay answered `unknownParent`: not at all the first
    /// time, then `retryLater`, then twice as long each time, up to an hour, until it stores an
    /// entry made here. So a relay that goes on saying so, or that says it lacks the whole
    /// list, does not get the list again without pause.
    pub(super) fn next_parents_wait(&mut self) -> u64 {
        let asked = self.parents_asked;
        self.parents_asked = asked.saturating_add(1);
        let Some(doublings) = asked.checked_sub(1) else {
            return 0;
        };
        let retry_later = self.options.retry_later;
        let factor = 1u64.checked_shl(doublings).unwrap_or(u64::MAX);
        let wait = retry_later.saturating_mul(factor);
        wait.min(LONGEST_WAIT.max(retry_later))
    }

    /// Whether this device's list holds a cut-off for `device_id` below `number`.
    pub(super) fn beyond_own_cutoff(&self, device_id: DeviceId, number: u64) -> bool {
        self.list
            .state()
            .cutoffs()
            .get(&device_id)
            .is_some_and(|cutoff| number > cutoff.number)
    }

    /// The relay says that it holds own batch `number` of `device_id`. Above the cut-off of
    /// earlier keys it counts nowhere all the same, and the app is told.
    fn acknowledge_stored(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        if self.beyond_own_cutoff(device_id, number)
            && !self.own_ids.contains(&device_id)
            && self.is_current_device()
            && self.own_from(device_id, number).contains(&number)
        {
            self.told_beyond.insert((device_id, number));
            self.left_out_own(&device_id, 1, out);
        }
        self.acknowledge(device_id, number, out);
    }

    fn acknowledge(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        let before = self.unacked.len();
        self.unacked
            .retain(|b| !(b.device_id == device_id && b.number == number));
        if self.unacked.len() < before {
            self.beyond_unborne.remove(&device_id);
            self.unproven.remove(&device_id);
            let faults = self.relay_faults.get(&device_id);
            if faults.is_some_and(|faults| faults.number == number) {
                self.relay_faults.remove(&device_id);
                out.push(Action::RelayFaults {
                    sync_id: self.sync_id,
                    device_id,
                    faults: None,
                });
            }
            self.reports.wanted = true;
            out.push(Action::Acknowledged {
                sync_id: self.sync_id,
                device_id,
                number,
            });
            self.stray_after_answers(&device_id);
        }
    }
}
