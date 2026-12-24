//! Reports in the protocol (`spec/sync.md` section 8.1): making and sending this device's,
//! taking in the other devices', and what they lead to: heads to ask for (6.8), batch hashes
//! that disagree, this device's id refused by another (7.9), grants owed to devices that lack
//! a key (6.5, "Grants"), and stability from the latest and the latest settled report of each
//! device (8.2).

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{RandomSource, make_grant};

use super::DatabaseSync;
use crate::SendError;
use crate::batch::Received;
use crate::device_list::{DeviceId, Fingerprint, Hash, Kind};
use crate::error::Error;
use crate::protocol::codes::ErrorCode;
use crate::protocol::events::{Action, NewKeysReason};
use crate::protocol::status::Notice;
use crate::report::{Content, Report, ReportHeader, Stability, devices_of, is_usable, stability};

/// The least time between two reports when something waits for the next one
/// ([`DatabaseSync::next_report_at`]); a shorter report interval counts instead.
const SOON: u64 = 60 * 1000;
/// The most reports kept waiting for a key or for their device's entry: one per device, the
/// latest. 64 reports of at most 64 KiB each.
const MAX_WAITING_REPORTS: usize = 64;
/// The most heads named by reports and not held that are asked for at once (6.8).
const MAX_WANTED_HEADS: usize = 256;
/// The exchanges a head named by a report is asked for before `forkSuspected` (6.8).
const WANTED_EXCHANGES: u64 = 3;
/// The exchanges in a row without the current epoch's key, its lack reported, after which a
/// device adds a `rotate` (6.5): each at least [`SOON`] after the one before, so that a device
/// online has the time to read the report and give the key.
const KEYLESS_EXCHANGES: u64 = 3;
/// The least time between two such rotations of this device: two devices whose grants the
/// relay refuses would otherwise start epochs in turn without end.
const KEYLESS_ROTATION_EVERY: u64 = 60 * 60 * 1000;
/// The most grants remembered as given to devices whose reports lacked a key; beyond, they are
/// forgotten and may be given again.
const MAX_GRANTED: usize = 4_096;
/// The most keys of void epoch entries one report asks for (8.1).
const MAX_MISSING_VOID: usize = 16;
/// How often one other device's `refused` can make this device ask for new keys: once a day.
/// A device that keeps refusing every new id this device takes cannot make it change keys
/// without end; a copy that is really made is still caught by the next day.
const REFUSED_KEYS_EVERY: u64 = 24 * 60 * 60 * 1000;

/// What a database holds of reports: its own sequence and timing, and the other devices'.
#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
pub(super) struct Reports {
    /// The sequence of the last report made.
    pub(super) sequence: u64,
    /// When the last report was sent or given up; none before the first.
    pub(super) last_made: Option<u64>,
    /// Whether batches were taken in or own batches acknowledged since the last report.
    pub(super) wanted: bool,
    /// The transactions and sealed bytes of the batches taken in or sealed since the last
    /// report.
    pub(super) unreported: (u64, u64),
    /// What a report may say of batches while this device goes on writing: see [`Claim`].
    pub(super) claim: Option<Claim>,
    /// A sealed report to send, with the current epoch it was sealed in.
    ready: Option<Vec<u8>>,
    ready_epoch: Option<crate::device_list::Epoch>,
    /// The report sent and not answered: kept with the caller once the relay has it.
    sent: Option<Vec<u8>>,
    /// What the last report the relay has says: what this device goes by again when the one
    /// after it is lost or refused.
    stored: Option<Content>,
    /// The last report was lost on its way, so the next goes [`SOON`] after it.
    lost: bool,
    /// The relay's report counter when the reports last fetched were asked for.
    counter: Option<u64>,
    /// The counter when the reports in flight were asked for: `counter` once they come.
    asked: Option<u64>,
    /// Not before this time are the reports asked for again (a refusal); 0 when free.
    pub(super) after: u64,
    /// Whether the reports are to be fetched.
    pub(super) due: bool,
    /// Whether the core has said what it holds ([`Event::CoreState`](crate::protocol::Event::CoreState)):
    /// no report goes before, since it would say this device refuses no ids.
    pub(super) core_known: bool,
    /// The latest report read from each device.
    pub(super) latest: BTreeMap<Fingerprint, Content>,
    /// The latest settled report of each device, this device's own included (8.2). Kept in
    /// memory: after a restart, a device's latest report is judged again.
    settled: BTreeMap<Fingerprint, Content>,
    /// This device's own latest report, as made.
    pub(super) own: Option<Content>,
    /// Reports that wait for a key of their epoch, or for their device's entry: the latest of
    /// each device.
    waiting: BTreeMap<Fingerprint, Vec<u8>>,
    /// The exchanges ended in a row without the current epoch's key (6.5).
    pub(super) keyless_exchanges: u64,
    /// When the device asks the relay again for that key; 0 when it has it.
    keyless_after: u64,
    /// That time has passed: the next exchange counts.
    keyless_due: bool,
    /// How many keys of void epoch entries the reports so far asked for: the next asks for those
    /// after them, so a removed device cannot hide the one needed behind others it signed.
    void_asked: usize,
    /// Exchanges that ended with a batch waiting for a key no current device holds.
    lost_key_exchanges: u64,
    /// When this device last added a `rotate` because of them.
    keyless_rotation: Option<u64>,
    /// Heads named by reports and not held: the report's device, and the exchanges ended since.
    wanted_heads: BTreeMap<Hash, (Fingerprint, u64)>,
    /// Grants owed to devices whose reports said they lack a key: recipient, epoch, key check.
    pub(super) owed: BTreeSet<(Fingerprint, u32, [u8; 32])>,
    /// Grants already given for such reports.
    granted: BTreeSet<(Fingerprint, u32, [u8; 32])>,
    /// The time of the first report that held each removed device's removal, read from its
    /// remover or made by this device (section 15).
    pub(super) removed_at: BTreeMap<Fingerprint, u64>,
    /// When each device's `refused` last made this device ask for new keys.
    forced_keys: BTreeMap<Fingerprint, u64>,
    /// The time of the last reports read from the relay.
    now: u64,
    /// The kept reports are being read again at a restart: they force no new keys, since that
    /// would happen again at every restart; the next report from the relay still can.
    restoring: bool,
    /// A last change of keys dated ahead of the clock, and when this run first read a report
    /// while it was the last: the day is counted from then.
    clock_behind_since: Option<(u64, u64)>,
    /// What the core said it holds ([`Event::CoreState`](crate::protocol::Event::CoreState)).
    pub(super) schema: u64,
    pub(super) quarantined: u64,
    pub(super) refused: Vec<DeviceId>,
}

