//! Attachment content through the relay (`spec/sync.md` section 7.10), with the
//! `attachments` feature: uploads of the content this device put, resumed from the bytes the
//! relay holds, and downloads of the content reads ask for, checked against their address
//! before any read opens them; and deletions of the content no record can show again.
//!
//! One transfer runs at a time, beside the machine's messages and never holding them back:
//! records sync at once, and a large file does not wait for batches nor batches for it.
//! Which goes next, and where each download is, `schedule` says. Each request carries at most
//! 1 MiB, so memory holds one part. Downloads are run in `downloading`, what the option
//! `attachmentDownload` asks for is found in `fetching`, and deletions are in `deleting`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use cairndb_core::attachments::{self as core, MAX_PART_BYTES};
use cairndb_core::{Database, ErrorKind, Result};
use cairndb_sync::device_list::Fingerprint;
use cairndb_sync::protocol::{
    AttachmentRef, ChangeKind, DatabaseSync, ErrorCode, Event, NotUploaded, Notice,
    PendingAttachments, Status,
};

mod deleting;
mod downloading;
mod fetching;
mod retries;
mod schedule;
#[cfg(test)]
mod schedule_check;

use schedule::{Able, Candidate, Schedule, Stream};

use super::actions::Pending;
use super::host::SyncHost;
use super::transport::{Blob, BlobAnswer, BlobRequest};

/// A download may take one request per 64 KiB of the stream, and 16 more, before it is left
/// for later (`spec/sync.md` section 4.1), so a store that answers a few bytes at a time
/// cannot keep the device busy.
const BYTES_PER_REQUEST: u64 = 64 << 10;
const MORE_REQUESTS: u64 = 16;

/// The transfers one host call tries to start: each that needs no request, or that the storage
/// keeps from starting, makes way for the next, and the next call goes on.
const TRIES_PER_CALL: usize = 16;

/// What the transfers keep between calls.
#[derive(Debug, Default)]
pub(super) struct Transfers {
    /// The transfer whose request is out, and the request's id.
    current: Option<(u64, Job)>,
    /// When the request out is forgotten if it has no answer.
    deadline: Option<u64>,
    /// The streams to download, and which transfer is next.
    schedule: Schedule,
    /// A step failed (the storage, say): the host is called again then, whatever else waits.
    again_at: Option<u64>,
    /// No upload starts before this time, after one could not reach the relay, the quota was
    /// passed, or the relay refused many in a row.
    uploads_at: Option<u64>,
    /// Uploads that failed or were refused.
    retries: retries::Retries,
    /// An upload that yielded to a download: its address, the requests it made and whether it
    /// deleted another device's blob, kept for when it goes on.
    yielded: Option<([u8; 32], u64, bool)>,
    /// The last download's request did not reach the relay: reads say `offline` until a
    /// download's request is answered.
    unreached: bool,
    /// The last write of each device id's highest stable batch, as the machine last said;
    /// `None` while it has not, or while a current device's report shows a quarantine.
    stable: Option<BTreeMap<[u8; 16], u64>>,
    /// Stability moved, or the keys changed, since dropped content was last looked for.
    drops_due: bool,
    /// A look for dropped content under way, and where it goes on.
    drops_scan: Option<deleting::Scan>,
    /// The device keys dropped content was last looked for under: content whose deletion was
    /// asked under other keys is asked again (`spec/sync.md` section 7.10).
    drops_keys: Option<Fingerprint>,
    /// Dropped content to delete from the relay, in order.
    drops: VecDeque<[u8; 32]>,
    /// Dropped content whose deletion failed: asked for again once no other is left.
    drops_failed: VecDeque<[u8; 32]>,
    /// No deletion starts before this time, after one failed.
    drops_at: Option<u64>,
    /// What the option `attachmentDownload` asks for.
    fetches: fetching::Fetches,
    /// Lives as long as the host: the core's reads say `downloading` only while it does.
    alive: Arc<()>,
    /// The notices of transfers (`spec/sync.md` section 15), until the app clears them.
    notices: Vec<Notice>,
    /// The uploads left, as of the host's last call.
    pending: PendingAttachments,
    /// The uploads the relay refused, or whose bytes are damaged or cannot be read, and that are
    /// not over: the attachments and the error's name, for the status of a leave that waits for
    /// them.
    refused: BTreeMap<[u8; 32], NotUploaded>,
}

