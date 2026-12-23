//! The content records show that the device does not hold, for the sync option
//! `attachmentDownload` (`spec/sync.md` section 7.10, "Downloading").

use rusqlite::params;

use crate::database::Database;
use crate::error::{ErrorKind, Result};

/// Where a look goes on: the collection's number, the record's key and the attachment id.
pub type AttachmentPlace = (i64, String, String);

/// What one look for content not held found ([`Database::content_not_held`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct NotHeldPage {
    /// The streams to download: their addresses and lengths.
    pub found: Vec<([u8; 32], u64)>,
    /// Where the next look goes on, after this attachment; `None` once all were read.
    pub next: Option<AttachmentPlace>,
}

impl Database {
    /// Among the next `scan` attachments after `after` with a version whose content the device
    /// does not hold whole, in the order of their places: the stream of each one a record shows,
    /// in a collection that syncs, whose content is at most `up_to` bytes. An attachment read
    /// from an equal version the device holds needs none.
    pub(crate) fn content_not_held(
        &self,
        up_to: u64,
        after: Option<&AttachmentPlace>,
        scan: usize,
    ) -> Result<NotHeldPage> {
        let limit = i64::try_from(scan).unwrap_or(i64::MAX);
        let start = (i64::MIN, String::new(), String::new());
        let (collection, key, id) = after.unwrap_or(&start);
        let places: Vec<AttachmentPlace> = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT a.collection, a.key, a.id FROM cairn_attachments a
                 LEFT JOIN cairn_contents c ON c.address = a.address
                 WHERE (a.collection, a.key, a.id) > (?1, ?2, ?3)
                   AND a.role = 2 AND a.address IS NOT NULL
                   AND (c.content IS NULL OR c.stored < c.length)
                 ORDER BY a.collection, a.key, a.id LIMIT ?4",
            )?
            .query_map(params![collection, key, id, limit], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut page = NotHeldPage::default();
        for (collection, key, id) in &places {
            let Some(view) = self.view_by_id(*collection) else {
                continue;
            };
            if view.def.local {
                continue;
            }
            let manifests = match self.attachment_manifests(view.name, key, id) {
                Ok(manifests) => manifests,
                // A version that does not show, or a record that does not.
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let Some(shown) = manifests.first().filter(|m| m.size <= up_to) else {
                continue;
            };
            let mut held = false;
            for manifest in &manifests {
                held |= !self.content_is_damaged(&manifest.address)
                    && self
                        .content_state(&manifest.address)?
                        .is_some_and(|c| c.whole());
            }
            if !held {
                page.found.push((shown.address, shown.length));
            }
        }
        if places.len() >= scan {
            page.next = places.into_iter().next_back();
        }
        Ok(page)
    }
}
