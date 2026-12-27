//! Taking in what the relay sends (`spec/sync.md` sections 7.4 and 7.6): device list entries,
//! grants and sealed batches, and the transactions of batches handed to the core until each is
//! held or refused.
//!
//! The core takes a device id's transactions in the order of their write numbers, so a
//! transaction is held once the core's version vector reaches its last write number: the
//! caller gives that vector back after each `Apply`, with the places of the transactions the
//! core refused.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{GrantHeader, open_grant};
use sha2::{Digest, Sha256};

use super::DatabaseSync;
use super::removed_work::cost;
use crate::batch::{Header, Link, Received, Waiting, open, span, span_and_saw, take_in};
use crate::device_list::{Cutoff, DeviceId, Entry, Hash, Kind};
use crate::error::Error;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, QuarantineReason};
use crate::protocol::status::Notice;

/// The most grants remembered as read, so the `have` of `fetchGrants` stays within its limit:
/// only grants to this device are remembered, a few per epoch.
const MAX_GRANTS_SEEN: usize = crate::protocol::MAX_GRANT_HASHES;

/// The most batches kept waiting under one device id and number: a second one may show that
/// the id's keys signed two batches there (6.6), more only fill memory.
const MAX_WAITING_PER_SLOT: usize = 2;

/// A batch kept until a key or an entry arrives (7.6 step 3).
#[derive(Debug)]
pub(super) struct WaitingBatch {
    pub(super) object: Vec<u8>,
    pub(super) device_id: DeviceId,
    pub(super) number: u64,
    /// The epoch whose key it waits for; `None` while it waits for an entry.
    pub(super) key_of: Option<u32>,
    /// When it was fetched.
    pub(super) since: u64,
}

/// A batch taken in whose transactions the core has not all taken yet.
#[derive(Debug)]
pub(super) struct Pending {
    pub(super) transactions: Vec<PendingTransaction>,
}

/// One transaction of a pending batch.
#[derive(Debug)]
pub(super) struct PendingTransaction {
    bytes: Vec<u8>,
    pub(super) device_id: DeviceId,
    last: u64,
    refused: bool,
}

#[cfg(test)]
impl Pending {
    /// A pending batch of `transactions`, none held by the core yet.
    pub(super) fn for_test(transactions: Vec<Vec<u8>>) -> Self {
        let transactions = transactions
            .into_iter()
            .filter_map(|bytes| {
                let span = span(&bytes)?;
                Some(PendingTransaction {
                    device_id: span.device_id,
                    last: span.last,
                    refused: false,
                    bytes,
                })
            })
            .collect();
        Self { transactions }
    }
}

/// What became of a batch given to [`DatabaseSync::take`].
pub(super) enum Taking {
    /// Stored, or held already: the fetched vector may move past it.
    Kept {
        /// The bytes of its transactions that go to the core's quarantine now.
        set_aside: usize,
    },
    /// It failed its checks: the fetched vector stays below it, so it is fetched again later.
    Refused,
    /// It waits for a key or an entry.
    Waits(WaitingBatch),
}

impl DatabaseSync {
    /// The relay's `entries`: each taken into the list with the checks of 6.2, stored if kept,
    /// and a notice for each refused.
    pub(crate) fn on_entries(
        &mut self,
        entries: &[Vec<u8>],
        more: bool,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let mut changed = false;
        for bytes in entries {
            match self.list.receive(bytes) {
                Ok(receipt) => {
                    self.relay_has_entries(&receipt.kept);
                    for hash in &receipt.kept {
                        if let Some(entry) = self.list.entry(hash) {
                            out.push(Action::StoreEntry {
                                sync_id: self.sync_id,
                                entry: entry.encode(),
                            });
                            changed = true;
                        }
                    }
                    for (hash, error) in receipt.refused {
                        self.refused_entry(Some(hash), error);
                    }
                }
                Err(error) => {
                    let hash = Entry::decode(bytes).ok().map(|entry| entry.hash());
                    self.refused_entry(hash, error);
                }
            }
        }
        self.entries_due = more;
        self.list_fetched |= !more;
        self.lifecycle.rotation_outdated &= more;
        if changed {
            self.after_list_change();
            let grants = self.outbox_grants.len();
            self.drop_grants_without_entry();
            if self.outbox_grants.len() < grants {
                self.keep_outbox(out);
            }
            self.retry_waiting(out);
            self.snapshot_after_list_change(now, out);
        }
        self.new_keys_checked(entries, more, out);
        self.send_lost_entries(now, out);
        // One that adds itself signs that entry next.
        if !more && self.target.is_some() && !self.lifecycle.is_identity_session() {
            self.joining_entries_fetched(now);
        }
    }

    /// While joining, the relay served every entry it holds: the relay let this device log in,
    /// so the list holds the entry adding it, unless the relay shows a list without it. Then
    /// the device stays joining, and asks again a little later (9.1 step 3, 9.2 step 6; see
    /// [`DatabaseSync::not_added_yet`]).
    fn joining_entries_fetched(&mut self, now: u64) {
        if self.holds_own_add() {
            if self
                .error
                .is_some_and(|error| error.code == Some(ErrorCode::NotDevice))
            {
                self.error = None;
            }
            self.not_added = None;
            self.end_joining_when_caught_up();
        } else {
            self.entries_due = true;
            self.not_added_yet(ErrorCode::NotDevice, now);
        }
    }