impl Transfers {
    /// When a transfer that failed may be tried again, if it waits for that.
    pub(super) fn wakes_at(&self) -> Option<u64> {
        // Not sooner after a failure, so that one that lasts does not call the host at once
        // again and again.
        if self.again_at.is_some() {
            return self.again_at;
        }
        [
            self.schedule.wakes_at(),
            self.uploads_at,
            self.drops_at,
            self.fetches.wakes_at(),
            self.deadline,
            self.retries.wakes_at(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The wait after a step that failed ends.
    pub(super) fn no_failure(&mut self) {
        self.again_at = None;
    }

    /// Sync starts again, or the app asks for an exchange: uploads refused as too large are
    /// tried again, and so is a transfer waiting after a failure.
    pub(super) fn try_again(&mut self) {
        self.retries.try_again();
        self.schedule.try_again();
        self.uploads_at = None;
        self.drops_at = None;
        self.fetches.look_again();
        self.unreached = false;
    }

    /// Adds what the transfers know to the machine's status: the uploads left and the
    /// notices.
    pub(super) fn add_to(&self, status: &mut Status) {
        status.pending_attachments = self.pending;
        status.notices.extend(self.notices.iter().cloned());
        if let Some(change) = &mut status.change
            && change.kind == ChangeKind::Leave
        {
            let mut by_reason: BTreeMap<&'static str, BTreeSet<AttachmentRef>> = BTreeMap::new();
            for refused in self.refused.values() {
                let attachments = refused.attachments.iter().cloned();
                by_reason
                    .entry(refused.reason)
                    .or_default()
                    .extend(attachments);
            }
            let by_reason = by_reason.into_iter();
            change.not_uploaded = by_reason
                .map(|(reason, attachments)| {
                    NotUploaded::new(attachments.into_iter().collect(), reason)
                })
                .collect();
        }
    }

    /// The app read the notices.
    pub(super) fn clear_notices(&mut self) {
        self.notices.clear();
    }

    /// Keeps `notice` until the app clears it, once: the same notice again adds nothing.
    /// The notice of the same kind and reason gains the attachments it lacks, so the status
    /// holds one notice for each, however many attachments it names.
    fn notice(&mut self, notice: Notice) {
        let (new, kind, reason) = match notice {
            Notice::AttachmentNotUploaded {
                attachments,
                reason,
            } => (attachments, true, reason),
            Notice::AttachmentNotDownloaded {
                attachments,
                reason,
            } => (attachments, false, reason),
            other => {
                if !self.notices.contains(&other) {
                    self.notices.push(other);
                }
                return;
            }
        };
        let open = self.notices.iter_mut().find_map(|n| match n {
            Notice::AttachmentNotUploaded {
                attachments,
                reason: r,
            } if kind && *r == reason => Some(attachments),
            Notice::AttachmentNotDownloaded {
                attachments,
                reason: r,
            } if !kind && *r == reason => Some(attachments),
            _ => None,
        });
        match open {
            Some(attachments) => {
                let mut all: BTreeSet<AttachmentRef> = attachments.drain(..).collect();
                all.extend(new);
                attachments.extend(all);
            }
            None if kind => self.notices.push(Notice::AttachmentNotUploaded {
                attachments: new,
                reason,
            }),
            None => self.notices.push(Notice::AttachmentNotDownloaded {
                attachments: new,
                reason,
            }),
        }
    }

    /// The requests out are dropped (the host is made again, or sync stops): nothing waits
    /// for them, and a late answer is ignored. Each counts as one that gained nothing, so that
    /// one that never ends does not go first after every stop.
    pub(super) fn forget_requests(&mut self) {
        self.deadline = None;
        match self.current.take() {
            Some((_, Job::Download { stream, .. })) => {
                self.schedule.forgotten(Candidate::Download(stream));
            }
            Some((_, Job::Upload { address, .. })) => {
                self.schedule.forgotten(Candidate::Upload);
                self.retries.failed(address, None);
            }
            Some((_, Job::Drop { address, .. })) => {
                self.schedule.forgotten(Candidate::Deletion);
                self.drops_failed.push_back(address);
            }
            None => {}
        }
    }
}

/// A transfer under way.
#[derive(Debug)]
pub(super) enum Job {
    /// Uploading the stream at `address`.
    Upload {
        address: [u8; 32],
        length: u64,
        step: Step,
        /// Whether a blob another device started with other bytes was deleted already, in
        /// this exchange: it is deleted once.
        replaced: bool,
        /// The `PutPart` requests so far, to stop at a relay that stores a few bytes at a time.
        requests: u64,
    },
    /// Deleting dropped content from the relay, asked under the device keys `keys`.
    Drop {
        address: [u8; 32],
        keys: Fingerprint,
    },
    /// Downloading a stream, at `offset`.
    Download {
        stream: Stream,
        offset: u64,
        /// The most bytes the request out asked for.
        asked: u64,
    },
}

/// The request out of an upload.
#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Head,
    /// The part from this offset.
    Put(u64),
    Delete,
}

impl Step {
    fn of(blob: &Blob) -> Self {
        match blob {
            Blob::Delete => Self::Delete,
            Blob::PutPart { offset, .. } => Self::Put(*offset),
            _ => Self::Head,
        }
    }
}

/// Which uploads wait after one failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    /// That one: the device could not go on with it, or the relay takes it too slowly.
    Alone,
    /// That one, and every other once the relay refused many different ones in a row.
    Refused,
    /// Every one: the relay could not be reached, or refuses each alike.
    All,
}

impl SyncHost {
    /// While this device waits to leave, tells the machine whether files still wait to be
    /// uploaded.
    pub(super) fn tell_uploads(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let sync = self.sync_id.and_then(|id| self.machine.database(&id));
        if sync.is_some_and(DatabaseSync::is_leaving) {
            self.tell_uploads_now(db, now)?;
        }
        Ok(())
    }