/// What this device held, and its list's heads, when it had sealed every transaction it had made:
/// each made later has seen all of it. Once the relay has the own batches it names, a report may
/// say it, though newer transactions wait (8.1): a device that writes without pause has no
/// moment at which nothing waits.
#[derive(Debug)]
pub(super) struct Claim {
    held: BTreeMap<DeviceId, (u64, Hash)>,
    heads: Vec<Hash>,
}

impl Reports {
    /// The latest report read from `device`.
    pub(super) fn latest(&self, device: &Fingerprint) -> Option<&Content> {
        self.latest.get(device)
    }

    /// This device started a new epoch: a report sealed and not sent is dropped, and made
    /// again under the new epoch. Its sequence was kept, so the next one is higher.
    pub(super) fn epoch_started(&mut self) {
        if self.ready.take().is_some() {
            self.wanted = true;
        }
    }

    /// The list changed: a report sealed in another current epoch than `epoch` is dropped
    /// and made again, whichever device started the new one.
    pub(super) fn epoch_now(&mut self, epoch: Option<crate::device_list::Epoch>) {
        if self.ready.is_some() && self.ready_epoch != epoch {
            self.epoch_started();
        }
    }
}

impl DatabaseSync {
    /// The relay's report counter (7.4 step 4): the reports are fetched when it changed.
    pub(super) fn on_report_counter(&mut self, counter: u64) {
        if counter > 0 && self.reports.asked.or(self.reports.counter) != Some(counter) {
            self.reports.due = true;
        }
    }

    /// A `fetchReports` goes, for the counter the relay last gave.
    pub(super) fn reports_asked(&mut self) {
        self.reports.due = false;
        self.reports.asked = Some(self.relay.as_ref().map_or(0, |relay| relay.reports));
    }

    /// The reports asked for did not come (a refusal, or the connection closed): they are asked
    /// for again, not before `after`.
    pub(super) fn reports_not_fetched(&mut self, after: u64) {
        self.reports.after = after;
        self.reports.due |= self.reports.asked.take().is_some();
    }

    /// The wait after a refusal has passed: the reports are asked for.
    pub(super) fn reports_tick(&mut self, now: u64) {
        if now >= self.reports.after {
            self.reports.after = 0;
        }
    }

    /// The report to send, if one is made.
    pub(super) fn take_report(&mut self) -> Option<Vec<u8>> {
        let report = self.reports.ready.take()?;
        self.reports.sent = Some(report.clone());
        Some(report)
    }

    /// The relay has this device's report: it is kept, so that after a restart the device knows
    /// what it still has to report.
    pub(crate) fn report_stored(&mut self, out: &mut Vec<Action>) {
        if let Some(report) = self.reports.sent.take() {
            self.reports.stored = self.reports.own.clone();
            out.push(Action::StoreReport {
                sync_id: self.sync_id,
                report,
            });
        }
    }

    /// No reply came to the report sent, or one to try again later: another is made. The relay
    /// may have the one sent all the same; the next has a higher sequence.
    pub(super) fn report_lost(&mut self) {
        if self.reports.sent.is_some() {
            self.report_again();
            self.reports.lost = true;
        }
    }

    /// The report sent is taken as never made: this device compares with the last one the relay
    /// has.
    fn report_again(&mut self) {
        self.reports.sent = None;
        self.reports.own = self.reports.stored.clone();
        self.reports.wanted = true;
    }

    /// Every own transaction is sealed now: this is what the next report may say while newer
    /// ones wait. One a report that is due waits to send stays.
    pub(super) fn claim_held(&mut self, now: u64) {
        let is_due = self.next_report_at().is_some_and(|at| now >= at);
        if self.reports.claim.is_none() || !is_due {
            self.reports.claim = Some(self.claim_now());
        }
    }

    fn claim_now(&self) -> Claim {
        Claim {
            held: self.held_for_report(),
            heads: self.list.state().heads().iter().copied().collect(),
        }
    }

