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
use cairndb_core::{Database, Result};
use cairndb_sync::device_list::Fingerprint;
use cairndb_sync::protocol::{AttachmentRef, ErrorCode, Notice, PendingAttachments, Status};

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
                if taken.is_err() {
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
            (Step::Head, BlobAnswer::Length { stored, size }) if size == length => {
                if stored > length {
                    // Not a blob any relay holds: tried again later.
                    self.upload_waits(address, Held::Refused, now);
                    return Ok(());
                }
                stored
            }
            // Another device started the blob with other bytes: deleted once, then sent
            // again.
            (Step::Head, BlobAnswer::Length { .. })
            | (
                Step::Put(_),
                BlobAnswer::Refused(ErrorCode::Malformed | ErrorCode::AddressMismatch),
            ) => {
                if replaced {
                    self.not_uploaded(db, &address, ErrorCode::AddressMismatch, now)?;
                    return Ok(());
                }
                self.upload_request(address, length, true, requests, Blob::Delete, now);
                return Ok(());
            }
            (Step::Head | Step::Delete, BlobAnswer::Refused(ErrorCode::BlobNotFound))
            | (Step::Delete, BlobAnswer::Done) => 0,
            (Step::Put(from), BlobAnswer::Stored(stored)) if stored > from && stored <= length => {
                stored
            }
            (Step::Put(_), BlobAnswer::Refused(code @ ErrorCode::TooLarge)) => {
                self.transfers.schedule.failed(Candidate::Upload);
                self.transfers.retries.too_large(address);
                let attachments = shown(db, &address)?;
                self.transfers.notice(Notice::AttachmentNotUploaded {
                    attachments,
                    reason: code.name(),
                });
                return Ok(());
            }
            (Step::Put(_), BlobAnswer::Refused(code @ ErrorCode::QuotaExceeded))
            | (Step::Delete, BlobAnswer::Refused(code)) => {
                self.not_uploaded(db, &address, code, now)?;
                return Ok(());
            }
            (Step::Delete, BlobAnswer::Marked) => {
                self.not_uploaded(db, &address, ErrorCode::Conflict, now)?;
                return Ok(());
            }
            (_, answer) => {
                let held = match answer {
                    BlobAnswer::Failed => Held::All,
                    BlobAnswer::Refused(code) if downloading::of_the_relay(code) => Held::All,
                    _ => Held::Refused,
                };
                self.upload_waits(address, held, now);
                return Ok(());
            }
        };
        if part_sent || stored == length {
            self.transfers.retries.gained();
        }
        if stored == length {
            self.transfers.retries.over(&address);
            return core::uploaded(db, &address);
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
        let mut bytes = Vec::new();
        core::read(db, &address, stored, &mut bytes)?;
        if bytes.is_empty() {
            // The device store no longer holds it (dropped meanwhile): nothing to send.
            self.upload_waits(address, Held::Alone, now);
            return Ok(());
        }
        bytes.truncate(MAX_PART_BYTES);
        let blob = Blob::PutPart {
            offset: stored,
            size: length,
            bytes,
        };
        self.upload_request(address, length, replaced, requests, blob, now);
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

    /// An upload the relay refused: the content is kept, the app hears of it, and it is tried
    /// again after `retryLater`; past the quota, every upload waits.
    fn not_uploaded(
        &mut self,
        db: &Database,
        address: &[u8; 32],
        reason: ErrorCode,
        now: u64,
    ) -> Result<()> {
        let attachments = shown(db, address)?;
        self.transfers.notice(Notice::AttachmentNotUploaded {
            attachments,
            reason: reason.name(),
        });
        let held = if reason == ErrorCode::QuotaExceeded {
            Held::All
        } else {
            Held::Refused
        };
        self.upload_waits(*address, held, now);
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

/// The attachments records show with the content at `address`.
fn shown(db: &Database, address: &[u8; 32]) -> Result<Vec<AttachmentRef>> {
    Ok(core::shown_at(db, address)?
        .into_iter()
        .map(|(collection, key, id)| AttachmentRef::new(collection, key, id))
        .collect())
}