    /// Tells the machine whether files that a record shows wait to be uploaded, if that changed
    /// (`spec/sync.md` section 7.7). Those that no record shows any more are missed by nobody.
    pub(super) fn tell_uploads_now(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        let mut refused = BTreeMap::new();
        for (address, before) in &self.transfers.refused {
            let attachments = shown(db, address)?;
            if !attachments.is_empty() && core::uploading(db, address)? {
                refused.insert(*address, NotUploaded::new(attachments, before.reason));
            }
        }
        self.transfers.refused = refused;
        let wait = core::shown_to_upload(db)?;
        let sync = self.machine.database(&sync_id);
        if sync.is_none_or(|sync| sync.waits_for_uploads() == wait) {
            return Ok(());
        }
        self.handle(db, Event::Uploads { sync_id, wait }, now)
    }

    /// Starts the next transfer, if sync runs, none is out, and the relay can be reached. After
    /// a failure the host is called again at `retryLater`, so that nothing that waits is
    /// forgotten.
    pub(super) fn next_transfer(&mut self, db: &Database, now: u64) -> Result<()> {
        self.transfers.again_at = None;
        let started = self.start_next(db, now);
        if started.is_err() {
            self.transfer_again(now);
        }
        started
    }

    /// A step failed: the host is called again after `retryLater`.
    pub(super) fn transfer_again(&mut self, now: u64) {
        self.transfers.again_at = Some(self.later(now));
    }