    /// What the report made now may say of batches. While own transactions wait to be sealed,
    /// it is no more than each of them has seen: the kept claim, or, for a device that lacks the
    /// current epoch's key and has none, what its last report said, or nothing. The heads name
    /// no batch, so they are those held.
    fn take_claim(&mut self) -> Claim {
        let is_acknowledged = self.is_claim_acknowledged();
        let kept = self.reports.claim.take();
        if self.own_batches_settled() {
            return self.claim_now();
        }
        match kept {
            Some(claim) if is_acknowledged => claim,
            _ => Claim {
                held: self
                    .reports
                    .own
                    .as_ref()
                    .map(|own| own.held.clone())
                    .unwrap_or_default(),
                heads: self.list.state().heads().iter().copied().collect(),
            },
        }
    }

    /// Whether the relay has every own batch the kept claim names.
    fn is_claim_acknowledged(&self) -> bool {
        self.reports.claim.as_ref().is_some_and(|claim| {
            self.unacked.iter().all(|batch| {
                claim
                    .held
                    .get(&batch.device_id())
                    .is_none_or(|(number, _)| batch.number() > *number)
            })
        })
    }

    /// The relay refused this device's report: another goes after the report interval, or
    /// sooner if a device waits for it. `conflict` says the relay holds a report with a sequence
    /// as high (8.1).
    pub(crate) fn report_refused(&mut self, code: ErrorCode) {
        self.report_again();
        self.set_error(code.name(), Some(code), None);
    }

    /// Whether what this device's last report says of its own state is no longer so: the newest
    /// schema version, the transactions quarantined, the ids refused, the list's heads, or
    /// whether it is leaving.
    /// A device that made none has only the lack of a key to tell: also of an earlier epoch's,
    /// which it may need to join, for a batch or a snapshot.
    fn reported_state_changed(&self) -> bool {
        let Some(own) = &self.reports.own else {
            return !self.missing_keys().is_empty();
        };
        own.schema != self.reports.schema
            || self.lacks_a_key_not_in(own)
            || own.quarantined != self.reports.quarantined
            || own.refused != self.reports.refused
            || own.leaving != self.is_leaving()
            || !own.heads.iter().eq(self.list.state().heads())
    }

    /// Whether the list has a current epoch and this device lacks its key: it can seal nothing
    /// until another device grants it (6.5).
    pub(super) fn lacks_the_current_key(&self) -> bool {
        self.list.state().epoch().is_some() && self.keys.current(&self.list).is_none()
    }

    /// Whether `own`, this device's last report, did not say of a key it lacks that it does. Of
    /// more void ones than a report names, one it named is enough.
    fn lacks_a_key_not_in(&self, own: &Content) -> bool {
        let is_new = |key: &(u32, [u8; 32])| !own.missing.contains(key);
        let void = self.missing_void_keys();
        self.missing_keys_that_count().iter().any(is_new)
            || if void.len() > MAX_MISSING_VOID {
                void.iter().all(is_new)
            } else {
                void.iter().any(is_new)
            }
    }

    /// Whether a device may still have a key for this one: it lacks the current epoch's, or its
    /// last report said that it lacks one. Each exchange then asks for the grants (7.4 step 1).
    pub(super) fn waits_for_a_key(&self) -> bool {
        self.lacks_the_current_key() || self.waits_for_a_reported_key()
    }

    /// The exchange ended: one more without the current epoch's key, once a report the relay
    /// has says that this device lacks one, or no report can (it holds no key at all).
    pub(super) fn count_keyless_exchange(&mut self, now: u64) {
        let reports = &self.reports;
        // The key of a void entry (6.5) does not count: it never serves to seal.
        let names_one =
            |(epoch, check): &(u32, [u8; 32])| self.list.epoch_key_checks(*epoch).contains(check);
        if !self.lacks_the_current_key() {
            self.reports.keyless_exchanges = 0;
            self.reports.keyless_after = 0;
        } else if (reports.keyless_after == 0 || reports.keyless_due)
            && (reports
                .stored
                .as_ref()
                .is_some_and(|r| r.missing.iter().any(names_one))
                || self.keys.newest(&self.list).is_none())
        {
            self.reports.keyless_exchanges += 1;
            self.reports.keyless_due = false;
            if self.reports.keyless_after == 0 {
                self.reports.keyless_after = now.saturating_add(SOON);
            }
        }
    }

    /// Advises a reset once a batch waited, at the end of three exchanges, for a key that every
    /// current device's report names as missing: only a removed device held it, and the recovery
    /// words open it (7.8).
    pub(super) fn count_lost_key_exchange(&mut self) {
        let void = self.missing_void_keys();
        let missing = self.all_missing_keys();
        // Of more than a report names, each was asked for in turn before one counts as lost.
        let in_turn = void.len() > MAX_MISSING_VOID;
        let earlier = self.own_earlier_keys();
        let current = self.list.state().current_device_ids().keys();
        let others: Vec<_> = current.filter(|d| !earlier.contains(d)).collect();
        let nobody_holds = |key: &(u32, [u8; 32])| {
            let mut reports = others.iter().filter_map(|d| self.reports.latest.get(*d));
            reports.all(|report| {
                let named = |key| report.missing.contains(key);
                named(key) || in_turn && void.contains(key) && void.iter().any(named)
            })
        };
        let is_lost = |epoch: u32| {
            let mut keys = missing.iter().filter(|(of, _)| *of == epoch).peekable();
            keys.peek().is_some() && keys.all(nobody_holds)
        };
        if missing.is_empty() {
            self.reports.lost_key_exchanges = 0;
        } else if in_turn && self.reports.void_asked < void.len() {
            // Some were not asked for yet.
        } else if self.epochs_waited_for().into_iter().any(is_lost) {
            self.reports.lost_key_exchanges += 1;
            if self.reports.lost_key_exchanges >= KEYLESS_EXCHANGES {
                self.notice(Notice::ResetAdvised);
            }
        }
    }

