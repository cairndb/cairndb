//! Deleting content no record can show again (`spec/sync.md` section 7.10, "Deleting
//! content"): what is stable, as the machine says it; dropped content looked for a bounded part
//! at a time, once stability moved or the keys changed; and each deletion's answer.

use std::collections::BTreeMap;

use cairndb_core::attachments as core;
use cairndb_core::{Database, Result};
use cairndb_sync::device_list::Fingerprint;
use cairndb_sync::protocol::ErrorCode;

use super::schedule::Candidate;
use super::{Job, Transfers};
use crate::sync::host::SyncHost;
use crate::sync::transport::{Blob, BlobAnswer};

/// The rows of `cairn_unused` read in one look for dropped content, and the looks in one host
/// call: each call does a bounded part, and the next goes on from where it stopped.
const DROPS_SCAN: usize = 256;
const DROPS_SCANS_PER_CALL: usize = 4;

/// Where a look for dropped content goes on.
#[derive(Clone, Copy, Debug)]
pub(super) enum Scan {
    /// From the first address.
    Start,
    /// After this address.
    After([u8; 32]),
}

impl Transfers {
    /// The machine said what is stable (`spec/sync.md` section 7.10, "Deleting content"):
    /// dropped content is looked for again, unless a current device's report shows a
    /// quarantine.
    pub(in crate::sync) fn stable(&mut self, writes: BTreeMap<[u8; 16], u64>, quarantined: bool) {
        self.stable = (!quarantined).then_some(writes);
        self.drops_due = true;
        if quarantined {
            // Content a quarantined transaction may name again: none is deleted.
            self.drops.clear();
            self.drops_failed.clear();
        }
    }
}

impl SyncHost {
    /// Starts the deletion of the next dropped content, looked for again once stability moved
    /// or the keys changed, if there is one. The relay marks content with
    /// the keys the session logged in with, and the device records them: nothing is deleted
    /// while a change of keys is under way, nor until the session is one the current keys
    /// logged in, so that a mark is never recorded under keys other than the relay's.
    pub(super) fn next_drop(&mut self, db: &Database, now: u64) -> Result<()> {
        let Some(keys) = self.keys else {
            return Ok(());
        };
        if self.transfers.drops_at.is_some()
            || self.previous.is_some()
            || self.state.new_keys_needed.is_some()
        {
            return Ok(());
        }
        let signer = self
            .sync_id
            .and_then(|sync_id| self.machine.session_signer(&sync_id));
        if signer != Some(keys) {
            return Ok(());
        }
        if self.transfers.drops_keys != Some(keys) {
            // New keys: content marked under the old ones is asked again, since their marks
            // fall when the old keys are removed.
            self.transfers.drops_keys = Some(keys);
            self.transfers.drops_due = true;
            self.transfers.drops.clear();
            self.transfers.drops_failed.clear();
        }
        // A look under way goes on to its end, so that every row is read however often
        // stability moves; one that is due starts from the first row after it.
        if self.transfers.drops_scan.is_none() && std::mem::take(&mut self.transfers.drops_due) {
            self.transfers.drops_scan = Some(Scan::Start);
        }
        // A part of the look at each call, until some content is found or the look ends.
        for _ in 0..DROPS_SCANS_PER_CALL {
            if !self.transfers.drops.is_empty() {
                break;
            }
            let (Some(scan), Some(stable)) = (self.transfers.drops_scan, &self.transfers.stable)
            else {
                break;
            };
            let after = match scan {
                Scan::Start => None,
                Scan::After(address) => Some(address),
            };
            let page = core::dropped(db, stable, &keys, after.as_ref(), DROPS_SCAN)?;
            self.transfers.drops_scan = page.next.map(Scan::After);
            let failed = &self.transfers.drops_failed;
            let found = page.found.into_iter().filter(|a| !failed.contains(a));
            self.transfers.drops.extend(found);
        }
        // Each is checked again just before its request: a write or a quarantine since it was
        // found keeps it.
        let address = loop {
            if self.transfers.stable.is_none() {
                self.transfers.drops.clear();
                self.transfers.drops_failed.clear();
            }
            // One that failed comes once the look has ended and no other is left, and only one:
            // what is found after it goes before the next.
            let transfers = &mut self.transfers;
            let mut next = transfers.drops.pop_front();
            if next.is_none() && transfers.drops_scan.is_none() {
                next = transfers.drops_failed.pop_front();
            }
            let Some(address) = next else {
                return Ok(());
            };
            if !core::still_dropped(db, &address)? {
                continue;
            }
            if core::has_store(db)? {
                break address;
            }
            // `attachmentStore` is `none`: only the device's copy is there to delete.
            core::deleted(db, &address)?;
        };
        self.transfer_request(address, Blob::Delete, Job::Drop { address, keys }, now);
        Ok(())
    }

    /// A deletion's answer: deleted (204), already gone (404) or kept as snapshot content (409)
    /// count as done, and the address goes; marked for later (202) lets the device's copy go
    /// and keeps the address with the keys asked under, so that it is asked again under new
    /// keys (`spec/sync.md` section 7.10); anything else is tried again after `retryLater`.
    pub(super) fn drop_answered(
        &mut self,
        db: &Database,
        address: [u8; 32],
        keys: Fingerprint,
        answer: &BlobAnswer,
        now: u64,
    ) -> Result<()> {
        match answer {
            BlobAnswer::Done
            | BlobAnswer::Refused(ErrorCode::BlobNotFound | ErrorCode::Conflict) => {
                core::deleted(db, &address)?;
            }
            BlobAnswer::Marked => {
                // Keys changed since it was asked: asked again under the new ones.
                if self.keys == Some(keys) {
                    core::marked(db, &address, &keys)?;
                }
            }
            BlobAnswer::Refused(ErrorCode::DeviceRemoved) => {
                // A removed device deletes nothing more; the content stays on it.
                self.transfers.drops.clear();
                self.transfers.drops_failed.clear();
                self.transfers.drops_scan = None;
                self.transfers.stable = None;
            }
            _ => {
                self.drop_waits(address, now);
            }
        }
        Ok(())
    }

    /// A deletion failed: it goes behind the others, and all wait `retryLater`.
    pub(super) fn drop_waits(&mut self, address: [u8; 32], now: u64) {
        self.transfers.schedule.failed(Candidate::Deletion);
        self.transfers.drops_failed.push_back(address);
        self.transfers.drops_at = Some(self.later(now));
    }
}