    fn start_next(&mut self, db: &Database, now: u64) -> Result<()> {
        self.take_wanted(db)?;
        self.transfers.fetches.more = false;
        // Attachments a read found tampered since the database opened: once each.
        for address in core::take_tampered(db) {
            // Only the attachments whose own key and hash did not fit: another attachment may
            // name the same stream rightly.
            let attachments: Vec<AttachmentRef> = core::tampered_at(db, &address)?
                .into_iter()
                .map(|(collection, key, id)| AttachmentRef::new(collection, key, id))
                .collect();
            if attachments.is_empty() {
                continue;
            }
            self.transfers.notice(Notice::AttachmentNotDownloaded {
                attachments,
                reason: "tampered",
            });
        }
        let (streams, bytes) = core::upload_totals(db)?;
        self.transfers.pending = PendingAttachments::new(streams, bytes);
        // A request with no answer by its deadline is forgotten, as one that did not reach
        // the relay: its transfer is tried again after `retryLater`.
        if self.transfers.deadline.is_some_and(|at| at <= now)
            && let Some((id, job)) = self.transfers.current.take()
        {
            self.transfers.deadline = None;
            self.blobs.remove(&id);
            self.transfers.unreached = true;
            match job {
                Job::Download { stream, .. } => self.download_unreached(stream, now),
                Job::Upload { address, .. } => self.upload_waits(address, Held::All, now),
                Job::Drop { address, .. } => self.drop_waits(address, now),
            }
        }
        // A wait that is over is forgotten first, so the host's wake-up time moves on even
        // while a transfer is out or sync cannot run.
        self.transfers.schedule.time(now);
        self.transfers.fetches.time(now);
        self.transfers.retries.time(now);
        for at in [&mut self.transfers.uploads_at, &mut self.transfers.drops_at] {
            if at.is_some_and(|at| at <= now) {
                *at = None;
            }
        }
        let session = self
            .sync_id
            .is_some_and(|id| self.machine.session_token(&id).is_some());
        let can_run = self.started && session;
        let reachable = can_run && !self.transfers.unreached;
        core::set_reachable(db, reachable.then(|| Arc::downgrade(&self.transfers.alive)));
        if !can_run || self.transfers.current.is_some() {
            return Ok(());
        }
        self.start_first(db, now)
    }

    /// Starts the first transfer, in the order of the schedule, that has a request to make. One
    /// the storage keeps from starting makes way for the next; the first error is returned.
    fn start_first(&mut self, db: &Database, now: u64) -> Result<()> {
        let mut able = Able {
            deletions: true,
            uploads: true,
        };
        let mut looked = false;
        let mut failed = Ok(());
        for _ in 0..TRIES_PER_CALL {
            let mut next = self.transfers.schedule.next(able);
            // What the option wants and no look has found yet has its turn with the option's,
            // and with the oldest: what keeps failing does not keep it from being found.
            if !looked && (self.for_option(next) || self.transfers.schedule.oldest_is_next()) {
                looked = true;
                self.look_for_more(db, now);
                next = self.transfers.schedule.next(able);
            }
            let Some(candidate) = next else {
                self.transfers.fetches.more = self.look_goes_on(db);
                return failed;
            };
            let started = match candidate {
                Candidate::Download(stream) => self.next_part(db, stream, now),
                Candidate::Deletion => {
                    able.deletions = false;
                    self.next_drop(db, now)
                }
                Candidate::Upload => {
                    able.uploads = false;
                    self.next_upload(db, now)
                }
            };
            if self.transfers.current.is_some() {
                self.transfers.schedule.sent(candidate);
                return failed;
            }
            if let Err(error) = started
                && failed.is_ok()
            {
                failed = Err(error);
            }
        }
        self.transfers.fetches.more = true;
        failed
    }

    /// Whether `next` is a download only the option wants, or there is none.
    fn for_option(&self, next: Option<Candidate>) -> bool {
        match next {
            Some(Candidate::Download(stream)) => !self.transfers.schedule.read_waits(stream),
            Some(_) => false,
            None => true,
        }
    }

    /// Starts the next upload that does not wait, if any.
    fn next_upload(&mut self, db: &Database, now: u64) -> Result<()> {
        if self.transfers.uploads_at.is_some() {
            return Ok(());
        }
        // The first few are enough: one past those refused as too large or that failed.
        let known = self.transfers.retries.len();
        let uploads = core::to_upload(db, known + 1)?;
        if uploads.len() <= known {
            self.transfers.retries.keep(&uploads);
        }
        if let Some((address, length)) = self.transfers.retries.next(&uploads) {
            // An upload that yielded to a download goes on counting its requests.
            let (requests, replaced) = match self.transfers.yielded.take() {
                Some((at, requests, replaced)) if at == address => (requests, replaced),
                _ => (0, false),
            };
            self.upload_request(address, length, replaced, requests, Blob::Head, now);
        }
        Ok(())
    }

