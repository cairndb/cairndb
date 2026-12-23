//! Running the downloads (`spec/sync.md` section 7.10, "Downloading"): each asked for a part at
//! a time, checked, and ended one way, which the reads that wait hear.

use cairndb_core::attachments::{self as core, Downloaded, MAX_PART_BYTES};
use cairndb_core::{Database, Error, ErrorKind, Result};
use cairndb_sync::protocol::{AttachmentDownload, AttachmentRef, ErrorCode, Notice};

use super::fetching::log_option_failed;
use super::schedule::Stream;
use super::{BYTES_PER_REQUEST, Job, MORE_REQUESTS, shown};
use crate::sync::host::{HostUpdate, SyncHost};
use crate::sync::transport::{Blob, BlobAnswer};

/// Whether a refusal is about the relay or the session, not the blob asked for: every download
/// is refused alike, so none is asked for until later.
pub(super) fn of_the_relay(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::RateLimited
            | ErrorCode::Unavailable
            | ErrorCode::Unauthenticated
            | ErrorCode::SessionExpired
            | ErrorCode::DeviceRemoved
            | ErrorCode::NotDevice
            | ErrorCode::UnknownDatabase
    )
}

/// How a download ended.
enum Ended<'a> {
    /// The device holds the stream whole.
    Held,
    /// No record shows the content any more, or the device holds it at another length, which a
    /// read finds tampered.
    Gone,
    /// The relay does not hold the stream, or gave bytes that are not it: it shows as
    /// `notFound` until a download finds it. With `discarded`, bytes that came are thrown away.
    Missing { discarded: bool },
    /// This device could not store it.
    Failed(&'a Error),
}

impl SyncHost {
    /// Moves the downloads reads asked for since the last call into the queue. With no remote
    /// store, asked for before this host said so, they are dropped, and so are the others.
    pub(super) fn take_wanted(&mut self, db: &Database) -> Result<()> {
        // First: a failure leaves what was asked for where it is.
        let store = core::has_store(db)?;
        let wanted = core::take_wanted(db);
        if store {
            for stream in wanted {
                self.transfers.schedule.read_asks(stream);
            }
            return Ok(());
        }
        for (address, length) in self.transfers.schedule.end_all().into_iter().chain(wanted) {
            core::download_over(db, &address, length);
        }
        Ok(())
    }

    /// The one way a download ends: the reads that wait hear how, and it leaves the queue,
    /// unless the option `attachmentDownload` goes on wanting it. A read that waits for it has
    /// always heard before it leaves.
    fn end_download(&mut self, db: &Database, stream: Stream, ended: &Ended<'_>, now: u64) {
        let (address, length) = stream;
        // Good bytes for damaged content are wanted until they came, whatever the option says.
        let repairs =
            core::is_damaged(db, &address) && self.transfers.schedule.option_wanted(stream);
        match ended {
            Ended::Held => {
                core::mark_missing(db, &address, length, false);
                self.transfers.schedule.done(stream);
            }
            Ended::Gone => {
                core::download_over(db, &address, length);
                self.transfers.schedule.gone(stream);
            }
            Ended::Missing { discarded } => {
                core::mark_missing(db, &address, length, true);
                if *discarded {
                    let at = self.after_a_discard(stream, now);
                    self.end_for_read(stream, at, repairs);
                    self.transfers.schedule.keep_waiting(address, at);
                } else {
                    let at = self.after_a_miss(stream, now);
                    self.end_for_read(stream, at, repairs);
                }
            }
            Ended::Failed(error) => {
                core::download_failed(db, &address, length, error);
                // Nothing more is fetched ahead only to be thrown away. What a read could not
                // store may be larger than what the option wants: an app that reads it again
                // and again does not stop the option.
                if !self.transfers.schedule.read_waits(stream) {
                    let later = self.later(now);
                    self.transfers.schedule.pause_option(later);
                }
                let at = if repairs {
                    self.after_a_miss(stream, now)
                } else {
                    self.later(now)
                };
                self.end_for_read(stream, at, repairs);
            }
        }
    }

    /// When the option asks again for `stream`, which the relay does not have, or gives a few
    /// bytes at a time: after `retryLater`, then after twice as long each time, up to
    /// `attachmentRetryMax`, so that content that never comes costs little however long it is
    /// wanted.
    fn after_a_miss(&mut self, stream: Stream, now: u64) -> u64 {
        let wait = doubled(
            self.options.retry_later,
            self.transfers.schedule.missed(stream),
        );
        now.saturating_add(wait.min(self.longest_wait()))
    }

