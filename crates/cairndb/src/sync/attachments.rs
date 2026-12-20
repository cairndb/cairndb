//! Attachment content through the relay (`spec/sync.md` section 7.10), with the
//! `attachments` feature: uploads of the content this device put, resumed from the bytes the
//! relay holds, and downloads of the content reads ask for, checked against their address
//! before any read opens them; and deletions of the content no record can show again.
//!
//! One transfer runs at a time, beside the machine's messages and never holding them back:
//! records sync at once, and a large file does not wait for batches nor batches for it.
//! Downloads go first, since a read waits for them, then deletions, then uploads. Each request
//! carries at most 1 MiB, so memory holds one part.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use cairndb_core::attachments::{self as core, Downloaded, MAX_PART_BYTES};
use cairndb_core::{Database, ErrorKind, Result};
use cairndb_sync::protocol::{AttachmentRef, ErrorCode, Notice, PendingAttachments, Status};

use super::actions::Pending;
use super::host::{HostUpdate, SyncHost};
use super::transport::{Blob, BlobAnswer, BlobRequest};

/// A download may take one request per 64 KiB of the stream, and 16 more, before it is left
/// for later (`spec/sync.md` section 4.1), so a store that answers a few bytes at a time
/// cannot keep the device busy.
const BYTES_PER_REQUEST: u64 = 64 << 10;
const MORE_REQUESTS: u64 = 16;

/// The dropped addresses looked for at a time.
const DROPS_AT_ONCE: usize = 64;

/// What the transfers keep between calls.
#[derive(Debug, Default)]
pub(super) struct Transfers {
    /// The transfer whose request is out, and the request's id.
    current: Option<(u64, Job)>,
    /// When the request out is forgotten if it has no answer.
    deadline: Option<u64>,
    /// The downloads asked for, by address with the stream's length, first asked first.
    downloads: VecDeque<([u8; 32], u64)>,
    /// No download starts before this time, after one failed.
    downloads_at: Option<u64>,
    /// No upload starts before this time, after one could not reach the relay or the quota
    /// was passed.
    uploads_at: Option<u64>,
    /// Uploads that failed or were refused, each skipped until its time, so that one that
    /// keeps failing does not hold back the newer ones.
    upload_waits: BTreeMap<[u8; 32], u64>,
    /// An upload that yielded to a download: its address, the requests it made and whether it
    /// deleted another device's blob, kept for when it goes on.
    yielded: Option<([u8; 32], u64, bool)>,
    /// The last download's request did not reach the relay: reads say `offline` until a
    /// download's request is answered.
    unreached: bool,
    /// Uploads the relay refused with `tooLarge`: tried again only when sync starts again or
    /// the app asks for an exchange.
    too_large: BTreeSet<[u8; 32]>,
    /// The last write of each device id's highest stable batch, as the machine last said;
    /// `None` while it has not, or while a current device's report shows a quarantine.
    stable: Option<BTreeMap<[u8; 16], u64>>,
    /// Stability moved since dropped content was last looked for.
    drops_due: bool,
    /// Dropped content to delete from the relay, in order.
    drops: VecDeque<[u8; 32]>,
    /// No deletion starts before this time, after one failed.
    drops_at: Option<u64>,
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
        [
            self.downloads_at,
            self.uploads_at,
            self.drops_at,
            self.deadline,
        ]
        .into_iter()
        .flatten()
        .chain(self.upload_waits.values().copied())
        .min()
    }

    /// Sync starts again, or the app asks for an exchange: uploads refused as too large are
    /// tried again, and so is a transfer waiting after a failure.
    pub(super) fn try_again(&mut self) {
        self.too_large.clear();
        self.upload_waits.clear();
        self.downloads_at = None;
        self.uploads_at = None;
        self.drops_at = None;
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

    /// The machine said what is stable (`spec/sync.md` section 7.10, "Deleting content"):
    /// dropped content is looked for again, unless a current device's report shows a
    /// quarantine.
    pub(super) fn stable(&mut self, writes: BTreeMap<[u8; 16], u64>, quarantined: bool) {
        self.stable = (!quarantined).then_some(writes);
        self.drops_due = true;
        if quarantined {
            // Content a quarantined transaction may name again: none is deleted.
            self.drops.clear();
        }
    }

    /// The app asks for the transfers that wait: a download a read asked for starts even if
    /// an earlier download or an upload failed a moment ago.
    pub(super) fn read_asks(&mut self) {
        self.downloads_at = None;
    }

    /// The requests out are dropped (the host is made again, or sync stops): nothing waits
    /// for them, and a late answer is ignored.
    pub(super) fn forget_requests(&mut self) {
        self.deadline = None;
        match self.current.take() {
            Some((
                _,
                Job::Download {
                    address, length, ..
                },
            )) => self.downloads.push_front((address, length)),
            Some((_, Job::Drop { address })) => self.drops.push_front(address),
            _ => {}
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
        /// The `PutPart` requests so far, to stop at a relay that stores nothing.
        requests: u64,
    },
    /// Deleting dropped content from the relay.
    Drop { address: [u8; 32] },
    /// Downloading the stream at `address`, at `offset`.
    Download {
        address: [u8; 32],
        length: u64,
        offset: u64,
        /// The most bytes the request out asked for.
        asked: u64,
        requests: u64,
    },
}

/// The request out of an upload.
#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Head,
    Put,
    Delete,
}