    fn refused_entry(&mut self, hash: Option<Hash>, error: Error) {
        if matches!(error, Error::UnsupportedVersion | Error::UnsupportedSuite) {
            self.notice(Notice::UnsupportedVersion);
        }
        self.notice(Notice::InvalidEntry {
            hash,
            error: error.name(),
        });
    }

    /// The relay's `grants`: each one for this device opened with the checks of
    /// `spec/encryption.md` section 8.3, and its key kept. Grants to another device are skipped
    /// and not remembered; a grant whose epoch entry is not in the list yet is not remembered
    /// either, so it comes again.
    pub(crate) fn on_grants(&mut self, grants: &[Vec<u8>], more: bool, out: &mut Vec<Action>) {
        self.take_grants(grants, false, out);
        self.grants_due = more;
    }

    /// Opens `grants` to this device. `trusted` grants were stored after they passed the
    /// maker's check of 8.3 step 4, and only steps 5 to 7 are checked again (at resume).
    pub(super) fn take_grants(&mut self, grants: &[Vec<u8>], trusted: bool, out: &mut Vec<Action>) {
        let mut opened = false;
        let mut answers = BTreeMap::new();
        let waited_for = self.epochs_waited_for();
        for grant in grants {
            let hash: Hash = Sha256::digest(grant).into();
            if self.grants_seen.contains(&hash) {
                continue;
            }
            let Ok(header) = GrantHeader::read(grant) else {
                continue;
            };
            if header.sync_id != self.sync_id || header.recipient != self.fingerprint {
                continue;
            }
            // The key of a void entry too: a device that did not know so sealed under it (6.5).
            // Only while something waits to be opened with it, as a removed device can sign any
            // number of void entries, and each key is kept.
            let opens = trusted || waited_for.contains(&header.epoch);
            let checks = if opens {
                self.list.opening_key_checks(header.epoch)
            } else {
                self.list.epoch_key_checks(header.epoch)
            };
            let missing = self.keys.lacks_one_of(header.epoch, &checks);
            let allowed = if trusted {
                // Read before, when it passed step 4: a device removed since still made
                // valid grants for its epochs (8.3).
                Some(true)
            } else {
                // Each maker and epoch is judged once per reply: the check computes states.
                *answers
                    .entry((header.maker, header.epoch, missing))
                    .or_insert_with(|| {
                        self.list
                            .may_grant(&header.maker, &self.fingerprint, header.epoch, missing)
                    })
            };
            match (allowed, self.list.public_keys(&header.maker)) {
                (None, _) | (Some(true), None) => continue,
                (Some(true), Some(maker)) if !checks.is_empty() => {
                    if let Ok((key, _)) = open_grant(grant, &self.device, maker, &checks) {
                        self.keys.insert(header.epoch, key);
                        out.push(Action::StoreGrant {
                            sync_id: self.sync_id,
                            grant: grant.clone(),
                        });
                        opened = true;
                    }
                }
                // A maker that may not give this key (8.3 step 4, `badSignature`), or an epoch
                // with no entry that is not void: the grant is read and set aside.
                _ => {}
            }
            if self.grants_seen.len() < MAX_GRANTS_SEEN {
                self.grants_seen.insert(hash);
                let all = self.list.opening_key_checks(header.epoch).len();
                if !opens && all > checks.len() {
                    self.grants_aside.insert((header.epoch, hash));
                }
            }
        }
        if opened {
            self.key_came(out);
        }
    }

    /// A key came: what waited for one is tried again.
    pub(super) fn key_came(&mut self, out: &mut Vec<Action>) {
        // A batch refused for want of this key is asked for again.
        self.batches_due |= !self.refused.is_empty() || !self.no_room.is_empty();
        self.refused.clear();
        self.no_room.clear();
        self.snapshot_key_came();
        self.retry_waiting(out);
        self.retry_waiting_reports(out);
    }

