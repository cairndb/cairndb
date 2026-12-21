//! Downloads no read asked for (`spec/sync.md` section 7.10, "Downloading"): with the option
//! `attachmentDownload` `all` or `upTo`, the content of each attachment a record shows. A look
//! finds what is not held and puts it in the schedule, where one that fails stays: a look never
//! asks for it again, nor waits for it.

use cairndb_core::attachments::{self as core, AttachmentPlace};
use cairndb_core::{Database, Error, Result};
use cairndb_sync::protocol::AttachmentDownload;

use crate::sync::host::SyncHost;

/// The attachments read in one page of a look, and the pages in one host call: each call does a
/// bounded part, and the next goes on from where it stopped.
const SCAN: usize = 256;
const SCANS_PER_CALL: usize = 16;

/// Where a look goes on.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Look {
    /// From the first attachment.
    Start,
    /// After this one.
    After(AttachmentPlace),
}

/// The look for what the option asks for, between calls.
#[derive(Debug, Default)]
pub(super) struct Fetches {
    /// A look under way.
    look: Option<Look>,
    /// A look started since a write last named content the device does not hold.
    looked: bool,
    /// The last call started nothing, and stopped in the middle of a look, with one due, or
    /// with streams left to try.
    pub(super) more: bool,
    /// The storage failed in a look: it goes on from its place after this time.
    failed_until: Option<u64>,
}

impl Fetches {
    /// When the host is called again for the option: at once while there is more to try, or after
    /// a look that failed.
    pub(super) fn wakes_at(&self) -> Option<u64> {
        self.more.then_some(0).or(self.failed_until)
    }

    /// Sync starts again, or the app asks for an exchange: every attachment is looked at again,
    /// after the look under way, so that asking often never keeps a look from its end.
    pub(super) fn look_again(&mut self) {
        self.failed_until = None;
        self.look_is_due();
    }

    /// The wait after a look that failed ends if it is over by `now`.
    pub(super) fn time(&mut self, now: u64) {
        self.failed_until = self.failed_until.filter(|at| *at > now);
    }

    /// Every attachment is looked at again, after the look under way.
    pub(super) fn look_is_due(&mut self) {
        self.looked = false;
    }

    /// Whether a look is under way or due, and does not wait.
    fn goes_on(&self) -> bool {
        self.failed_until.is_none() && (self.look.is_some() || !self.looked)
    }

    /// Where the next page starts, of the look under way or the one due; `None` if neither.
    fn page(&mut self) -> Option<Look> {
        if self.look.is_none() && !self.looked {
            self.looked = true;
            self.look = Some(Look::Start);
        }
        self.look.clone()
    }
}

impl SyncHost {
    /// The size up to which the option wants content; `None` if it wants none.
    fn option_up_to(&self) -> Option<u64> {
        match self.options.attachment_download {
            AttachmentDownload::All => Some(u64::MAX),
            AttachmentDownload::UpTo(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Looks for content the option wants and the device does not hold, a bounded part, until
    /// it finds some that was not tried yet.
    pub(super) fn look_for_more(&mut self, db: &Database, now: u64) {
        let Some(up_to) = self.option_up_to() else {
            return;
        };
        if core::take_named(db) {
            self.transfers.fetches.look_is_due();
        }
        if self.transfers.fetches.goes_on()
            && let Err(error) = self.look_up_to(db, up_to)
        {
            // Only the look waits: what it found goes on.
            self.transfers.fetches.failed_until = Some(self.later(now));
            log_option_failed(db, &error);
        }
    }

    fn look_up_to(&mut self, db: &Database, up_to: u64) -> Result<()> {
        if !core::has_store(db)? {
            return Ok(());
        }
        for _ in 0..SCANS_PER_CALL {
            if !self.transfers.schedule.looks() {
                break;
            }
            let Some(look) = self.transfers.fetches.page() else {
                break;
            };
            let after = match &look {
                Look::Start => None,
                Look::After(place) => Some(place),
            };
            let page = core::not_held(db, up_to, after, SCAN)?;
            self.transfers.fetches.look = page.next.map(Look::After);
            for stream in page.found {
                self.transfers.schedule.option_wants(stream);
            }
        }
        Ok(())
    }

    /// Whether the host is to be called again at once to go on with a look.
    pub(super) fn look_goes_on(&self, db: &Database) -> bool {
        self.option_up_to().is_some()
            && core::has_store(db).unwrap_or(false)
            && self.transfers.schedule.looks()
            && self.transfers.fetches.goes_on()
    }
}

/// The storage failed for what the option wants, which holds back no other work of sync: the log
/// says so.
pub(super) fn log_option_failed(db: &Database, error: &Error) {
    db.log_sync_warning(
        "attachmentDownloadFailed",
        &format!(
            "attachments wanted by `attachmentDownload`: {}",
            error.message()
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A look that is due waits for the end of the one under way, however often it is asked
    /// for.
    #[test]
    fn a_look_goes_on_to_its_end_before_the_next() {
        let place = Look::After((1, "k".to_owned(), "a".to_owned()));
        let mut fetches = Fetches::default();
        assert_eq!(fetches.page(), Some(Look::Start));
        fetches.look = Some(place.clone());
        fetches.look_again();
        assert_eq!(fetches.page(), Some(place.clone()));
        // It ends with the next one due: the host goes on with that.
        fetches.look = None;
        assert!(fetches.goes_on());
        assert_eq!(fetches.page(), Some(Look::Start));
        fetches.look = None;
        assert!(!fetches.goes_on());
        // One that failed waits, unless the app asks for an exchange.
        fetches.look = Some(place);
        fetches.failed_until = Some(60);
        fetches.time(59);
        assert!(!fetches.goes_on());
        assert_eq!(fetches.wakes_at(), Some(60));
        fetches.time(60);
        assert!(fetches.goes_on());
    }
}
