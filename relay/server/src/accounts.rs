//! The app's accounts (`spec/sync.md` section 10.4): how much one account stores, its limit, and
//! the deletion of its data. An account is what the admission policy counts a database under,
//! such as the subject of an admission token; the relay keeps only its SHA-256.
//!
//! The app's server asks for these, never a device: the program that serves the relay checks who
//! asks.

use std::collections::BTreeSet;

use cairndb_sync::device_list::SyncId;
use cairndb_sync::protocol::ErrorCode;

use crate::access::Access;
use crate::relay::{Output, Relay, sha256};
use crate::settings::MINUTE;
use crate::store::{RelayStore, Reserve};
use crate::transaction::failed;

/// The wait between two parts of the removal of deleted databases' content, in milliseconds.
/// Devices' requests are served in between.
const PURGE_INTERVAL: u64 = 100;

/// The highest limit an account may have: 2^53 - 1 bytes. A server that reads JSON numbers as
/// floating point, as JavaScript does, would get a higher one rounded.
pub const MAX_ACCOUNT_BYTES: u64 = (1 << 53) - 1;

/// What an account stores and may store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    /// The bytes its databases use together, counted as a database's quota counts them (10.3).
    pub used: u64,
    /// The bytes they may use together: its own limit, or
    /// [`Settings::account_bytes`](crate::Settings::account_bytes); `None` for no limit.
    pub limit: Option<u64>,
    /// How many databases it has on the relay.
    pub databases: u64,
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// What `account` stores and may store. One the relay does not know stores nothing.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn account(&self, account: &[u8]) -> Result<Account, ErrorCode> {
        let account = sha256(account);
        let record = self.store.account(&account).map_err(failed)?;
        Ok(Account {
            used: record.used,
            limit: self.limit_of(&record),
            databases: self.store.admitted(&account).map_err(failed)?,
        })
    }

    /// Sets how many bytes the databases of `account` may use together; `None` puts it back on
    /// [`Settings::account_bytes`](crate::Settings::account_bytes). A limit may be set before
    /// the account has a database, and it deletes nothing: an account at or over its limit can
    /// read everything and add nothing.
    ///
    /// # Errors
    ///
    /// `malformed` for a limit over [`MAX_ACCOUNT_BYTES`]; `internal` when the store fails.
    pub fn set_account_limit(
        &mut self,
        account: &[u8],
        limit: Option<u64>,
    ) -> Result<Account, ErrorCode> {
        if limit.is_some_and(|limit| limit > MAX_ACCOUNT_BYTES) {
            return Err(ErrorCode::Malformed);
        }
        let hash = sha256(account);
        self.atomically(|relay| {
            let before = relay.store.account(&hash).map_err(failed)?;
            relay
                .store
                .set_account_limit(&hash, limit)
                .map_err(failed)?;
            // A new limit comes with its whole reserve. The same limit sent again does not, so
            // that a server which repeats it does not let a device add without end.
            if before.limit != limit {
                relay
                    .store
                    .set_account_reserve(&hash, Reserve::default())
                    .map_err(failed)?;
            }
            Ok(())
        })?;
        self.account(account)
    }

    /// Deletes every database of `account`, and its limit, as if the relay had never known it.
    /// The databases are gone for every device at once: connections that have one open get
    /// `goodbye` `sessionExpired` and are closed, and the next login is refused with
    /// `unknownDatabase`. Devices keep their copies. The content is removed from the store in
    /// parts, by the next calls of [`Relay::tick`].
    ///
    /// # Errors
    ///
    /// `internal` when the store fails: nothing is deleted then.
    pub fn delete_account(&mut self, account: &[u8], now: u64) -> Result<Vec<Output>, ErrorCode> {
        let hash = sha256(account);
        let gone = self.atomically(|relay| relay.store.drop_account(&hash).map_err(failed))?;
        let gone: BTreeSet<SyncId> = gone.into_iter().collect();
        for sync_id in &gone {
            self.databases.remove(sync_id);
            self.removals_first.remove(sync_id);
        }
        if !gone.is_empty() {
            self.purging = true;
            self.next_purge = now;
        }
        Ok(self.close_sessions(now, |sync_id, _| gone.contains(sync_id)))
    }

    /// Removes a part of the content of deleted databases, if any is left and it is time.
    pub(crate) fn purge(&mut self, now: u64) {
        if now < self.next_purge {
            return;
        }
        match self.atomically(|relay| relay.store.purge_dropped().map_err(failed)) {
            Ok(more) => {
                self.purging = more;
                // With nothing left, the next deletion sets the time.
                self.next_purge = if more {
                    now.saturating_add(PURGE_INTERVAL)
                } else {
                    u64::MAX
                };
            }
            Err(_) => self.next_purge = now.saturating_add(MINUTE),
        }
    }
}