    /// The relay's `batches`: each taken in with every check of `spec/encryption.md` 9.4. A
    /// batch that waits is kept while the waiting batches take at most half of
    /// `catchUpMemory`, and all held batches at most all of it; beyond that, it and the later
    /// batches of its device id are dropped, and fetched again once there is room, or at the next
    /// exchange. A batch that fails its checks stops its device id until the next exchange.
    ///
    /// A few megabytes of batches can decompress to far more. So once what is held passed
    /// `catchUpMemory`, the rest of the reply is not opened, and is fetched again once the core
    /// took in what is held. The first batch always is, so that each reply gets on. The next
    /// request asks for as much as fits, if it decompresses as this reply did
    /// ([`DatabaseSync::room`]).
    pub(crate) fn on_batches(
        &mut self,
        batches: Vec<Vec<u8>>,
        more: bool,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        // Taking them in may ask for more.
        self.batches_due = more;
        let mut dropped: BTreeSet<DeviceId> = BTreeSet::new();
        let mut new = false;
        let mut opened = false;
        let mut sealed = 0;
        let mut set_aside = 0;
        let before = self.pending_bytes();
        let to_prove = self.to_prove();
        for object in batches {
            if opened && self.memory_used() + set_aside > self.options.catch_up_memory {
                self.batches_due = true;
                break;
            }
            let Ok(header) = Header::read(&object) else {
                continue;
            };
            let (device_id, number) = (header.device_id, header.number);
            if header.sync_id != self.sync_id || dropped.contains(&device_id) {
                continue;
            }
            if self.is_left_out(device_id, number) {
                if to_prove.contains_key(&device_id) && !self.prove(&object, &header) {
                    // Fetched again at the next exchange.
                    self.refused.insert(device_id);
                    dropped.insert(device_id);
                }
                continue;
            }
            if self.held.contains_key(&(device_id, number)) {
                self.second_batch(&object, device_id, number, out);
                self.advance_fetched(device_id, number);
                continue;
            }
            let waiting = self.waiting_at(device_id, number);
            if waiting.iter().any(|batch| batch.object == object)
                || waiting.len() >= MAX_WAITING_PER_SLOT
            {
                self.advance_fetched(device_id, number);
                continue;
            }
            let fetched = self.fetched.get(&device_id).copied().unwrap_or(0);
            if self.chains.contains_key(&device_id) && number > fetched.saturating_add(1) {
                // Asked for before this device had new keys: those from the first that another
                // copy made are fetched again, in order (`spec/sync.md` section 7.9). At once only
                // if the next request asks for them: this batch would come again without end.
                self.batches_due |= !self.is_stopped(&device_id)
                    && !self.stalled.contains(&device_id)
                    && !to_prove.contains_key(&device_id);
                dropped.insert(device_id);
                continue;
            }
            opened = true;
            let size = object.len();
            match self.take(object, &header, out) {
                Taking::Kept { set_aside: bytes } => {
                    set_aside += bytes;
                    sealed += size;
                    new = true;
                    self.advance_fetched(device_id, number);
                }
                Taking::Refused => {
                    self.refused.insert(device_id);
                    dropped.insert(device_id);
                }
                Taking::Waits(mut batch) => {
                    batch.since = now;
                    let size = batch.object.len();
                    if self.has_room_for(size) {
                        self.waiting.push(batch);
                        self.advance_fetched(device_id, number);
                    } else {
                        self.no_room.insert(device_id, size);
                        dropped.insert(device_id);
                    }
                }
            }
        }
        if sealed > 0 {
            let content = self.pending_bytes().saturating_sub(before) + set_aside;
            self.transfers.expansion = content.div_ceil(sealed);
        }
        self.batches_given(new);
        self.hand_taken_in(out);
        self.drop_held_back(self.options.catch_up_memory);
    }

    /// Takes one sealed batch in (9.4); stores it, quarantines it, or keeps its transactions
    /// for the core.
    fn take(&mut self, object: Vec<u8>, header: &Header, out: &mut Vec<Action>) -> Taking {
        self.take_checked(object, header, false, out)
    }

    /// Batch `number` of `device_id`, a removed device, is above its cut-off: the caller keeps its
    /// transactions apart, and the app is told.
    fn set_aside(
        &mut self,
        device_id: DeviceId,
        number: u64,
        transactions: Vec<Vec<u8>>,
        out: &mut Vec<Action>,
    ) {
        self.count_removed_work(device_id, number, &transactions, out);
        self.notice(Notice::Quarantined {
            transactions: transactions.len(),
            reason: QuarantineReason::Removed,
        });
        out.push(Action::Quarantine {
            sync_id: self.sync_id,
            transactions,
            reason: QuarantineReason::Removed,
        });
    }

    /// As [`DatabaseSync::take`]; `is_own`: the caller said that this device made the batch.
    pub(super) fn take_checked(
        &mut self,
        object: Vec<u8>,
        header: &Header,
        is_own: bool,
        out: &mut Vec<Action>,
    ) -> Taking {
        let (device_id, number) = (header.device_id, header.number);
        let received = match take_in(&object, &self.keys, &self.list, &self.held) {
            Ok(Received::Ready(taken)) if !is_own && !taken.quarantined => {
                if self.is_stray(&device_id, number) {
                    let link = taken.link;
                    let transactions = taken.batch.into_transactions();
                    return self.ask_whose(device_id, number, object, link, transactions, out);
                }
                if self.follows_own(device_id, number, &taken.link) {
                    Ok(Received::Ready(taken))
                } else {
                    Err(Error::BrokenChain)
                }
            }
            received => received,
        };
        match received {
            Ok(Received::Ready(taken)) => {
                if !self.follows_start(device_id, number, &taken.link) {
                    return Taking::Refused;
                }
                if let Some((hash, shown)) = self.refetched.get_mut(&(device_id, number))
                    && *hash != taken.link.hash
                {
                    // Not the batch stored before: a second one signed at that number.
                    if !*shown {
                        *shown = true;
                        out.push(Action::StoreProof {
                            sync_id: self.sync_id,
                            device_id,
                            number,
                            object,
                        });
                        self.notice(Notice::Equivocation { device_id, number });
                    }
                    return Taking::Refused;
                }
                self.reports.wanted = true;
                let size = (taken.batch.transactions().len(), object.len());
                self.snapshot_sizes(device_id, number, size.0, size.1);
                self.held.insert((device_id, number), taken.link);
                let store = Action::StoreBatch {
                    sync_id: self.sync_id,
                    device_id,
                    number,
                    link: taken.link,
                };
                let transactions = taken.batch.into_transactions();
                let mut set_aside = 0;
                if taken.quarantined {
                    set_aside = cost(&transactions);
                    self.set_aside(device_id, number, transactions, out);
                    // After what it holds: a batch kept as quarantined is never fetched again.
                    out.push(store);
                    self.mark_done(device_id, number);
                } else {
                    out.push(store);
                    let transactions = transactions
                        .into_iter()
                        .filter_map(|bytes| {
                            let span = span(&bytes)?;
                            Some(PendingTransaction {
                                device_id: span.device_id,
                                last: span.last,
                                refused: false,
                                bytes,
                            })
                        })
                        .collect();
                    self.pending
                        .insert((device_id, number), Pending { transactions });
                    self.accept_below(device_id, number, taken.link.previous, out);
                }
                Taking::Kept { set_aside }
            }
            Ok(Received::Waiting(why)) => self.keep_waiting(object, device_id, number, &why),
            Err(Error::Tampered | Error::UnsupportedSuite)
                if self.is_above_cutoff(device_id, number) =>
            {
                Taking::Refused
            }
            Err(error) => {
                self.notice(if error == Error::BrokenChain {
                    // Both are signed by the device id's keys: kept as proof (6.6).
                    out.push(Action::StoreProof {
                        sync_id: self.sync_id,
                        device_id,
                        number,
                        object,
                    });
                    Notice::Equivocation { device_id, number }
                } else {
                    Notice::BatchRefused {
                        device_id,
                        number,
                        error: error.name(),
                    }
                });
                Taking::Refused
            }
        }
    }