    /// When a device that waits for the current epoch's key asks the relay again, or starts an
    /// epoch of its own: nothing else may happen that would make it ask.
    pub(super) fn keyless_wakes_at(&self) -> Option<u64> {
        let reports = &self.reports;
        if reports.keyless_after == 0 || !self.lacks_the_current_key() {
            return None;
        }
        Some(match reports.keyless_rotation {
            Some(at) if reports.keyless_exchanges >= KEYLESS_EXCHANGES => reports
                .keyless_after
                .max(at.saturating_add(KEYLESS_ROTATION_EVERY)),
            _ => reports.keyless_after,
        })
    }

    /// The time to ask the relay again has passed: an exchange starts.
    pub(super) fn keyless_tick(&mut self, now: u64) {
        if self.keyless_wakes_at().is_some_and(|at| now >= at) {
            self.reports.keyless_after = now.saturating_add(SOON);
            self.reports.keyless_due = true;
            self.ask_for_heads();
        }
    }

    fn waits_for_a_reported_key(&self) -> bool {
        self.reports
            .own
            .as_ref()
            .is_some_and(|own| !own.missing.is_empty())
    }

    /// Whether no device gave the current epoch's key for three exchanges in a row: this device
    /// then starts an epoch of its own, which needs no old key, at most once an hour (6.5).
    pub(super) fn is_left_without_a_key(&self, now: u64) -> bool {
        self.reports.keyless_exchanges >= KEYLESS_EXCHANGES
            && self.lacks_the_current_key()
            && self
                .reports
                .keyless_rotation
                .is_none_or(|at| now < at || now - at >= KEYLESS_ROTATION_EVERY)
    }

    /// This device added a `rotate` for want of a key at `now`.
    pub(super) fn rotated_without_a_key(&mut self, now: u64) {
        self.reports.keyless_exchanges = 0;
        self.reports.keyless_rotation = Some(now);
    }

    /// Whether another device waits for this device's next report (8.1, "When"): what the last
    /// one said of its state changed; it lacked a key, which a device grants when a report says
    /// so; it has processed more of a removed device's batches, whose cut-off every current
    /// device must reach before anything new is stable (8.2); or as much came or was sent since
    /// as a snapshot is made for (8.4).
    fn report_is_waited_for(&self) -> bool {
        let Some(own) = &self.reports.own else {
            return false;
        };
        let (transactions, bytes) = self.reports.unreported;
        self.reported_state_changed()
            || self.waits_for_a_reported_key()
            || self.is_waited_for_by_a_leaving_device(own)
            || transactions > self.options.snapshot_transactions
            || bytes > self.options.snapshot_bytes
            || self.list.state().cutoffs().keys().any(|id| {
                self.processed.get(id).copied().unwrap_or(0)
                    > own.held.get(id).map_or(0, |(number, _)| *number)
            })
    }

    /// Whether a current device waits to leave until another says it holds what that one holds
    /// (7.7), and `own`, this device's last report, does not say so.
    fn is_waited_for_by_a_leaving_device(&self, own: &Content) -> bool {
        let current = self.list.state().current().iter();
        current
            .filter_map(|device| self.reports.latest(device))
            .any(|report| {
                report.leaving
                    && report.held.iter().any(|(id, (number, _))| {
                        own.held.get(id).is_none_or(|(held, _)| held < number)
                    })
            })
    }

    /// The earliest time of the next report, if there is anything to report: batches taken in
    /// or own batches acknowledged since the last one, or its state changed. It is the report
    /// interval after the last one, or [`SOON`] after it when a device waits for it. While more
    /// void keys are missing than a report names, there is always one to make: [`SOON`] until
    /// each was named once, since a device that holds one may have been offline then.
    pub(super) fn next_report_at(&self) -> Option<u64> {
        let void = self.missing_void_keys().len();
        let changed = self.reports.wanted || self.reported_state_changed();
        if !changed && void <= MAX_MISSING_VOID {
            return None;
        }
        let soon = changed || self.reports.void_asked < void;
        let Some(last) = self.reports.last_made else {
            return Some(0);
        };
        let interval = self.options.report_interval;
        let wait = if interval > SOON && (self.reports.lost || soon && self.report_is_waited_for())
        {
            SOON
        } else {
            interval
        };
        Some(last.saturating_add(wait))
    }

    /// Whether a report should be made now (8.1): its time has come, the exchange is over, and
    /// every own transaction is sealed and acknowledged, so `held` covers each one made; or
    /// those made before the kept claim are. A device that lacks the current epoch's key can seal
    /// nothing until its report says so: that report does not wait for its writes.
    fn report_is_due(&self, now: u64) -> bool {
        self.next_report_at().is_some_and(|at| now >= at)
            && self.reports.ready.is_none()
            && self.is_current_device()
            && self.lifecycle.is_settled()
            && self.nothing_due()
            && self.reports.core_known
            && !self.lifecycle.is_new_keys_needed()
            && !self.lifecycle.is_epoch_refused()
            && (self.own_batches_settled()
                || self.is_claim_acknowledged()
                || self.lacks_the_current_key())
    }