    /// When the option asks again for `stream`, of which bytes that came were thrown away:
    /// after `attachmentRetryMax`, then after twice as long each time it did so by itself, with
    /// no longest; bytes of a stream of another length at its address count too. Each time may cost the traffic of the whole stream, up to 4 GiB, so a request
    /// an hour for ever would be too many.
    fn after_a_discard(&mut self, stream: Stream, now: u64) -> u64 {
        let times = self.transfers.schedule.discarded(stream);
        now.saturating_add(doubled(self.longest_wait(), times))
    }

    /// `attachmentRetryMax`, which counts as `retryLater` if it is shorter.
    fn longest_wait(&self) -> u64 {
        let options = &self.options;
        options.attachment_retry_max.max(options.retry_later)
    }

    /// A download ended with nothing downloaded. With the option on, it waits until `at`, and a
    /// look finds out before then whether the option wants it, if none did yet. One that `repairs`
    /// damaged content waits without the option too.
    fn end_for_read(&mut self, stream: Stream, at: u64, repairs: bool) {
        if self.options.attachment_download == AttachmentDownload::OnDemand && !repairs {
            self.transfers.schedule.gone(stream);
            return;
        }
        if !self.transfers.schedule.option_wanted(stream) {
            self.transfers.fetches.look_is_due();
        }
        self.transfers.schedule.end_for_read(stream, at);
    }

    /// The request of a download did not reach the relay, was never answered, or was refused
    /// as any other would be: no download starts until later.
    pub(super) fn download_unreached(&mut self, stream: Stream, now: u64) {
        let at = self.later(now);
        self.transfers.schedule.hold(stream, at);
    }

    /// Asks for the next part of `stream`, if a read or the option still wants it. A storage
    /// that fails is returned as an error for a read's; for the option it is logged, and holds
    /// back no other work of sync.
    pub(super) fn next_part(&mut self, db: &Database, stream: Stream, now: u64) -> Result<()> {
        if self.transfers.schedule.read_waits(stream) {
            return self.ask_next_part(db, stream, now);
        }
        // What a record showed when it was found, or when it failed, may be replaced; and what
        // only a read asked for goes if no look found it since, or a look that has not come to
        // it yet finds it.
        let asked = match core::shown_at(db, &stream.0) {
            Ok(shown) if shown.is_empty() || !self.transfers.schedule.option_wanted(stream) => {
                self.transfers.schedule.gone(stream);
                if shown.is_empty() && core::is_damaged(db, &stream.0) {
                    // What came of a repair has no use now.
                    return core::download_drop(db, &stream.0, stream.1);
                }
                return Ok(());
            }
            Ok(_) => self.ask_next_part(db, stream, now),
            Err(error) => {
                // Behind the others: it may be the only one the storage fails for.
                let later = self.later(now);
                self.transfers.schedule.wait(stream, later);
                Err(error)
            }
        };
        if let Err(error) = asked {
            let later = self.later(now);
            self.transfers.schedule.pause_option(later);
            log_option_failed(db, &error);
        }
        Ok(())
    }