    /// A batch that no key held opens, or whose device no entry held adds: what it waits for is
    /// asked for.
    fn keep_waiting(
        &mut self,
        object: Vec<u8>,
        device_id: DeviceId,
        number: u64,
        why: &Waiting,
    ) -> Taking {
        let key_of = match *why {
            Waiting::Key { epoch } => {
                let checks = self.list.epoch_key_checks(epoch);
                // Above a cut-off nothing counts: such a batch asks for no void key.
                if self.is_above_cutoff(device_id, number)
                    && !self.keys.lacks_one_of(epoch, &checks)
                {
                    return Taking::Refused;
                }
                self.want_grants_of(epoch);
                Some(epoch)
            }
            Waiting::Device { .. } => {
                self.entries_due = true;
                None
            }
        };
        Taking::Waits(WaitingBatch {
            object,
            device_id,
            number,
            key_of,
            since: 0,
        })
    }

    /// Something waits for a key of `epoch`: the grants are asked for, those set aside as no
    /// one needed them included.
    pub(super) fn want_grants_of(&mut self, epoch: u32) {
        self.grants_due = true;
        let of_epoch: Vec<(u32, Hash)> = self
            .grants_aside
            .range((epoch, [0; 32])..=(epoch, [0xff; 32]))
            .copied()
            .collect();
        for aside in of_epoch {
            self.grants_aside.remove(&aside);
            self.grants_seen.remove(&aside.1);
        }
    }

    /// Batch `number` of `device_id` was accepted and names `previous`: the held batches it
    /// chains back to, quarantined because the one after them was not accepted then (9.4 step
    /// 7), are accepted now. Their transactions are in the core's quarantine, which takes them
    /// back when it hears of the last write accepted ([`DatabaseSync::give_cutoffs`]).
    fn accept_below(
        &mut self,
        device_id: DeviceId,
        number: u64,
        previous: Hash,
        out: &mut Vec<Action>,
    ) {
        let mut named = previous;
        let mut below = number;
        while below > 1 {
            below -= 1;
            match self.held.get(&(device_id, below)) {
                Some(link) if link.quarantined && link.hash == named => {
                    named = link.previous;
                    self.accept(device_id, below, out);
                }
                _ => break,
            }
        }
    }

    /// The held batch is quarantined for a cut-off no more: in memory, and with the caller.
    fn accept(&mut self, device_id: DeviceId, number: u64, out: &mut Vec<Action>) {
        if let Some(link) = self.held.get_mut(&(device_id, number)) {
            link.quarantined = false;
            out.push(Action::StoreBatch {
                sync_id: self.sync_id,
                device_id,
                number,
                link: *link,
            });
        }
    }

    /// Accepts the batches held as quarantined that no cut-off excludes now: every one of an
    /// id without a cut-off (its device's add stands after all), those the snapshot this device started
    /// from covers, and those at or below a cut-off that its batch, or an accepted one, chains
    /// back to (6.6).
    pub(super) fn accept_held(&mut self, out: &mut Vec<Action>) {
        let quarantined: BTreeSet<DeviceId> = self
            .held
            .iter()
            .filter(|(_, link)| link.quarantined)
            .map(|(&(id, _), _)| id)
            .collect();
        for id in quarantined {
            let cutoff = self.list.state().cutoffs().get(&id).cloned();
            let started = self.started_batch(id).map_or(0, |(number, _)| number);
            let links: Vec<(u64, Link)> = self
                .held
                .range((id, 0)..=(id, u64::MAX))
                .rev()
                .map(|(&(_, number), link)| (number, *link))
                .collect();
            for (number, link) in links {
                let is_named = |cutoff: &Cutoff| {
                    cutoff.number == number
                        && !cutoff.is_disputed()
                        && cutoff.hashes.first() == Some(&link.hash)
                };
                if link.quarantined && (number <= started || cutoff.as_ref().is_none_or(is_named)) {
                    self.accept(id, number, out);
                }
                let accepted = |link: &Link| !link.quarantined;
                if cutoff.as_ref().is_some_and(|c| number <= c.number)
                    && self.held.get(&(id, number)).is_some_and(accepted)
                {
                    self.accept_below(id, number, link.previous, out);
                }
            }
        }
    }

