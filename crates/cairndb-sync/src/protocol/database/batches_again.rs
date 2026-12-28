//! Own batches that the relay had and lost (`spec/sync.md` section 7.5, "A relay that lost data"):
//! made again from the core's log, a small group at a time, and sent before anything new. Each
//! must have the hash it had, so that no second batch is ever signed under its number.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cairndb_crypto::RandomSource;

use super::room_wait::RoomWait;
use super::{DatabaseSync, Requested};
use crate::batch::{Header, OwnChain, Received, open};
use crate::device_list::{DeviceId, Hash};
use crate::protocol::codes::{ErrorCode, Handling};
use crate::protocol::events::{Action, LoggedBatch};
use crate::protocol::message::{Body, DatabaseHeads, MAX_PUT_BATCHES, Outcome, Value};
use crate::protocol::options::MAX_RETRY_WAIT;

/// What goes again. In memory only: after a restart the relay's heads show what it lacks.
#[derive(Debug, Default)]
pub(super) struct BatchesAgain {
    pass: Option<Pass>,
    /// The wait before the batches of an id go once more. It grows with each time, so a relay that
    /// loses them again and again does not get them without pause.
    waits: BTreeMap<DeviceId, RoomWait>,
    /// How far the relay took the batches of an id in the last pass. Going on from there after a
    /// lost connection sends nothing twice, and does not wait.
    reached: BTreeMap<DeviceId, u64>,
    /// The ids with a batch that cannot be made again, or for which the relay has another one.
    stopped: BTreeSet<DeviceId>,
}

/// The batches of one id on their way to the relay, from the first that it lacks.
#[derive(Debug)]
struct Pass {
    device_id: DeviceId,
    /// The end of the chain before the next batch to read. Its hash is known once one was read.
    before: OwnChain,
    /// The last number that the relay had.
    last: u64,
    is_reading: bool,
    /// Read, and still to be signed.
    read: VecDeque<LoggedBatch>,
    /// Signed and sealed, by number.
    ready: VecDeque<(u64, Hash, Vec<u8>)>,
    /// An own batch whose bytes at the relay are fetched before the others go on: the last one it
    /// has, which they chain on, or one that it answered `conflict` for.
    look: Option<(u64, Hash)>,
}

impl BatchesAgain {
    pub(super) fn is_under_way(&self) -> bool {
        self.pass.is_some()
    }

    /// The id whose batches go again now.
    pub(super) fn device_id(&self) -> Option<DeviceId> {
        self.pass.as_ref().map(|pass| pass.device_id)
    }

    /// The app asks for an exchange: what waits goes at once, and what was given up is tried.
    pub(super) fn sync_now(&mut self) {
        self.waits.clear();
        self.stopped.clear();
    }
}

