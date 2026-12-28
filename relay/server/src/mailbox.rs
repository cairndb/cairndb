//! The pairing mailbox (`spec/sync.md` section 9.4): four write-once slots per mailbox id, no
//! login needed, deleted 10 minutes after the first put, and limited per address.

use cairndb_sync::protocol::{Body, ErrorCode, Value};

use crate::access::Access;
use crate::relay::{ConnectionId, Refusal, Relay, internal};
use crate::settings::{MAILBOX_LIFETIME, MAILBOX_SLOTS, MINUTE};
use crate::store::RelayStore;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `mailboxPut`: a slot is written once; the same bytes again are `ok`, other bytes
    /// `slotTaken`.
    pub(crate) fn mailbox_put(
        &mut self,
        connection: ConnectionId,
        mailbox: [u8; 16],
        slot: u64,
        body: &[u8],
        now: u64,
    ) -> Result<Body, Refusal> {
        self.mailbox_request(connection, slot, now)?;
        match self.store.mailbox_slot(&mailbox, slot).map_err(internal)? {
            Some(held) if held == body => Ok(Body::Ok),
            Some(_) => Err(ErrorCode::SlotTaken.into()),
            None => {
                self.store
                    .put_mailbox_slot(&mailbox, slot, body, now)
                    .map_err(internal)?;
                self.mailbox_due = self.mailbox_due.min(now.saturating_add(MAILBOX_LIFETIME));
                Ok(Body::Ok)
            }
        }
    }

    /// `mailboxGet`: the slot's body, or null.
    pub(crate) fn mailbox_get(
        &mut self,
        connection: ConnectionId,
        mailbox: [u8; 16],
        slot: u64,
        now: u64,
    ) -> Result<Body, Refusal> {
        self.mailbox_request(connection, slot, now)?;
        let body = self.store.mailbox_slot(&mailbox, slot).map_err(internal)?;
        Ok(Body::MailboxBody { body })
    }

    /// What every mailbox request checks: the address's rate and the slot's number. Mailboxes
    /// past their 10 minutes are deleted first, so none outlives them.
    fn mailbox_request(
        &mut self,
        connection: ConnectionId,
        slot: u64,
        now: u64,
    ) -> Result<(), Refusal> {
        let address = self.connections[&connection].address;
        let per_minute = self.settings.mailbox_requests_per_minute;
        if let Err(wait) = self.limits.mailbox(address, per_minute, now) {
            return Err(Refusal::with(ErrorCode::RateLimited, Value::Uint(wait)));
        }
        if !MAILBOX_SLOTS.contains(&slot) {
            return Err(ErrorCode::Malformed.into());
        }
        match now.checked_sub(MAILBOX_LIFETIME) {
            Some(until) => self.store.delete_mailboxes_until(until).map_err(internal),
            None => Ok(()),
        }
    }

    /// Deletes the mailboxes past their 10 minutes.
    pub(crate) fn sweep_mailboxes(&mut self, now: u64) {
        // A failure leaves them for the next sweep; requests delete them first anyway.
        if let Some(until) = now.checked_sub(MAILBOX_LIFETIME) {
            let _ = self.store.delete_mailboxes_until(until);
        }
        if self.mailbox_due <= now {
            self.find_mailbox_due(now);
        }
    }

    /// Finds in the store when the oldest mailbox is past its lifetime.
    pub(crate) fn find_mailbox_due(&mut self, now: u64) {
        self.mailbox_due = match self.store.oldest_mailbox() {
            Ok(None) => u64::MAX,
            Ok(Some(created)) if created.saturating_add(MAILBOX_LIFETIME) > now => {
                created.saturating_add(MAILBOX_LIFETIME)
            }
            // One that could not be deleted, or found, is tried again in a minute.
            Ok(Some(_)) | Err(_) => now.saturating_add(MINUTE),
        };
    }
}