    /// Tries the waiting batches again, after an entry or a key arrived. Those left once what is
    /// held passed `catchUpMemory` are not opened, but fetched again, as in
    /// [`DatabaseSync::on_batches`].
    pub(super) fn retry_waiting(&mut self, out: &mut Vec<Action>) {
        let waiting = std::mem::take(&mut self.waiting);
        let mut any = false;
        let mut set_aside = 0;
        for batch in waiting {
            let Ok(header) = Header::read(&batch.object) else {
                continue;
            };
            // A second batch at a slot whose first was just taken in.
            if self.held.contains_key(&(batch.device_id, batch.number)) {
                self.second_batch(&batch.object, batch.device_id, batch.number, out);
                continue;
            }
            if self.is_left_out(batch.device_id, batch.number) {
                self.lower_fetched(batch.device_id, batch.number);
                continue;
            }
            if self.memory_used() + set_aside > self.options.catch_up_memory {
                self.lower_fetched(batch.device_id, batch.number);
                self.batches_due = true;
                continue;
            }
            let since = batch.since;
            match self.take(batch.object, &header, out) {
                Taking::Kept { set_aside: bytes } => {
                    set_aside += bytes;
                    any = true;
                }
                // Fetched again: the fetched vector moves below it.
                Taking::Refused => self.lower_fetched(batch.device_id, batch.number),
                Taking::Waits(mut batch) => {
                    batch.since = since;
                    self.waiting.push(batch);
                }
            }
        }
        if any {
            self.hand_taken_in(out);
        }
    }

    /// Gives the core what the batches just taken in change, then their transactions. A batch
    /// under a cut-off can raise the last write it accepts. The core hears of that first: a
    /// transaction it would set aside meanwhile holds back every one that saw it, and those are
    /// not handed again before another batch comes.
    ///
    /// What the core set aside before and depends on them is taken back only when it hears of a
    /// cut-off, so it then hears of them again.
    pub(super) fn hand_taken_in(&mut self, out: &mut Vec<Action>) {
        self.check_current_snapshot();
        let given = out.len();
        self.give_cutoffs(false, out);
        let changes = if self.set_aside.is_empty() {
            Vec::new()
        } else {
            out[given..].to_vec()
        };
        self.hand_to_core(out);
        out.extend(changes);
    }

    /// The batches waiting under `device_id` and `number`.
    fn waiting_at(&self, device_id: DeviceId, number: u64) -> Vec<&WaitingBatch> {
        self.waiting
            .iter()
            .filter(|batch| batch.device_id == device_id && batch.number == number)
            .collect()
    }

    /// Another batch under the number of a batch held (6.6): if it opens and is signed by the
    /// keys bound to its device id, those keys signed two batches there, and it is kept as
    /// proof with an `equivocation` notice. Otherwise no holder of those keys made it, and it
    /// is ignored.
    fn second_batch(
        &mut self,
        object: &[u8],
        device_id: DeviceId,
        number: u64,
        out: &mut Vec<Action>,
    ) {
        let Some(held) = self.held.get(&(device_id, number)) else {
            return;
        };
        if let Ok(Received::Ready(opened)) = open(object, &self.keys, &self.list)
            && opened.hash != held.hash
        {
            out.push(Action::StoreProof {
                sync_id: self.sync_id,
                device_id,
                number,
                object: object.to_vec(),
            });
            self.notice(Notice::Equivocation { device_id, number });
        }
    }

    /// Drops the batches that waited longer than `waitingBatchAge` for a key or an entry: they
    /// are fetched again at the next exchange, and wait again if what they need has still not
    /// come (7.6 step 3).
    pub(crate) fn drop_old_waiting(&mut self, now: u64) {
        let age = self.options.waiting_batch_age;
        let old: Vec<(DeviceId, u64)> = self
            .waiting
            .iter()
            .filter(|batch| now >= batch.since.saturating_add(age))
            .map(|batch| (batch.device_id, batch.number))
            .collect();
        if old.is_empty() {
            return;
        }
        self.waiting
            .retain(|batch| now < batch.since.saturating_add(age));
        self.no_room.clear();
        for (device_id, number) in old {
            self.lower_fetched(device_id, number);
        }
        self.batches_due = true;
        self.grants_due = true;
        self.entries_due = true;
    }

    /// When the oldest waiting batch reaches `waitingBatchAge`.
    pub(super) fn waiting_wakes_at(&self) -> Option<u64> {
        let age = self.options.waiting_batch_age;
        self.waiting
            .iter()
            .map(|batch| batch.since.saturating_add(age))
            .min()
    }