    /// Asks for the next part of `stream`, from the bytes held, or ends its download.
    fn ask_next_part(&mut self, db: &Database, stream: Stream, now: u64) -> Result<()> {
        let (address, length) = stream;
        match core::download_finish(db, &address, length) {
            Ok(None) => {}
            Ok(Some(Downloaded::Mismatch)) => {
                return self.not_downloaded(db, stream, length, true, now);
            }
            Ok(Some(_)) => return self.download_is_whole(db, stream, now),
            Err(e) => {
                self.end_download(db, stream, &Ended::Failed(&e), now);
                return Err(e);
            }
        }
        let offset = match core::download_begin(db, &address, length) {
            Ok(offset) if offset == length => {
                self.end_download(db, stream, &Ended::Held, now);
                return Ok(());
            }
            Ok(offset) => offset,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidValue) => {
                self.end_download(db, stream, &Ended::Gone, now);
                return Ok(());
            }
            Err(e) => {
                self.end_download(db, stream, &Ended::Failed(&e), now);
                return Err(e);
            }
        };
        let asked = (length - offset).min(MAX_PART_BYTES as u64);
        let job = Job::Download {
            stream,
            offset,
            asked,
        };
        let blob = Blob::GetPart {
            offset,
            length: asked,
            size: length,
        };
        self.transfer_request(address, blob, job, now);
        Ok(())
    }

    /// The answer to a request for a part of `stream`, for `asked` bytes from `offset`. The
    /// download is put where it goes next before any step that can fail; the host asks for the
    /// next part, of this one or of one that goes before it, at the end of its call.
    pub(super) fn downloaded(
        &mut self,
        db: &Database,
        stream: Stream,
        (offset, asked): (u64, u64),
        answer: BlobAnswer,
        now: u64,
    ) -> Result<()> {
        let (address, length) = stream;
        let (bytes, size, out_of_time) = match answer {
            BlobAnswer::Part {
                bytes,
                size,
                out_of_time,
            } => (bytes, size, out_of_time),
            BlobAnswer::Refused(code) => {
                self.transfers.unreached = false;
                if code == ErrorCode::BlobNotFound {
                    return self.not_downloaded(db, stream, offset, false, now);
                }
                if of_the_relay(code) {
                    self.download_unreached(stream, now);
                    return Ok(());
                }
                // The relay answered and refused this one: it is asked for again later, from
                // the bytes held, and the others go on.
                let later = self.later(now);
                self.transfers.schedule.refused(stream, later);
                return Ok(());
            }
            _ => {
                // The network or the relay failed.
                self.transfers.unreached = true;
                self.download_unreached(stream, now);
                return Ok(());
            }
        };
        self.transfers.unreached = false;
        // A blob of another size is not this attachment's stream: another attachment may
        // name the address with that size, so the store is not blamed, and only this length
        // counts as missing (`spec/sync.md` section 7.10).
        if size != length {
            return self.not_downloaded(db, stream, offset, false, now);
        }
        // Bounded: no byte past what was asked.
        if bytes.is_empty() || bytes.len() as u64 > asked {
            return self.not_downloaded(db, stream, offset, true, now);
        }
        let replaced = replaced_by(db, stream, offset);
        let taken = core::download_part(db, &address, length, offset, &bytes);
        if let (Some(lost), Ok(Downloaded::More(_) | Downloaded::Mismatch)) = (replaced, &taken) {
            // The relay had given another length: what came of that is thrown away.
            self.end_download(db, lost, &Ended::Missing { discarded: true }, now);
        }
        match taken {
            Ok(Downloaded::Whole) => self.download_is_whole(db, stream, now),
            Ok(Downloaded::Mismatch) => self.not_downloaded(db, stream, offset, true, now),
            Ok(Downloaded::More(_)) => {
                // Past so many parts it is too slow: left for later, from the bytes held, and
                // for longer each time unless a read waits for it.
                let most = length / BYTES_PER_REQUEST + MORE_REQUESTS;
                if self.transfers.schedule.part_came(stream, most) {
                    let at = if self.transfers.schedule.read_waits(stream) {
                        self.later(now)
                    } else {
                        self.after_a_miss(stream, now)
                    };
                    self.transfers.schedule.wait(stream, at);
                } else if out_of_time {
                    self.transfers.schedule.ran_out_of_time(stream);
                }
                Ok(())
            }
            // The content left use, or was released, and its download was removed meanwhile. The
            // option may want it still.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidValue) => {
                self.transfers.fetches.look_is_due();
                self.end_download(db, stream, &Ended::Gone, now);
                core::download_drop(db, &address, length)
            }
            Err(e) => {
                self.end_download(db, stream, &Ended::Failed(&e), now);
                Err(e)
            }
        }
    }

    /// The device holds `stream` whole now: the app hears of it.
    fn download_is_whole(&mut self, db: &Database, stream: Stream, now: u64) -> Result<()> {
        self.end_download(db, stream, &Ended::Held, now);
        let attachments = shown(db, &stream.0)?;
        self.updates
            .push(HostUpdate::AttachmentDownloaded { attachments });
        Ok(())
    }

    /// A download that found at `offset` that the relay does not hold the stream, or, with
    /// `wrong_bytes`, holds other bytes: what it held is dropped, and the content counts as
    /// missing until it is asked for again. Wrong bytes are never `tampered`: the store's fault
    /// does not make the attachment unreadable for good.
    fn not_downloaded(
        &mut self,
        db: &Database,
        stream: Stream,
        offset: u64,
        wrong_bytes: bool,
        now: u64,
    ) -> Result<()> {
        // A relay that says after some parts that it has no such stream costs as much as one
        // that sends wrong bytes.
        let discarded = wrong_bytes || offset > 0;
        self.end_download(db, stream, &Ended::Missing { discarded }, now);
        core::download_drop(db, &stream.0, stream.1)?;
        if wrong_bytes {
            let attachments: Vec<AttachmentRef> = shown(db, &stream.0)?;
            self.transfers.notice(Notice::AttachmentNotDownloaded {
                attachments,
                reason: ErrorCode::AddressMismatch.name(),
            });
        }
        Ok(())
    }
}

/// The unfinished download at another length whose bytes the first part of `stream` replaces. If
/// the storage cannot say, none: adding the part says so.
fn replaced_by(db: &Database, (address, length): Stream, offset: u64) -> Option<Stream> {
    if offset > 0 {
        return None;
    }
    let held = core::content(db, &address).ok()??;
    let replaced = !held.checked() && held.length != length && held.stored > 0;
    replaced.then_some((address, held.length))
}

/// `wait` doubled `times` times.
pub(super) fn doubled(wait: u64, times: u32) -> u64 {
    let factor = 1u64.checked_shl(times).unwrap_or(u64::MAX);
    wait.saturating_mul(factor)
}