impl DatabaseSync {
    /// Takes the next step to bring back own batches that the relay lost: asks for a group of them
    /// from the log, or signs and seals those read.
    ///
    /// # Errors
    ///
    /// The random source's error; what was read stays to be signed.
    pub(super) fn bring_batches_back<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        // Without the list's entries the relay refuses the batches too.
        if !self.waits_for_lost()
            || !self.may_seal_anything()
            || self.heads_due
            || self.entries_due
            || self.relay_lacks_entries()
        {
            return Ok(());
        }
        if self.again.pass.is_none() {
            self.start_pass(now);
        }
        self.sign_again(random)?;
        let most_bytes = usize::try_from(self.transfers.put.bytes()).unwrap_or(usize::MAX);
        if let Some(pass) = &mut self.again.pass
            && !pass.is_reading
            && pass.ready.is_empty()
            && pass.look.is_none()
            && pass.before.number < pass.last
        {
            let first = pass.before.number + 1;
            let most = u64::try_from(MAX_PUT_BATCHES).unwrap_or(u64::MAX);
            pass.is_reading = true;
            out.push(Action::ReadOwnBatches {
                sync_id: self.sync_id,
                device_id: pass.device_id,
                numbers: (first, pass.last.min(first.saturating_add(most - 1))),
                max_bytes: most_bytes,
            });
        }
        Ok(())
    }

    /// Starts with the first id that has lost batches and need not wait.
    fn start_pass(&mut self, now: u64) {
        let lost = self.own_ids.iter().copied().find(|id| {
            let wait = self.again.waits.get(id).and_then(RoomWait::ends_at);
            self.is_lost_own_id(id)
                && !self.again.stopped.contains(id)
                && (wait.is_none() || self.again.reached.contains_key(id))
        });
        let Some(device_id) = lost else {
            return;
        };
        if !self.again.reached.contains_key(&device_id) {
            let wait = self.again.waits.entry(device_id).or_default();
            wait.refused(now, self.options.retry_later);
        }
        let heads = self.relay.as_ref().map(|relay| &relay.batch_heads);
        let there = heads.and_then(|heads| heads.get(&device_id)).copied();
        let mut before = OwnChain::new(device_id);
        before.number = there.unwrap_or(0);
        self.again.pass = Some(Pass {
            device_id,
            before,
            last: self.last_stored(&device_id),
            is_reading: false,
            read: VecDeque::new(),
            ready: VecDeque::new(),
            look: None,
        });
    }

    /// The batches of `device_id` that [`Action::ReadOwnBatches`] asked for.
    pub(crate) fn own_batches_read(&mut self, device_id: DeviceId, batches: Vec<LoggedBatch>) {
        let Some(pass) = &mut self.again.pass else {
            return;
        };
        if pass.device_id != device_id || !pass.is_reading {
            return;
        }
        pass.is_reading = false;
        let Some(first) = batches.first() else {
            return self.stop_pass();
        };
        if pass.before.hash == [0; 32] && pass.before.number > 0 {
            // The relay's last batch must be the one that these chain on.
            pass.before.hash = first.link.previous;
            pass.before.last_write = first.link.first_write.saturating_sub(1);
            pass.look = Some((pass.before.number, pass.before.hash));
        }
        pass.read = batches.into();
    }

    /// Signs and seals the batches read. The first that cannot be made as it was ends the pass
    /// after those before it.
    fn sign_again<R: RandomSource + ?Sized>(&mut self, random: &R) -> Result<(), R::Error> {
        let Some((epoch, key)) = self.keys.current(&self.list) else {
            return Ok(());
        };
        let batch_key = self.keys.batch_key(key, epoch);
        let Some(pass) = &mut self.again.pass else {
            return Ok(());
        };
        while let Some(logged) = pass.read.front() {
            let link = logged.link;
            let follows = logged.number == pass.before.number + 1
                && link.previous == pass.before.hash
                && link.first_write == pass.before.last_write + 1;
            let transactions = logged.transactions.clone();
            let batch = if follows {
                let (sync_id, keys) = (self.sync_id, &self.device);
                pass.before
                    .sign_again(sync_id, transactions, &link.hash, keys, random)?
            } else {
                None
            };
            let Some(batch) = batch else {
                pass.read.clear();
                pass.last = pass.before.number;
                self.again.stopped.insert(pass.device_id);
                break;
            };
            let object = batch.seal(epoch, &batch_key, self.options.padding_minimum, random)?;
            pass.read.pop_front();
            pass.before.number += 1;
            pass.before.hash = link.hash;
            pass.before.last_write = link.last_write;
            pass.ready
                .push_back((pass.before.number, link.hash, object));
        }
        self.end_pass_when_done();
        Ok(())
    }

    /// The own batch whose bytes at the relay are to be fetched, if any. None for one that a
    /// snapshot shows.
    pub(super) fn next_look_again(&mut self) -> Option<(DeviceId, u64)> {
        let pass = self.again.pass.as_ref()?;
        let (id, (number, _)) = (pass.device_id, pass.look?);
        if self.is_shown_by_a_snapshot(id, number) {
            self.look_is_own(number);
            return None;
        }
        Some((id, number))
    }

    /// The relay's `batches` from own batch `number` of `device_id` on. Only the same signed batch,
    /// whoever sealed it, lets the later ones follow.
    pub(crate) fn on_look_again(&mut self, device_id: DeviceId, number: u64, batches: &[Vec<u8>]) {
        let look = self
            .again
            .pass
            .as_ref()
            .filter(|p| p.device_id == device_id);
        let Some((_, hash)) = look.and_then(|p| p.look).filter(|(n, _)| *n == number) else {
            return;
        };
        let theirs = batches.iter().find(|object| {
            Header::read(object).is_ok_and(|h| {
                h.sync_id == self.sync_id && h.device_id == device_id && h.number == number
            })
        });
        match theirs.map(|object| open(object, &self.keys, &self.list)) {
            Some(Ok(Received::Ready(opened))) if opened.hash == hash => self.look_is_own(number),
            // Its key may come, or the batch, as after another copy of the store was put back.
            Some(Ok(Received::Waiting(_))) => {
                self.entries_due = true;
                self.grants_due = true;
                self.give_up_pass();
            }
            None => self.give_up_pass(),
            Some(_) => self.stop_pass(),
        }
    }

    fn look_is_own(&mut self, number: u64) {
        if let Some(pass) = &mut self.again.pass {
            pass.look = None;
            let id = pass.device_id;
            if pass.ready.front().is_some_and(|(n, ..)| *n == number) {
                self.relay_has_again(id, number);
            }
        }
        self.end_pass_when_done();
    }

    /// A `putBatches` with the batches made again, up to 256 and 4 MiB, or less on a slow link; at
    /// least one, and only one after the relay had no room.
    pub(super) fn put_again_request(&self) -> Option<(Body, Requested)> {
        let pass = self.again.pass.as_ref()?;
        let id = pass.device_id;
        if pass.look.is_some()
            || !self.is_lost_own_id(&id)
            || self.blocked.contains_key(&id)
            || self.refused_batches.holds_back(&id)
        {
            return None;
        }
        let most = usize::try_from(self.transfers.put.bytes()).unwrap_or(usize::MAX);
        let most_batches = if self.refused_batches.asks_for_room() {
            1
        } else {
            MAX_PUT_BATCHES
        };
        let mut size = 0;
        let (mut sent, mut batches) = (Vec::new(), Vec::new());
        for (number, _, object) in pass.ready.iter().take(most_batches) {
            size += object.len();
            if size > most && !batches.is_empty() {
                break;
            }
            sent.push((id, *number));
            batches.push(object.clone());
        }
        if batches.is_empty() {
            return None;
        }
        let sync_id = self.sync_id;
        let body = Body::PutBatches { sync_id, batches };
        Some((body, Requested::PutAgain(sent)))
    }

    /// The relay's `results` for a `putBatches` of batches made again. None of its answers drops a
    /// batch or gives its number up, as other devices may hold it.
    pub(crate) fn on_again_results(
        &mut self,
        sent: &[(DeviceId, u64)],
        results: &[Outcome],
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let later = now.saturating_add(self.options.retry_later);
        for (&(id, number), outcome) in sent.iter().zip(results) {
            if outcome.code == 0 {
                self.refused_batches.room_found();
                self.relay_has_again(id, number);
                continue;
            }
            let code = ErrorCode::from_code(outcome.code).unwrap_or(ErrorCode::Internal);
            match code {
                // It has bytes there after all: they must be the same signed batch.
                ErrorCode::Conflict => {
                    if let Some(pass) = &mut self.again.pass {
                        let mut ready = pass.ready.iter();
                        let own = ready.find(|(n, ..)| *n == number);
                        pass.look = own.map(|(n, hash, _)| (*n, *hash));
                    }
                }
                ErrorCode::UnknownEpoch | ErrorCode::UnknownDevice => {
                    self.put_after = later.max(self.entries_go_again(now, out));
                    self.set_error(code.name(), Some(code), Some(self.put_after));
                }
                ErrorCode::QuotaExceeded => self.batch_has_no_room(id, now),
                // It lost more, or has more, than its heads said.
                ErrorCode::Gap => {
                    self.give_up_pass();
                    self.ask_for_heads();
                }
                _ if code.handling() == Handling::Retry => {
                    let wait = match outcome.value {
                        Value::Uint(wait) => wait.clamp(1, MAX_RETRY_WAIT),
                        _ => self.options.retry_later,
                    };
                    self.put_after = now.saturating_add(wait);
                    self.set_error(code.name(), Some(code), Some(self.put_after));
                }
                _ => {
                    self.stop_pass();
                    self.set_error(code.name(), Some(code), None);
                }
            }
            break;
        }
        self.end_pass_when_done();
    }

    /// The relay has own batch `number` of `id` again.
    fn relay_has_again(&mut self, id: DeviceId, number: u64) {
        if let Some(relay) = &mut self.relay {
            let head = relay.batch_heads.entry(id).or_insert(0);
            *head = (*head).max(number);
        }
        if number >= self.last_stored(&id) {
            self.losses.found(&id);
        }
        self.again.reached.insert(id, number);
        if let Some(pass) = &mut self.again.pass {
            pass.ready.retain(|(n, ..)| *n > number);
        }
    }

    /// New heads of the relay: a pass ends when it has everything, or lost what went again.
    pub(super) fn again_heads(&mut self, heads: &DatabaseHeads) {
        let there = |id: &DeviceId| heads.batch_heads.get(id).copied().unwrap_or(0);
        self.again.reached.retain(|id, number| there(id) >= *number);
        let Some(pass) = &self.again.pass else {
            return;
        };
        let known = self.relay.as_ref();
        let known = known.and_then(|relay| relay.batch_heads.get(&pass.device_id));
        if !self.relay_lost_batches_of(&pass.device_id)
            || there(&pass.device_id) < known.copied().unwrap_or(0)
        {
            self.again.pass = None;
        }
    }

    fn end_pass_when_done(&mut self) {
        let is_done = self.again.pass.as_ref().is_some_and(|pass| {
            pass.ready.is_empty()
                && pass.read.is_empty()
                && pass.look.is_none()
                && !pass.is_reading
                && pass.before.number >= pass.last
        });
        if is_done {
            self.again.pass = None;
        }
    }

    /// The pass ends, and the next one waits.
    pub(super) fn give_up_pass(&mut self) {
        if let Some(pass) = self.again.pass.take() {
            self.again.reached.remove(&pass.device_id);
        }
    }

    /// The pass ends, and there is no other until the app asks for one, or starts again.
    fn stop_pass(&mut self) {
        if let Some(pass) = self.again.pass.take() {
            self.again.stopped.insert(pass.device_id);
        }
    }

    /// What was on its way goes again, at once if the relay took any of it.
    pub(super) fn again_connection_closed(&mut self) {
        self.again.pass = None;
    }

    pub(super) fn again_tick(&mut self, now: u64) {
        let mut ended = false;
        for wait in self.again.waits.values_mut() {
            ended |= wait.tick(now);
        }
        if ended && self.waits_for_lost() && self.again.pass.is_none() {
            self.ask_for_heads();
        }
    }

    /// When lost batches may go once more.
    pub(super) fn again_wakes_at(&self) -> Option<u64> {
        let waits = self.again.waits.iter();
        let waits = waits.filter(|(id, _)| self.is_lost_own_id(id));
        waits.filter_map(|(_, wait)| wait.ends_at()).min()
    }
}