    /// The relay's batches of `device_id` from `number` on are not this device's, which it dropped:
    /// they are fetched and processed as any other's.
    pub(super) fn fetch_from(&mut self, device_id: DeviceId, number: u64) {
        let before = number.saturating_sub(1);
        for vector in [&mut self.processed, &mut self.fetched] {
            let at = vector.entry(device_id).or_insert(0);
            *at = (*at).min(before);
        }
        self.done
            .retain(|(id, at)| *id != device_id || *at < number);
    }

    /// Moves the fetched vector past batch `number` of `device_id` if it is the next one, and
    /// past the batches after it that are stored or waiting.
    pub(super) fn advance_fetched(&mut self, device_id: DeviceId, number: u64) {
        let fetched = self.fetched.entry(device_id).or_insert(0);
        if number != *fetched + 1 {
            return;
        }
        *fetched = number;
        let mut next = number + 1;
        while self.held.contains_key(&(device_id, next))
            || self
                .waiting
                .iter()
                .any(|b| b.device_id == device_id && b.number == next)
        {
            next += 1;
        }
        self.fetched.insert(device_id, next - 1);
    }

    /// Hands the core every transaction of the pending batches that it does not hold yet, as
    /// one `Apply`, unless one waits for its `Applied`.
    pub(super) fn hand_to_core(&mut self, out: &mut Vec<Action>) {
        if self.applying {
            self.apply_again = true;
            return;
        }
        let mut handed = Vec::new();
        let mut transactions = Vec::new();
        for (&(device_id, number), pending) in &self.pending {
            for (index, transaction) in pending.transactions.iter().enumerate() {
                if !self.is_done(transaction) {
                    handed.push((device_id, number, index));
                    transactions.push(transaction.bytes.clone());
                }
            }
        }
        if transactions.is_empty() {
            self.finish_batches();
            return;
        }
        self.handed = handed;
        self.applying = true;
        out.push(Action::Apply {
            sync_id: self.sync_id,
            transactions,
        });
    }

    /// Quarantines the transactions the core held back that depend on writes left out by a
    /// cut-off (6.6, [`DatabaseSync::writes_left_out`]), as a device does that
    /// held those writes: the writes may never come here, since the relay refuses them. So the
    /// batches count as processed, and are taken back in when the rules change.
    fn quarantine_dependent(&mut self, out: &mut Vec<Action>) {
        if !self.has_held_back() {
            return;
        }
        let mut from = self.writes_left_out();
        if from.is_empty() {
            return;
        }
        let mut transactions = Vec::new();
        loop {
            let before = transactions.len();
            for pending in self.pending.values_mut() {
                for transaction in &mut pending.transactions {
                    let held = self.core_vector.get(&transaction.device_id);
                    if transaction.refused || held.is_some_and(|&held| held >= transaction.last) {
                        continue;
                    }
                    let Some((span, saw)) = span_and_saw(&transaction.bytes) else {
                        continue;
                    };
                    let depends = from.get(&span.device_id).is_some_and(|&at| span.last >= at)
                        || saw
                            .iter()
                            .any(|(id, &n)| from.get(id).is_some_and(|&at| n >= at));
                    if depends {
                        transaction.refused = true;
                        transactions.push(transaction.bytes.clone());
                        let lowest = from.entry(span.device_id).or_insert(span.first);
                        *lowest = (*lowest).min(span.first);
                    }
                }
            }
            if transactions.len() == before {
                break;
            }
        }
        if transactions.is_empty() {
            return;
        }
        self.notice(Notice::Quarantined {
            transactions: transactions.len(),
            reason: QuarantineReason::Removed,
        });
        out.push(Action::Quarantine {
            sync_id: self.sync_id,
            transactions,
            reason: QuarantineReason::Removed,
        });
    }

    /// Whether the core held back or excluded a transaction of a pending batch.
    pub(super) fn has_held_back(&self) -> bool {
        self.pending
            .values()
            .any(|pending| pending.transactions.iter().any(|t| !self.is_done(t)))
    }