    /// When the database wants to be woken: to make a report, if one waits only for the interval,
    /// or to ask for reports again after a refusal. While an exchange goes on, its replies wake
    /// the database.
    pub(super) fn report_wakes_at(&self) -> Option<u64> {
        let make = self
            .reports
            .last_made
            .and_then(|_| self.next_report_at())
            .filter(|&at| self.report_is_due(at));
        let fetch = (self.reports.after > 0).then_some(self.reports.after);
        make.into_iter().chain(fetch).min()
    }

    /// Makes and seals a report if one is due, and the grants owed to devices that lack a key.
    ///
    /// # Errors
    ///
    /// The random source's error; what was due stays due.
    pub(super) fn make_reports_and_grants<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        self.give_owed_grants(random, out)?;
        if !self.report_is_due(now) {
            return Ok(());
        }
        let key = self
            .keys
            .current(&self.list)
            .or_else(|| self.keys.newest(&self.list))
            .map(|(epoch, key)| (epoch, key.clone()));
        let Some((epoch, key)) = key else {
            return Ok(());
        };
        let claim = self.take_claim();
        let sequence = self.reports.sequence.saturating_add(1).max(now);
        let content = Content {
            fingerprint: self.fingerprint,
            sequence,
            time: now,
            held: claim.held,
            heads: claim.heads.clone(),
            schema: self.reports.schema,
            quarantined: self.reports.quarantined,
            refused: self.reports.refused.clone(),
            missing: self.missing_keys(),
            leaving: self.is_leaving(),
        };
        self.reports.void_asked = match self.missing_void_keys().len() {
            0 => 0,
            _ => self.reports.void_asked.saturating_add(MAX_MISSING_VOID),
        };
        self.reports.own = Some(content.clone());
        let report = Report::sign(self.sync_id, epoch, content, &self.device, random)?;
        let report_key = self.keys.report_key(&key, epoch);
        match report.seal(&report_key, self.options.padding_minimum, random) {
            Ok(object) => {
                out.push(Action::ReportSequence {
                    sync_id: self.sync_id,
                    sequence,
                });
                self.reports.ready = Some(object);
                self.reports.ready_epoch = self.list.state().epoch();
            }
            // Too many device ids for 64 KiB: no report goes, the app is told, and sync goes
            // on without stability moving (8.1).
            Err(SendError::Refused(error)) => self.set_error(error.name(), None, None),
            Err(SendError::Random(error)) => return Err(error),
        }
        self.note_removals(self.fingerprint, &claim.heads, now);
        self.reports.sequence = sequence;
        self.reports.last_made = Some(now);
        self.reports.wanted = false;
        self.reports.lost = false;
        self.reports.unreported = (0, 0);
        Ok(())
    }

    /// `held` (8.1): for every device id, the top of the batch vector and that batch's hash;
    /// for this device's own ids, the last batch sealed.
    fn held_for_report(&self) -> BTreeMap<DeviceId, (u64, Hash)> {
        self.processed
            .iter()
            .filter(|&(_, &number)| number > 0)
            .filter_map(|(&id, &number)| Some((id, (number, self.batch_hash(id, number)?))))
            .collect()
    }

    /// The hash of batch `number` of `device_id`, if this device holds it or sealed it and
    /// still knows its hash, or the snapshot it started from names it.
    fn batch_hash(&self, device_id: DeviceId, number: u64) -> Option<Hash> {
        if let Some(chain) = self.chains.get(&device_id) {
            if chain.number == number {
                return Some(chain.hash);
            }
            if let Some(hash) = self.unacked_hash(device_id, number) {
                return Some(hash);
            }
        }
        self.held_hash(device_id, number)
    }

    /// The reports stability is computed from (8.2): for each current device, its latest
    /// settled report and its latest, those whose heads this device holds.
    fn reports_for_stability(&self) -> BTreeMap<Fingerprint, Vec<&Content>> {
        let state = self.list.state();
        state
            .current_device_ids()
            .keys()
            .map(|device| {
                let latest = if *device == self.fingerprint {
                    self.reports.own.as_ref()
                } else {
                    self.reports.latest.get(device)
                };
                let mut reports: Vec<&Content> = [self.reports.settled.get(device), latest]
                    .into_iter()
                    .flatten()
                    .filter(|content| is_usable(content, &self.list))
                    .collect();
                reports.dedup_by_key(|content| content.sequence);
                (*device, reports)
            })
            .collect()
    }

    /// Stability from the reports kept (8.2), without keeping which are settled.
    fn stability_of(
        &self,
        reports: &BTreeMap<Fingerprint, Vec<&Content>>,
    ) -> Stability<Fingerprint, DeviceId> {
        let (mut own_ids, cutoffs) = devices_of(self.list.state());
        own_ids.retain(|device, _| reports.contains_key(device));
        let held: BTreeMap<Fingerprint, Vec<BTreeMap<DeviceId, u64>>> = reports
            .iter()
            .map(|(device, reports)| {
                let numbers = reports.iter().copied().map(held_numbers).collect();
                (*device, numbers)
            })
            .collect();
        stability(&own_ids, &cutoffs, &held)
    }

    /// Stability as if the devices `without` were not in the list, with `held` of each other
    /// device's latest report settled that way, numbers only. Nothing of it is kept.
    pub(super) fn stability_without(
        &self,
        without: &BTreeSet<Fingerprint>,
    ) -> (
        Stability<Fingerprint, DeviceId>,
        BTreeMap<Fingerprint, BTreeMap<DeviceId, u64>>,
    ) {
        let mut reports = self.reports_for_stability();
        reports.retain(|device, _| !without.contains(device));
        let result = self.stability_of(&reports);
        let settled = latest_settled(&reports, &result)
            .map(|(device, content)| (device, held_numbers(content)))
            .collect();
        (result, settled)
    }

    /// Stability now (8.2), keeping each device's latest settled report.
    pub(super) fn stability_now(&mut self) -> Stability<Fingerprint, DeviceId> {
        let reports = self.reports_for_stability();
        let result = self.stability_of(&reports);
        let newly_settled: Vec<(Fingerprint, Content)> = latest_settled(&reports, &result)
            .map(|(device, content)| (device, content.clone()))
            .collect();
        self.reports.settled.extend(newly_settled);
        result
    }

    /// Whether a current device's latest settled report shows transactions quarantined.
    pub(super) fn settled_quarantined(&self) -> bool {
        let state = self.list.state();
        self.reports
            .settled
            .iter()
            .any(|(device, content)| state.is_current(device) && content.quarantined > 0)
    }

    /// `held` of each current device's latest settled report, numbers only.
    pub(super) fn latest_settled_held(&self) -> BTreeMap<Fingerprint, BTreeMap<DeviceId, u64>> {
        let state = self.list.state();
        self.reports
            .settled
            .iter()
            .filter(|(device, _)| state.is_current(device))
            .map(|(device, content)| (*device, held_numbers(content)))
            .collect()
    }

    /// The current devices with no settled report, which hold stability back (8.2,
    /// `blocksCompaction`).
    pub(super) fn blocking_compaction(&self) -> BTreeSet<Fingerprint> {
        let reports = self.reports_for_stability();
        let result = self.stability_of(&reports);
        self.list
            .state()
            .current_device_ids()
            .keys()
            .filter(|device| {
                !self.reports.settled.contains_key(*device)
                    && !result
                        .settled
                        .get(*device)
                        .is_some_and(|flags| flags.iter().any(|settled| *settled))
            })
            .copied()
            .collect()
    }

    /// Asks for an entry named as a head by `device`'s report or snapshot (6.8, 8.4).
    pub(super) fn want_head(&mut self, head: Hash, device: Fingerprint) {
        if self.reports.wanted_heads.len() < MAX_WANTED_HEADS
            || self.reports.wanted_heads.contains_key(&head)
        {
            self.reports.wanted_heads.entry(head).or_insert((device, 0));
            self.entries_due = true;
        }
    }

    /// `missing` (8.1): the epoch entries whose key this device lacks, by epoch and key check.
    /// Of the void ones only those of an epoch that something here waits to be opened with, and
    /// at most [`MAX_MISSING_VOID`], others with each report: a removed device can sign any
    /// number of them.
    pub(super) fn missing_keys(&self) -> Vec<(u32, [u8; 32])> {
        let mut missing = self.missing_keys_that_count();
        let void = self.missing_void_keys();
        let from = self.reports.void_asked.checked_rem(void.len()).unwrap_or(0);
        let in_turn = void.iter().cycle().skip(from);
        missing.extend(in_turn.take(MAX_MISSING_VOID.min(void.len())));
        missing.sort_unstable();
        missing
    }

    /// Every void epoch entry whose key this device lacks, of an epoch that something here
    /// waits to be opened with.
    fn missing_void_keys(&self) -> Vec<(u32, [u8; 32])> {
        let count = |epoch: u32| self.list.epoch_key_checks(epoch);
        self.epochs_waited_for()
            .into_iter()
            .flat_map(|epoch| {
                let checks = self.list.opening_key_checks(epoch).into_iter();
                checks.map(move |check| (epoch, check))
            })
            .filter(|(epoch, check)| !self.keys.holds_check(*epoch, check))
            .filter(|(epoch, check)| !count(*epoch).contains(check))
            .collect()
    }

    /// Every key this device lacks: those of [`missing_keys`](Self::missing_keys), and all the
    /// void ones at once.
    pub(super) fn all_missing_keys(&self) -> Vec<(u32, [u8; 32])> {
        let mut missing = self.missing_keys_that_count();
        missing.extend(self.missing_void_keys());
        missing
    }

    /// The epochs of what no key held opens: batches kept waiting, and a snapshot wanted.
    pub(super) fn epochs_waited_for(&self) -> BTreeSet<u32> {
        self.keyless_batches()
            .chain(self.snapshots.no_key)
            .collect()
    }

    /// The epoch entries that are not void whose key this device lacks.
    fn missing_keys_that_count(&self) -> Vec<(u32, [u8; 32])> {
        (1..=self.list.state().highest_epoch())
            .flat_map(|epoch| {
                self.list
                    .epoch_key_checks(epoch)
                    .into_iter()
                    .filter(move |check| !self.keys.holds_check(epoch, check))
                    .map(move |check| (epoch, check))
            })
            .collect()
    }

    /// Gives the grants owed to devices whose reports said they lack a key this device holds
    /// (6.5, "Grants"), in the outbox.
    pub(super) fn give_owed_grants<R: RandomSource + ?Sized>(
        &mut self,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if self.reports.owed.is_empty() || !self.is_current_device() {
            return Ok(());
        }
        let owed = std::mem::take(&mut self.reports.owed);
        let mut made = false;
        for (at, owed_grant) in owed.iter().enumerate() {
            let (recipient, epoch, check) = owed_grant;
            // Only to a device still current: it may have been removed since its report. Only a
            // key an epoch entry of the list names, and none to a device a refused removal of
            // this device's named (7.9).
            let (Some(key), Some(keys), true, true, false) = (
                self.keys.with_check(*epoch, check),
                self.list.public_keys(recipient),
                self.list.state().is_current(recipient),
                self.list.opening_key_checks(*epoch).contains(check),
                self.lifecycle.holds_for(recipient) || self.is_going(recipient),
            ) else {
                continue;
            };
            let grant = match make_grant(&self.sync_id, *epoch, key, keys, &self.device, random) {
                Ok(grant) => grant,
                Err(error) => {
                    // What was not given stays owed.
                    self.reports.owed.extend(owed.into_iter().skip(at));
                    if made {
                        self.keep_outbox(out);
                    }
                    return Err(error);
                }
            };
            self.outbox_grants.push_back(grant);
            if self.reports.granted.len() >= MAX_GRANTED {
                self.reports.granted.clear();
            }
            self.reports.granted.insert(*owed_grant);
            made = true;
        }
        if made {
            self.keep_outbox(out);
        }
        Ok(())
    }

    /// The relay's `reports`: each read with the checks of 8.1.
    pub(crate) fn on_reports(&mut self, reports: &[Vec<u8>], now: u64, out: &mut Vec<Action>) {
        self.reports.now = now;
        self.reports.counter = self.reports.asked.take().or(self.reports.counter);
        for report in reports {
            self.read_report(report, out);
        }
    }

    /// Reads one report: it is taken in, kept waiting (for its epoch's key, or for its device's
    /// entry), or ignored.
    fn read_report(&mut self, object: &[u8], out: &mut Vec<Action>) {
        let Ok(header) = ReportHeader::read(object) else {
            return;
        };
        if header.sync_id != self.sync_id || header.fingerprint == self.fingerprint {
            return;
        }
        if self
            .reports
            .latest
            .get(&header.fingerprint)
            .is_some_and(|latest| latest.sequence == header.sequence)
        {
            return; // read already
        }
        match Report::take_in(object, &self.keys, &self.list) {
            Ok(Received::Ready(report)) => {
                self.reports.waiting.remove(&header.fingerprint);
                self.report_read(&report, object, out);
            }
            Ok(Received::Waiting(_)) => {
                self.grants_due = true;
                self.keep_waiting_report(header.fingerprint, object);
            }
            // Not yet in the list: read again once its entry comes. A removed device's
            // reports are ignored.
            Err(Error::DeviceRemoved)
                if !self.list.state().removed().contains(&header.fingerprint) =>
            {
                self.entries_due = true;
                self.keep_waiting_report(header.fingerprint, object);
            }
            Err(_) => {
                self.reports.waiting.remove(&header.fingerprint);
            }
        }
    }

    fn keep_waiting_report(&mut self, device: Fingerprint, object: &[u8]) {
        if self.reports.waiting.len() < MAX_WAITING_REPORTS
            || self.reports.waiting.contains_key(&device)
        {
            self.reports.waiting.insert(device, object.to_vec());
        }
    }

    /// Reads again the reports that waited, after a key or an entry arrived.
    pub(super) fn retry_waiting_reports(&mut self, out: &mut Vec<Action>) {
        let waiting = std::mem::take(&mut self.reports.waiting);
        for object in waiting.values() {
            self.read_report(object, out);
        }
    }

    /// A report that passed its checks: its sequence against the last read from its device,
    /// then what it says.
    fn report_read(&mut self, report: &Report, object: &[u8], out: &mut Vec<Action>) {
        let content = report.content();
        let device = content.fingerprint;
        if let Some(latest) = self.reports.latest.get(&device)
            && content.sequence <= latest.sequence
        {
            if content.sequence < latest.sequence {
                // The relay serves an older report than one read before (8.1).
                self.notice(Notice::ForkSuspected { device });
            }
            return;
        }
        out.push(Action::StoreReport {
            sync_id: self.sync_id,
            report: object.to_vec(),
        });
        self.check_report(content);
        let held = content.held.iter().map(|(id, (number, _))| (*id, *number));
        self.compare_with_relay(device, held);
        self.note_removals(device, &content.heads, content.time);
        self.reports.latest.insert(device, content.clone());
        // Stability may have moved: snapshots and compaction are looked at again.
        self.snapshot_exchange_ended();
    }

    /// What a new report from a current device leads to (8.1, "What a device does").
    fn check_report(&mut self, content: &Content) {
        let device = content.fingerprint;
        // Heads it holds that this device lacks are asked for (6.8).
        for head in &content.heads {
            if self.list.entry(head).is_none() {
                self.want_head(*head, device);
            }
        }
        // A batch it holds under a number whose hash is not the one this device holds.
        let differs = content.held.iter().any(|(&id, &(number, hash))| {
            self.batch_hash(id, number).is_some_and(|ours| ours != hash)
        });
        if differs {
            self.notice(Notice::ForkSuspected { device });
        }
        // This device's own current id refused: another copy of it used those write numbers.
        let state = self.list.state();
        let own_current = state
            .current_device_ids()
            .get(&self.fingerprint)
            .is_some_and(|ids| ids.iter().any(|id| content.refused.contains(id)));
        let both_current = state.is_current(&self.fingerprint) && state.is_current(&device);
        let now = self.reports.now;
        // The last change of keys is known across a restart: the report sequence then, which
        // is at least the time in milliseconds (8.1), kept with the earlier keys.
        // A sequence ahead of the clock (the clock was ahead, then set back) counts as a change
        // made when this run first read a report: the change is held off a day from then.
        let recently = self.reports.restoring
            || self
                .reports
                .forced_keys
                .get(&device)
                .is_some_and(|&at| now < at.saturating_add(REFUSED_KEYS_EVERY))
            || self.lifecycle.last_key_change().is_some_and(|at| {
                let at = if at > now {
                    match self.reports.clock_behind_since {
                        Some((change, since)) if change == at => since,
                        _ => {
                            // A new change of keys, still ahead of the clock: counted from now.
                            self.reports.clock_behind_since = Some((at, now));
                            now
                        }
                    }
                } else {
                    at
                };
                now < at.saturating_add(REFUSED_KEYS_EVERY)
            });
        if own_current && !recently && self.lifecycle.is_settled() {
            self.reports.forced_keys.insert(device, now);
            self.needs_new_keys(NewKeysReason::Refused);
        }
        // Keys it lacks that this device holds are granted to it (6.5).
        if both_current {
            for &(epoch, check) in &content.missing {
                let owed = (device, epoch, check);
                if self.keys.holds_check(epoch, &check) && !self.reports.granted.contains(&owed) {
                    self.reports.owed.insert(owed);
                }
            }
        }
    }

    /// Notes `time` as the removal's time of each removed device that `remover` removed with a
    /// `removeDevice` its report's `heads` saw, unless one is noted already.
    fn note_removals(&mut self, remover: Fingerprint, heads: &[Hash], time: u64) {
        let state = self.list.state();
        let removals: Vec<(Fingerprint, Hash)> = self
            .list
            .entries()
            .filter_map(|entry| match &entry.body().kind {
                Kind::RemoveDevice { device, .. }
                    if entry.body().signer == remover
                        && state.removed().contains(device)
                        && !self.reports.removed_at.contains_key(device)
                        && !state.void().contains(&entry.hash()) =>
                {
                    Some((*device, entry.hash()))
                }
                _ => None,
            })
            .collect();
        if removals.is_empty() {
            return;
        }
        let seen = self.ancestors(heads);
        for (device, removal) in removals {
            if seen.contains(&removal) {
                self.reports.removed_at.insert(device, time);
            }
        }
    }

    /// The entries held that `heads` are or descend from (what they saw, 6.4).
    pub(super) fn ancestors(&self, heads: &[Hash]) -> BTreeSet<Hash> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<Hash> = heads.to_vec();
        while let Some(hash) = stack.pop() {
            if let Some(entry) = self.list.entry(&hash)
                && seen.insert(hash)
            {
                stack.extend(entry.body().parents.iter().copied());
            }
        }
        seen
    }

    /// The heads named by reports that are still not held, to ask for with `fetchEntries`.
    pub(super) fn wanted_heads(&self) -> impl Iterator<Item = Hash> + '_ {
        self.reports
            .wanted_heads
            .keys()
            .filter(|head| self.list.entry(head).is_none())
            .copied()
    }

    /// The exchange ended: heads that came are no longer wanted, and a head asked for through
    /// three exchanges without coming is `forkSuspected` with the report's device (6.8).
    pub(super) fn end_report_exchange(&mut self) {
        let mut suspected = Vec::new();
        let list = &self.list;
        self.reports
            .wanted_heads
            .retain(|head, (device, exchanges)| {
                if list.entry(head).is_some() {
                    return false;
                }
                *exchanges += 1;
                if *exchanges >= WANTED_EXCHANGES {
                    suspected.push(*device);
                    return false;
                }
                true
            });
        for device in suspected {
            self.notice(Notice::ForkSuspected { device });
        }
    }

    /// Reads the reports the device kept before a restart, so the sequence check holds across
    /// it (8.1).
    pub(super) fn restore_reports(&mut self, reports: &[Vec<u8>]) {
        let mut out = Vec::new();
        self.reports.restoring = true;
        for report in reports {
            let is_own = ReportHeader::read(report).is_ok_and(|header| {
                header.sync_id == self.sync_id && header.fingerprint == self.fingerprint
            });
            if !is_own {
                self.read_report(report, &mut out);
            } else if let Ok(Received::Ready(own)) = Report::take_in(report, &self.keys, &self.list)
            {
                self.reports.own = Some(own.content().clone());
                self.reports.stored = self.reports.own.clone();
            }
        }
        self.reports.restoring = false;
        // What this device took in, or sent, after its last report is still to be reported.
        let held = self.held_for_report();
        self.reports.wanted = match &self.reports.own {
            Some(own) => own.held != held,
            None => !held.is_empty(),
        };
        // Grants are owed for the reports read from the relay, not for these again at each
        // restart: a device that still lacks a key says so in its next report.
        self.reports.owed.clear();
    }
}

/// `held` of a report, numbers only.
fn held_numbers(content: &Content) -> BTreeMap<DeviceId, u64> {
    content.held.iter().map(|(id, (n, _))| (*id, *n)).collect()
}

/// Each device's latest report of `reports` that `result`, computed from them, shows settled.
fn latest_settled<'a>(
    reports: &'a BTreeMap<Fingerprint, Vec<&'a Content>>,
    result: &'a Stability<Fingerprint, DeviceId>,
) -> impl Iterator<Item = (Fingerprint, &'a Content)> {
    result.settled.iter().filter_map(|(device, flags)| {
        let latest = reports
            .get(device)?
            .iter()
            .zip(flags)
            .filter(|(_, settled)| **settled)
            .map(|(content, _)| *content)
            .max_by_key(|content| content.sequence)?;
        Some((*device, latest))
    })
}