    /// The answer to a transfer's request.
    pub(super) fn transfer_answered(
        &mut self,
        db: &Database,
        id: u64,
        answer: BlobAnswer,
        now: u64,
    ) -> Result<()> {
        let Some((out, job)) = self.transfers.current.take() else {
            return Ok(());
        };
        if out != id {
            self.transfers.current = Some((out, job));
            return Ok(());
        }
        self.transfers.deadline = None;
        match job {
            Job::Download {
                stream,
                offset,
                asked,
            } => self.downloaded(db, stream, (offset, asked), answer, now),
            Job::Upload {
                address,
                length,
                step,
                replaced,
                requests,
            } => {
                let upload = (address, length, replaced, requests);
                let taken = self.uploaded(db, upload, step, answer, now);
                if taken.is_err() && !self.transfers.retries.waits(&address) {
                    // The storage failed: not asked again at once, only to fail again.
                    self.upload_waits(address, Held::Alone, now);
                }
                taken
            }
            Job::Drop { address, keys } => self.drop_answered(db, address, keys, &answer, now),
        }
    }

    /// An upload's answer: the next part sent, the stream found whole at the relay, or the
    /// upload left for later.
    fn uploaded(
        &mut self,
        db: &Database,
        (address, length, replaced, requests): ([u8; 32], u64, bool, u64),
        step: Step,
        answer: BlobAnswer,
        now: u64,
    ) -> Result<()> {
        let part_sent = matches!(step, Step::Put(_));
        let stored = match (step, answer) {
            // The relay was too busy to delete it before: nothing is sent until it did.
            (Step::Head, BlobAnswer::Length { stored, size })
                if (stored, size) != (length, length)
                    && self.transfers.retries.owes_deletion(&address) =>
            {
                self.upload_request(address, length, true, requests, Blob::Delete, now);
                return Ok(());
            }
            (Step::Head, BlobAnswer::Length { stored, size }) if size == length => {
                if stored > length {
                    // Not a blob any relay holds: tried again later.
                    self.upload_waits(address, Held::Refused, now);
                    return Ok(());
                }
                stored
            }
            // Another device started the blob with other bytes, or the bytes here are damaged. In
            // the first case it is deleted once, then sent again.
            (Step::Head, BlobAnswer::Length { .. })
            | (
                Step::Put(_),
                BlobAnswer::Refused(ErrorCode::Malformed | ErrorCode::AddressMismatch),
            ) => {
                if part_sent && !stored_fits(db, &address) {
                    return self.upload_is_damaged(db, address);
                }
                if replaced || !self.transfers.retries.may_start_again(address) {
                    return self.relay_is_wrong(db, address, ErrorCode::AddressMismatch, now);
                }
                self.upload_request(address, length, true, requests, Blob::Delete, now);
                return Ok(());
            }
            (Step::Head | Step::Delete, BlobAnswer::Refused(ErrorCode::BlobNotFound))
            | (Step::Delete, BlobAnswer::Done) => {
                self.transfers.retries.holds_nothing(&address);
                0
            }
            (Step::Put(from), BlobAnswer::Stored(stored)) if stored > from && stored <= length => {
                stored
            }
            (Step::Put(_), BlobAnswer::Refused(code @ ErrorCode::TooLarge)) => {
                self.transfers.schedule.failed(Candidate::Upload);
                self.transfers.retries.too_large(address);
                return self.not_uploaded(db, &address, code.name());
            }
            (Step::Put(_), BlobAnswer::Refused(code @ ErrorCode::QuotaExceeded)) => {
                return self.quota_exceeded(db, address, code, now);
            }
            (Step::Delete, BlobAnswer::Refused(code)) if !downloading::of_the_relay(code) => {
                return self.relay_is_wrong(db, address, code, now);
            }
            (Step::Delete, BlobAnswer::Marked) => {
                return self.relay_is_wrong(db, address, ErrorCode::Conflict, now);
            }
            (_, answer) => {
                self.upload_waits(address, held_by(&answer), now);
                return Ok(());
            }
        };
        if !part_sent && self.transfers.retries.lost(&address, stored) {
            // Sending the bytes again as fast as the relay loses them would never end.
            self.upload_waits_longer(address, now);
            return Ok(());
        }
        if part_sent {
            self.transfers.retries.took(address, stored);
        }
        if part_sent || stored == length {
            self.transfers.retries.gained();
        }
        if stored == length {
            return self.relay_holds(db, (address, length), part_sent);
        }
        // A relay that stores a few bytes at a time is left for later.
        let requests = requests + 1;
        if requests > length / BYTES_PER_REQUEST + MORE_REQUESTS {
            self.upload_waits(address, Held::Alone, now);
            return Ok(());
        }
        self.take_wanted(db)?;
        let uploads = Able {
            deletions: false,
            uploads: true,
        };
        if part_sent && self.transfers.schedule.next(uploads) != Some(Candidate::Upload) {
            // Another goes first, a read's download say, and this upload goes on from what the
            // relay holds at its next turn, still counting its requests. Not before it sent a
            // part: every turn gains some.
            self.transfers.yielded = Some((address, requests, replaced));
            return Ok(());
        }
        let Some(bytes) = self.part_to_send(db, address, stored)? else {
            self.upload_waits(address, Held::Alone, now);
            return Ok(());
        };
        let blob = Blob::PutPart {
            offset: stored,
            size: length,
            bytes,
        };
        self.upload_request(address, length, replaced, requests, blob, now);
        Ok(())
    }