impl Step {
    fn of(blob: &Blob) -> Self {
        match blob {
            Blob::Delete => Self::Delete,
            Blob::PutPart { .. } => Self::Put,
            _ => Self::Head,
        }
    }
}

/// What a download that did not finish leaves.
#[derive(Clone, Copy)]
enum Missing {
    /// The relay does not hold the stream: it shows as `notFound` until a download finds it.
    NotFound,
    /// The relay gave bytes that are not the stream: the same, and the app hears of it.
    WrongBytes,
}

impl SyncHost {
    /// Starts the next transfer, if sync runs, none is out, and the relay can be reached:
    /// first a download a read asked for, then the oldest upload.
    pub(super) fn next_transfer(&mut self, db: &Database, now: u64) -> Result<()> {
        self.take_wanted(db);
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
                Job::Download {
                    address, length, ..
                } => {
                    self.transfers.downloads.push_front((address, length));
                    self.transfers.downloads_at = Some(self.later(now));
                }
                Job::Upload { address, .. } => self.upload_waits(address, true, now),
                Job::Drop { address } => {
                    self.transfers.drops.push_front(address);
                    self.transfers.drops_at = Some(self.later(now));
                }
            }
        }
        // A wait that is over is forgotten first, so the host's wake-up time moves on even
        // while a transfer is out or sync cannot run.
        for at in [
            &mut self.transfers.downloads_at,
            &mut self.transfers.uploads_at,
            &mut self.transfers.drops_at,
        ] {
            if at.is_some_and(|at| at <= now) {
                *at = None;
            }
        }
        self.transfers.upload_waits.retain(|_, at| *at > now);
        let session = self
            .sync_id
            .is_some_and(|id| self.machine.session_token(&id).is_some());
        let can_run = self.started && session;
        let reachable = can_run && !self.transfers.unreached;
        core::set_reachable(db, reachable.then(|| Arc::downgrade(&self.transfers.alive)));
        if !can_run || self.transfers.current.is_some() {
            return Ok(());
        }
        let downloads_wait = self.transfers.downloads_at.is_some();
        while !downloads_wait && let Some((address, length)) = self.transfers.downloads.pop_front()
        {
            let offset = match core::download_begin(db, &address, length) {
                Ok(offset) => offset,
                // No record shows it any more, or the device holds it at another length,
                // which a read finds tampered.
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidValue) => {
                    continue;
                }
                Err(e) => return Err(e),
            };
            if offset == length {
                continue;
            }
            self.ask_part(address, length, offset, 0, now);
            return Ok(());
        }
        if self.next_drop(db, now)? {
            return Ok(());
        }
        if self.transfers.uploads_at.is_some() {
            return Ok(());
        }
        // The first few are enough: one past those refused as too large or waiting.
        let skipped = self.transfers.too_large.len() + self.transfers.upload_waits.len();
        let upload = core::to_upload(db, skipped + 1)?
            .into_iter()
            .find(|(address, _)| {
                !self.transfers.too_large.contains(address)
                    && !self.transfers.upload_waits.contains_key(address)
            });
        if let Some((address, length)) = upload {
            // An upload that yielded to a download goes on counting its requests.
            let (requests, replaced) = match self.transfers.yielded.take() {
                Some((at, requests, replaced)) if at == address => (requests, replaced),
                _ => (0, false),
            };
            self.upload_request(address, length, replaced, requests, Blob::Head, now);
        }
        Ok(())
    }

    /// Starts the deletion of the next dropped content, looked for again once stability moved;
    /// returns whether a request went out.
    fn next_drop(&mut self, db: &Database, now: u64) -> Result<bool> {
        if self.transfers.drops_at.is_some() {
            return Ok(false);
        }
        if self.transfers.drops.is_empty()
            && std::mem::take(&mut self.transfers.drops_due)
            && let Some(stable) = &self.transfers.stable
        {
            let found = core::dropped(db, stable, DROPS_AT_ONCE)?;
            // More may be left: looked for again once these are deleted.
            self.transfers.drops_due = found.len() == DROPS_AT_ONCE;
            self.transfers.drops.extend(found);
        }
        // Each is checked again just before its request: a write or a quarantine since it was
        // found keeps it.
        let address = loop {
            if self.transfers.stable.is_none() {
                self.transfers.drops.clear();
            }
            let Some(address) = self.transfers.drops.pop_front() else {
                return Ok(false);
            };
            if core::still_dropped(db, &address)? {
                break address;
            }
        };
        self.transfer_request(address, Blob::Delete, Job::Drop { address }, now);
        Ok(self.transfers.current.is_some())
    }

    /// Moves the downloads reads asked for since the last call into the queue.
    fn take_wanted(&mut self, db: &Database) {
        let wanted = core::take_wanted(db);
        let asked = !wanted.is_empty();
        if asked {
            // A read asked since the last call, so since any failure that made downloads
            // wait: whichever call takes it, its download starts now.
            self.transfers.read_asks();
        }
        for wanted in wanted {
            if !self.transfers.downloads.contains(&wanted) {
                self.transfers.downloads.push_back(wanted);
            }
        }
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
                address,
                length,
                offset,
                asked,
                requests,
            } => self.downloaded(db, (address, length, offset, asked, requests), answer, now),
            Job::Upload {
                address,
                length,
                step,
                replaced,
                requests,
            } => self.uploaded(db, (address, length, replaced, requests), step, answer, now),
            Job::Drop { address } => self.drop_answered(db, address, &answer, now),
        }
    }

    /// A deletion's answer: deleted, marked for later (202), already gone (404) or kept as
    /// snapshot content (409) all count as done (`spec/sync.md` section 7.10); anything else is
    /// tried again after `retryLater`.
    fn drop_answered(
        &mut self,
        db: &Database,
        address: [u8; 32],
        answer: &BlobAnswer,
        now: u64,
    ) -> Result<()> {
        match answer {
            BlobAnswer::Done
            | BlobAnswer::Marked
            | BlobAnswer::Refused(ErrorCode::BlobNotFound | ErrorCode::Conflict) => {
                core::deleted(db, &address)?;
            }
            BlobAnswer::Refused(ErrorCode::DeviceRemoved) => {
                // A removed device deletes nothing more; the content stays on it.
                self.transfers.drops.clear();
                self.transfers.stable = None;
            }
            _ => {
                self.transfers.drops.push_front(address);
                self.transfers.drops_at = Some(self.later(now));
            }
        }
        Ok(())
    }

    /// A download's answer: bytes added, the stream found whole, or the download left.
    fn downloaded(
        &mut self,
        db: &Database,
        (address, length, offset, asked, requests): ([u8; 32], u64, u64, u64, u64),
        answer: BlobAnswer,
        now: u64,
    ) -> Result<()> {
        let (bytes, size) = match answer {
            BlobAnswer::Part { bytes, size } => {
                self.transfers.unreached = false;
                (bytes, size)
            }
            BlobAnswer::Refused(ErrorCode::BlobNotFound) => {
                self.transfers.unreached = false;
                return self.not_downloaded(db, &address, length, Missing::NotFound);
            }
            BlobAnswer::Refused(_) => {
                // The relay answered and refused: tried again later, from the bytes held.
                self.transfers.unreached = false;
                self.transfers.downloads.push_front((address, length));
                self.transfers.downloads_at = Some(self.later(now));
                return Ok(());
            }
            _ => {
                // The network or the relay failed: tried again later, from the bytes held.
                self.transfers.unreached = true;
                self.transfers.downloads.push_front((address, length));
                self.transfers.downloads_at = Some(self.later(now));
                return Ok(());
            }
        };
        // A blob of another size is not this attachment's stream: another attachment may
        // name the address with that size, so the store is not blamed, and only this length
        // counts as missing (`spec/sync.md` section 7.10).
        if size != length {
            return self.not_downloaded(db, &address, length, Missing::NotFound);
        }
        // Bounded: no byte past what was asked.
        if bytes.is_empty() || bytes.len() as u64 > asked {
            return self.not_downloaded(db, &address, length, Missing::WrongBytes);
        }
        match core::download_part(db, &address, offset, &bytes) {
            Ok(Downloaded::Whole) => {
                core::mark_missing(db, &address, length, false);
                let attachments = shown(db, &address)?;
                self.updates
                    .push(HostUpdate::AttachmentDownloaded { attachments });
                Ok(())
            }
            Ok(Downloaded::Mismatch) => {
                self.not_downloaded(db, &address, length, Missing::WrongBytes)
            }
            Ok(Downloaded::More(held)) => {
                let requests = requests + 1;
                if requests > length / BYTES_PER_REQUEST + MORE_REQUESTS {
                    // Too slow: left for later, from the bytes held.
                    self.transfers.downloads.push_back((address, length));
                    self.transfers.downloads_at = Some(self.later(now));
                    return Ok(());
                }
                self.ask_part(address, length, held, requests, now);
                Ok(())
            }
            // The content left use and its download was removed meanwhile.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidValue) => {
                core::download_drop(db, &address)
            }
            Err(e) => Err(e),
        }
    }

    /// A download that found the relay does not hold the stream, or holds wrong bytes: what
    /// it held is dropped, and the content counts as missing until a read asks again. Wrong
    /// bytes are never `tampered`: the store's fault does not make the attachment unreadable
    /// for good.
    fn not_downloaded(
        &mut self,
        db: &Database,
        address: &[u8; 32],
        length: u64,
        why: Missing,
    ) -> Result<()> {
        core::download_drop(db, address)?;
        core::mark_missing(db, address, length, true);
        if matches!(why, Missing::WrongBytes) {
            let attachments = shown(db, address)?;
            self.transfers.notice(Notice::AttachmentNotDownloaded {
                attachments,
                reason: ErrorCode::AddressMismatch.name(),
            });
        }
        Ok(())
    }

    /// Asks for the next bytes of a download, from `offset`.
    fn ask_part(&mut self, address: [u8; 32], length: u64, offset: u64, requests: u64, now: u64) {
        let asked = (length - offset).min(MAX_PART_BYTES as u64);
        let job = Job::Download {
            address,
            length,
            offset,
            asked,
            requests,
        };
        self.transfer_request(
            address,
            Blob::GetPart {
                offset,
                length: asked,
            },
            job,
            now,
        );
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
        let stored = match (step, answer) {
            (Step::Head, BlobAnswer::Length { stored, size }) if size == length => {
                if stored > length {
                    // Not a blob any relay holds: tried again later.
                    self.upload_waits(address, false, now);
                    return Ok(());
                }
                stored
            }
            // Another device started the blob with other bytes: deleted once, then sent
            // again.
            (Step::Head, BlobAnswer::Length { .. })
            | (Step::Put, BlobAnswer::Refused(ErrorCode::Malformed | ErrorCode::AddressMismatch)) =>
            {
                if replaced {
                    self.not_uploaded(db, &address, ErrorCode::AddressMismatch, now)?;
                    return Ok(());
                }
                self.upload_request(address, length, true, requests, Blob::Delete, now);
                return Ok(());
            }
            (Step::Head | Step::Delete, BlobAnswer::Refused(ErrorCode::BlobNotFound))
            | (Step::Delete, BlobAnswer::Done) => 0,
            (Step::Put, BlobAnswer::Stored(stored)) if stored <= length => stored,
            (Step::Put, BlobAnswer::Refused(code @ ErrorCode::TooLarge)) => {
                self.transfers.too_large.insert(address);
                let attachments = shown(db, &address)?;
                self.transfers.notice(Notice::AttachmentNotUploaded {
                    attachments,
                    reason: code.name(),
                });
                return Ok(());
            }
            (Step::Put, BlobAnswer::Refused(code @ ErrorCode::QuotaExceeded))
            | (Step::Delete, BlobAnswer::Refused(code)) => {
                self.not_uploaded(db, &address, code, now)?;
                return Ok(());
            }
            (Step::Delete, BlobAnswer::Marked) => {
                self.not_uploaded(db, &address, ErrorCode::Conflict, now)?;
                return Ok(());
            }
            (_, answer) => {
                self.upload_waits(address, answer == BlobAnswer::Failed, now);
                return Ok(());
            }
        };
        if stored == length {
            self.transfers.upload_waits.remove(&address);
            return core::uploaded(db, &address);
        }
        // A relay that keeps storing nothing new is left for later.
        let requests = requests + 1;
        if requests > length / BYTES_PER_REQUEST + MORE_REQUESTS {
            self.upload_waits(address, false, now);
            return Ok(());
        }
        self.take_wanted(db);
        if !self.transfers.downloads.is_empty() && self.transfers.downloads_at.is_none() {
            // A read waits for a download: it goes first, and this upload goes on from what
            // the relay holds once it is done, still counting its requests.
            self.transfers.yielded = Some((address, requests, replaced));
            return Ok(());
        }
        let mut bytes = Vec::new();
        core::read(db, &address, stored, &mut bytes)?;
        if bytes.is_empty() {
            // The device store no longer holds it (dropped meanwhile): nothing to send.
            self.upload_waits(address, false, now);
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

    /// An upload that failed or was refused is tried again after `retryLater`, and the newer
    /// ones go on meanwhile. When the relay could not be reached, every upload waits
    /// `retryLater`, and this one twice as long, so that a newer one is tried first: one that
    /// keeps failing alone does not hold the others back.
    fn upload_waits(&mut self, address: [u8; 32], unreached: bool, now: u64) {
        let at = self.later(now);
        if unreached {
            self.transfers.uploads_at = Some(at);
            self.transfers.upload_waits.insert(address, self.later(at));
        } else {
            self.transfers.upload_waits.insert(address, at);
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
        self.upload_waits(*address, reason == ErrorCode::QuotaExceeded, now);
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
    /// carry it, a download waits for the next one; an upload is found again then.
    fn transfer_request(&mut self, address: [u8; 32], blob: Blob, job: Job, now: u64) {
        let (Some(sync_id), Some(token)) = (
            self.sync_id,
            self.sync_id.and_then(|id| self.machine.session_token(&id)),
        ) else {
            if let Job::Download { length, .. } = job {
                self.transfers.downloads.push_front((address, length));
            }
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