    /// The core took the last `Apply`: `version_vector` is its version vector now, `refused`
    /// the places, in that `Apply`, of the transactions it refused. Batches whose every
    /// transaction is held or refused are processed, and the batch vector moves.
    pub(crate) fn applied(
        &mut self,
        version_vector: BTreeMap<DeviceId, u64>,
        refused: &[usize],
        out: &mut Vec<Action>,
    ) {
        if !self.applying {
            return;
        }
        self.applying = false;
        self.core_vector = version_vector;
        for &place in refused {
            if let Some(&(device_id, number, index)) = self.handed.get(place)
                && let Some(transaction) = self
                    .pending
                    .get_mut(&(device_id, number))
                    .and_then(|pending| pending.transactions.get_mut(index))
            {
                transaction.refused = true;
            }
        }
        self.handed.clear();
        // With another change of the rules to hand first, what the core said is not the latest.
        if !self.apply_again {
            self.quarantine_dependent(out);
        }
        self.finish_batches();
        self.stalled = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.transactions.iter().any(|t| !self.is_done(t)))
            .map(|(&(device_id, _), _)| device_id)
            .collect();
        if std::mem::take(&mut self.apply_again) {
            self.hand_to_core(out);
        }
        self.drop_held_back(self.options.catch_up_memory);
        let mut no_room = std::mem::take(&mut self.no_room);
        no_room.retain(|_, size| !self.has_room_for(*size));
        self.no_room = no_room;
        if self
            .relay
            .as_ref()
            .is_some_and(|relay| self.relay_has_more(relay))
        {
            self.batches_due = true;
        }
        self.count_unreadable_applied();
    }

    fn finish_batches(&mut self) {
        let finished: Vec<(DeviceId, u64)> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.transactions.iter().all(|t| self.is_done(t)))
            .map(|(&key, _)| key)
            .collect();
        for (device_id, number) in finished {
            self.pending.remove(&(device_id, number));
            self.mark_done(device_id, number);
        }
        self.end_joining_when_caught_up();
    }

    /// Ends joining once every batch up to the partner's batch vector is processed and the list
    /// holds the entry that adds this device (7.3, 9.1 step 3). Of a removed device's, those up
    /// to its cut-off: one above it may never open here.
    pub(super) fn end_joining_when_caught_up(&mut self) {
        let cutoffs = self.list.state().cutoffs();
        let counting = |id: &DeviceId, n: u64| cutoffs.get(id).map_or(n, |c| n.min(c.number));
        if let Some(target) = &self.target
            && !self.is_recovering()
            && target
                .iter()
                .all(|(id, &n)| self.processed.get(id).copied().unwrap_or(0) >= counting(id, n))
            && self.holds_own_add()
        {
            self.end_joining();
        }
    }

    /// The device has joined.
    pub(super) fn end_joining(&mut self) {
        self.target = None;
        self.added_by = None;
        self.added_before = None;
        self.not_added = None;
    }

    /// Whether the join after a pairing failed: after the time to be added, the relay showed
    /// that the list does not add this device (section 9.3).
    pub(crate) fn join_failed(&self) -> bool {
        self.join_failed && self.target.is_some()
    }

    /// Whether the list holds the entry that adds this device's keys: the one the partner
    /// named, if it named one, else any.
    pub(super) fn holds_own_add(&self) -> bool {
        let adds_these_keys = |entry: &Entry| match &entry.body().kind {
            Kind::AddDevice { device_keys } | Kind::Create { device_keys, .. } => {
                device_keys.fingerprint() == self.fingerprint
            }
            _ => false,
        };
        match &self.added_by {
            Some(hash) => self.list.entry(hash).is_some_and(adds_these_keys),
            None => self.list.entries().any(adds_these_keys),
        }
    }

    /// Whether the core holds the transaction, or refused it.
    pub(super) fn is_done(&self, transaction: &PendingTransaction) -> bool {
        transaction.refused
            || self
                .core_vector
                .get(&transaction.device_id)
                .is_some_and(|&held| held >= transaction.last)
    }

    /// Batch `number` of `device_id` is processed; the batch vector moves past every processed
    /// batch that follows it with no hole.
    pub(super) fn mark_done(&mut self, device_id: DeviceId, number: u64) {
        self.done.insert((device_id, number));
        let processed = self.processed.entry(device_id).or_insert(0);
        while self.done.remove(&(device_id, *processed + 1)) {
            *processed += 1;
        }
    }

    /// The bytes held in memory for batches that wait: kept back for a key or an entry, or
    /// with transactions the core has not taken yet (7.6 step 3).
    pub(super) fn memory_used(&self) -> usize {
        self.waiting_bytes() + self.pending_bytes()
    }

    /// The bytes of the transactions the core has not taken yet.
    fn pending_bytes(&self) -> usize {
        let transactions = self.pending.values().flat_map(|p| &p.transactions);
        transactions.map(|t| t.bytes.len()).sum()
    }

    /// Whether a batch of `size` bytes may wait in memory: such batches take at most half of
    /// `catchUpMemory`, and with the transactions the core has not taken yet at most all of it.
    fn has_room_for(&self, size: usize) -> bool {
        let memory = self.options.catch_up_memory;
        self.memory_used() + size <= memory && self.waiting_bytes() + size <= memory / 2
    }

    fn waiting_bytes(&self) -> usize {
        self.waiting.iter().map(|b| b.object.len()).sum()
    }

    /// Drops batches held in memory until they take at most `limit` bytes: first those waiting
    /// for a key or an entry, then those of stalled device ids, then any, the highest numbers
    /// first. Each is fetched again later with a `since` just below it; the core skips the
    /// transactions of it that it holds.
    pub(super) fn drop_held_back(&mut self, limit: usize) {
        while self.memory_used() > limit {
            let highest = |batches: &mut dyn Iterator<Item = (DeviceId, u64)>| {
                batches.max_by_key(|&(_, number)| number)
            };
            let waiting = highest(&mut self.waiting.iter().map(|b| (b.device_id, b.number)));
            let stalled = highest(
                &mut self
                    .pending
                    .keys()
                    .copied()
                    .filter(|(id, _)| self.stalled.contains(id)),
            );
            let any = highest(&mut self.pending.keys().copied());
            let (device_id, number) = if let Some(batch) = waiting {
                let is_it = |b: &WaitingBatch| (b.device_id, b.number) == batch;
                let size = self.waiting.iter().find(|b| is_it(b));
                let size = size.map_or(0, |b| b.object.len());
                self.no_room.insert(batch.0, size);
                self.waiting.retain(|b| !is_it(b));
                batch
            } else if let Some(batch) = stalled.or(any) {
                self.pending.remove(&batch);
                if let Some(link) = self.held.remove(&batch) {
                    self.refetched.entry(batch).or_insert((link.hash, false));
                }
                batch
            } else {
                break;
            };
            self.lower_fetched(device_id, number);
            self.batches_due = true;
        }
    }

    /// Batch `number` of `device_id` is to be fetched again: the fetched vector goes below it,
    /// unless it is processed. The relay may have deleted a processed batch, and refuses a
    /// `fetchBatches` that asks for one, whatever else it asks for (8.4).
    fn lower_fetched(&mut self, device_id: DeviceId, number: u64) {
        let processed = self.processed.get(&device_id).copied().unwrap_or(0);
        let fetched = self.fetched.entry(device_id).or_insert(0);
        *fetched = (*fetched).min(number.saturating_sub(1)).max(processed);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    use cairndb_crypto::{PrivateKeys, Seeds};

    use super::{Header, Pending, PendingTransaction};
    use crate::batch::{HEADER_LENGTH, MAX_SEALED_BATCH_BYTES};
    use crate::protocol::database::{DatabaseSync, Joining};
    use crate::protocol::message::{Body, DatabaseHeads};
    use crate::protocol::options::{MIN_CATCH_UP_MEMORY, SyncOptions};
    use crate::testing::Counter;

    const STALLED: [u8; 16] = [0xa1; 16];
    const OTHER: [u8; 16] = [0xb2; 16];

    fn sync() -> DatabaseSync {
        let random = Counter::new();
        let seeds = Seeds::generate(&random).unwrap();
        let options = SyncOptions {
            catch_up_memory: MIN_CATCH_UP_MEMORY,
            ..SyncOptions::default()
        };
        let joining = Joining {
            sync_id: [9; 16],
            identity: [1; 32],
            device: PrivateKeys::from_seeds(&seeds),
            target: BTreeMap::new(),
            added_by: None,
            added_before: None,
        };
        let mut sync = DatabaseSync::join(joining);
        sync.use_options(options);
        sync
    }

    /// The memory is full of one device id's batches, whose transactions the core held back:
    /// the fetch drops the highest of them and asks for the other device id's batches first.
    #[test]
    fn held_back_batches_give_way_to_the_ones_they_wait_for() {
        let mut sync = sync();
        for number in 1..=4 {
            let transaction = PendingTransaction {
                bytes: vec![0; MIN_CATCH_UP_MEMORY / 4],
                device_id: STALLED,
                last: number,
                refused: false,
            };
            let pending = Pending {
                transactions: vec![transaction],
            };
            sync.pending.insert((STALLED, number), pending);
        }
        sync.fetched.insert(STALLED, 4);
        sync.stalled.insert(STALLED);
        sync.relay = Some(DatabaseHeads {
            sync_id: [9; 16],
            batch_heads: BTreeMap::from([(STALLED, 9), (OTHER, 3)]),
            entry_heads: Vec::new(),
            reports: 0,
            snapshot: None,
        });
        assert_eq!(sync.room(), 0, "the memory is full");
        let (body, _) = sync.fetch_batches().expect("room was made");
        let Body::FetchBatches {
            since, max_bytes, ..
        } = body
        else {
            panic!("fetchBatches");
        };
        assert!(max_bytes > 0);
        assert_eq!(since[&STALLED], 9, "the stalled device id is left out");
        assert_eq!(since.get(&OTHER), None, "the other's batches come");
        assert!(
            !sync.pending.contains_key(&(STALLED, 4)),
            "the highest dropped"
        );
        assert!(sync.pending.contains_key(&(STALLED, 1)));
        assert_eq!(sync.fetched[&STALLED], 3, "and fetched again later");
    }

    /// A batch refused is not asked for again until the relay gives its heads again, however
    /// often the core takes in what waits: the relay would give the same one each time.
    #[test]
    fn a_batch_refused_is_not_fetched_again_at_once() {
        let mut sync = sync();
        let heads = DatabaseHeads {
            sync_id: [9; 16],
            batch_heads: BTreeMap::from([(OTHER, 3)]),
            entry_heads: Vec::new(),
            reports: 0,
            snapshot: None,
        };
        sync.on_heads(heads.clone(), true);
        assert!(sync.batches_due);
        // Too long.
        let mut bad = vec![0; MAX_SEALED_BATCH_BYTES + 1];
        let header = Header {
            suite: 1,
            sync_id: [9; 16],
            device_id: OTHER,
            number: 1,
            epoch: 1,
        };
        bad[..HEADER_LENGTH].copy_from_slice(&header.to_bytes());
        for _ in 0..2 {
            sync.fetch_batches().expect("a fetchBatches");
            sync.on_batches(vec![bad.clone()], false, 0, &mut Vec::new());
            assert!(sync.refused.contains(&OTHER));
            sync.applying = true;
            sync.applied(BTreeMap::new(), &[], &mut Vec::new());
            assert!(!sync.batches_due, "not at once");
            sync.on_heads(heads.clone(), true);
            assert!(sync.batches_due, "with the next heads");
        }
    }
}