    /// The part of the upload at `address` from `offset`, or `None` when the storage no longer
    /// holds it.
    fn part_to_send(
        &mut self,
        db: &Database,
        address: [u8; 32],
        offset: u64,
    ) -> Result<Option<Vec<u8>>> {
        let mut bytes = Vec::new();
        let read = core::read(db, &address, offset, &mut bytes);
        if read.is_err() || bytes.is_empty() {
            self.could_not_read(db, address, offset)?;
            return read.map(|()| None);
        }
        if self.transfers.retries.could_read(&address, offset) {
            // Not named as unreadable any more; what the relay said of it stays.
            let unreadable = ErrorKind::Storage.name();
            self.transfers
                .refused
                .retain(|at, refused| *at != address || refused.reason != unreadable);
        }
        bytes.truncate(MAX_PART_BYTES);
        Ok(Some(bytes))
    }

    /// The relay says it holds the upload `stream` whole; `sent` if this device just sent its end.
    fn relay_holds(&mut self, db: &Database, stream: Stream, sent: bool) -> Result<()> {
        let (address, length) = stream;
        // A storage that cannot say is not taken to hold it: the relay's copy may be the only one.
        let fits = sent
            || match core::check_stored(db, &address) {
                // It left use meanwhile.
                Err(e) if e.kind() == ErrorKind::NotFound => true,
                Err(error) => {
                    // Named if that lasts; the caller tries it again later.
                    self.could_not_read(db, address, length)?;
                    return Err(error);
                }
                Ok(fits) => fits,
            };
        if fits {
            self.transfers.retries.over(&address);
            return core::uploaded(db, &address);
        }
        // This device's bytes are damaged: good ones are fetched, and these stay until they came.
        self.transfers.schedule.failed(Candidate::Upload);
        self.transfers.retries.damaged(address);
        self.transfers.schedule.option_wants(stream);
        Ok(())
    }

    /// An upload that failed or was refused is tried again after `retryLater`, behind every
    /// other; `held` says whether the others wait as long.
    fn upload_waits(&mut self, address: [u8; 32], held: Held, now: u64) {
        self.transfers.schedule.failed(Candidate::Upload);
        let at = self.later(now);
        let retries = &mut self.transfers.retries;
        retries.failed(address, Some(at));
        let all = match held {
            Held::Alone => false,
            Held::Refused => retries.refused(address),
            Held::All => {
                retries.gained();
                true
            }
        };
        if all {
            self.transfers.uploads_at = Some(at);
        }
    }

    /// The relay refused content past the quota: it is kept, the app hears of it, and every
    /// upload waits `retryLater`.
    fn quota_exceeded(
        &mut self,
        db: &Database,
        address: [u8; 32],
        code: ErrorCode,
        now: u64,
    ) -> Result<()> {
        self.not_uploaded(db, &address, code.name())?;
        self.upload_waits(address, Held::All, now);
        Ok(())
    }

    /// The relay refused content that is right, sent whole, or keeps other bytes at its address:
    /// the content is kept, the app hears of it, and it is tried again later, and later each time.
    fn relay_is_wrong(
        &mut self,
        db: &Database,
        address: [u8; 32],
        code: ErrorCode,
        now: u64,
    ) -> Result<()> {
        self.upload_waits_longer(address, now);
        self.not_uploaded(db, &address, code.name())
    }

    /// The upload at `address` waits `retryLater`, then twice as long each time, with no
    /// longest. Neither the app asking for an exchange nor sync that starts again ends the wait:
    /// each try may cost the traffic of the whole content.
    fn upload_waits_longer(&mut self, address: [u8; 32], now: u64) {
        let times = self.transfers.retries.wrong(address);
        self.upload_waits(address, Held::Refused, now);
        let wait = downloading::doubled(self.options.retry_later, times);
        let at = now.saturating_add(wait);
        self.transfers.retries.keep_waiting(address, at);
    }

    /// The bytes this device holds are not the content they were: they are not sent again while
    /// the database is open. They stay, and the app hears of it.
    fn upload_is_damaged(&mut self, db: &Database, address: [u8; 32]) -> Result<()> {
        self.transfers.schedule.failed(Candidate::Upload);
        self.transfers.retries.damaged(address);
        self.not_uploaded(db, &address, "tampered")
    }

    /// This device could not read the upload at `address` from `offset`: once that failed a few
    /// times in a row, the app hears of it. It is tried again all the same.
    fn could_not_read(&mut self, db: &Database, address: [u8; 32], offset: u64) -> Result<()> {
        if self.transfers.retries.could_not_read(address, offset) {
            return self.not_uploaded(db, &address, ErrorKind::Storage.name());
        }
        Ok(())
    }

    /// Tells the app of the attachments whose content at `address` was not uploaded.
    fn not_uploaded(
        &mut self,
        db: &Database,
        address: &[u8; 32],
        reason: &'static str,
    ) -> Result<()> {
        let attachments = shown(db, address)?;
        let refused = NotUploaded::new(attachments.clone(), reason);
        self.transfers.refused.insert(*address, refused);
        self.transfers.notice(Notice::AttachmentNotUploaded {
            attachments,
            reason,
        });
        Ok(())
    }

    /// `retryLater` from now.
    fn later(&self, now: u64) -> u64 {
        now.saturating_add(self.options.retry_later)
    }

    fn upload_request(
        &mut self,
        address: [u8; 32],
        length: u64,
        replaced: bool,
        requests: u64,
        blob: Blob,
        now: u64,
    ) {
        let job = Job::Upload {
            address,
            length,
            step: Step::of(&blob),
            replaced,
            requests,
        };
        self.transfer_request(address, blob, job, now);
    }

    /// Hands a transfer's request to the transport, as the transfer out. With no session to
    /// carry it, a download stays in the queue; an upload is found again.
    fn transfer_request(&mut self, address: [u8; 32], blob: Blob, job: Job, now: u64) {
        let (Some(sync_id), Some(token)) = (
            self.sync_id,
            self.sync_id.and_then(|id| self.machine.session_token(&id)),
        ) else {
            return;
        };
        let id = self.next_blob;
        self.next_blob += 1;
        self.blobs.insert(id, Pending::Transfer);
        self.transfers.current = Some((id, job));
        self.transfers.deadline = Some(now.saturating_add(self.options.transfer_timeout));
        self.transport.blob(BlobRequest {
            id,
            token,
            sync_id,
            address,
            blob,
        });
    }
}

/// Which uploads wait after `answer`, which says nothing about the bytes of the one it is for.
fn held_by(answer: &BlobAnswer) -> Held {
    match answer {
        BlobAnswer::Failed => Held::All,
        BlobAnswer::Refused(code) if downloading::of_the_relay(*code) => Held::All,
        _ => Held::Refused,
    }
}

/// Whether the bytes this device holds of an upload the relay refused are what its address says.
/// When the storage cannot say, the relay is taken to be wrong, whose wait ends.
fn stored_fits(db: &Database, address: &[u8; 32]) -> bool {
    core::check_stored(db, address).unwrap_or(true)
}

/// The attachments records show with the content at `address`.
fn shown(db: &Database, address: &[u8; 32]) -> Result<Vec<AttachmentRef>> {
    Ok(core::shown_at(db, address)?
        .into_iter()
        .map(|(collection, key, id)| AttachmentRef::new(collection, key, id))
        .collect())
}
