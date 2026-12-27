//! The quota of a database and the limit of its account (`spec/sync.md` sections 6.7, 10.3 and
//! 10.4): the room left under both, what makes room when it is needed, and the reserve that
//! grants and snapshot headers may use beyond them.

use cairndb_sync::device_list::{Hash, SyncId};

use crate::access::Access;
use crate::relay::{Refusal, Relay, internal};
use crate::settings::QUOTA_RESERVE;
use crate::store::{AccountRecord, RelayStore, Reserve};

/// The room a database has left, under its own quota and its account's limit. A request reads it
/// once and keeps it up to date with what it stores.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Room {
    /// The bytes the database uses.
    used: u64,
    /// The bytes it may use, if limited.
    quota: Option<u64>,
    /// The room its account has left, if the account has a limit.
    account: Option<AccountRoom>,
}

/// The room an account with a limit has left, over all its databases.
#[derive(Clone, Copy, Debug)]
struct AccountRoom {
    account: Hash,
    used: u64,
    limit: u64,
    /// The bytes of grants and snapshot headers stored past the limit since the account was last
    /// within it. They are counted by themselves, not from the limit: a limit may be set far
    /// below what is used, and a device must still be removable then.
    reserve_used: u64,
}

impl Room {
    /// Whether `size` more bytes of a batch or a blob fit.
    pub(crate) fn fits(&self, size: u64) -> bool {
        self.quota
            .is_none_or(|quota| self.used.saturating_add(size) <= quota)
            && self.account.is_none_or(|account| account.fits(size))
    }

    /// Whether `size` more bytes of a grant or a snapshot header fit. They may use the reserve
    /// too, so that a full quota does not keep out a removal's keys, nor the header of a snapshot
    /// whose content, a blob within the quota, is stored.
    pub(crate) fn fits_with_reserve(&self, size: u64) -> bool {
        self.quota.is_none_or(|quota| {
            self.used.saturating_add(size) <= quota.saturating_add(QUOTA_RESERVE)
        }) && self.account.is_none_or(|account| {
            account.fits(size) || account.reserve_used.saturating_add(size) <= QUOTA_RESERVE
        })
    }

    /// Counts `size` bytes just stored.
    pub(crate) fn add(&mut self, size: u64) {
        self.used = self.used.saturating_add(size);
        if let Some(account) = &mut self.account {
            account.used = account.used.saturating_add(size);
        }
    }
}

impl AccountRoom {
    fn fits(&self, size: u64) -> bool {
        self.used.saturating_add(size) <= self.limit
    }
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// The room the database has left now.
    pub(crate) fn room(&mut self, sync_id: &SyncId) -> Result<Room, Refusal> {
        let account = match self.database(sync_id)?.record.admission {
            Some(account) => self.account_room(account)?,
            None => None,
        };
        Ok(Room {
            used: self.store.used(sync_id).map_err(internal)?,
            quota: self.settings.quota_bytes,
            account,
        })
    }

    /// The limit that holds for an account: its own, or the operator's default.
    pub(crate) fn limit_of(&self, record: &AccountRecord) -> Option<u64> {
        record.limit.or(self.settings.account_bytes)
    }

    /// The room `account` has left, if it has a limit. An account within its limit has its whole
    /// reserve again, and that is stored: what then takes it past the limit may be a report,
    /// which uses no reserve.
    fn account_room(&mut self, account: Hash) -> Result<Option<AccountRoom>, Refusal> {
        let record = self.store.account(&account).map_err(internal)?;
        let Some(limit) = self.limit_of(&record) else {
            return Ok(None);
        };
        let mut reserve_used = record.reserve.used;
        if reserve_used > 0 && (record.used <= limit || record.reserve.limit != limit) {
            reserve_used = 0;
            self.store
                .set_account_reserve(&account, Reserve::default())
                .map_err(internal)?;
        }
        Ok(Some(AccountRoom {
            account,
            used: record.used,
            limit,
            reserve_used,
        }))
    }

    /// Whether `account` may get a new database with `size` bytes of grants: one at its limit
    /// adds nothing, not even a database with none.
    pub(crate) fn account_may_create(&mut self, account: Hash, size: u64) -> Result<bool, Refusal> {
        let room = self.account_room(account)?;
        Ok(room.is_none_or(|room| room.used < room.limit && room.fits(size)))
    }

    /// The database's room once room was made for `size` more bytes, as far as it can be:
    /// batches of removed devices above a cut-off that a reset names go first, up to
    /// [`Settings::deletion_batches`](crate::Settings::deletion_batches). The identity signed that
    /// cut-off, so no later reset raises it, and no device takes those batches in.
    ///
    /// The rest stays. A cut-off that only a removal names can be a thief's, or that of a device
    /// that left, and a reset may bring back what it cut off. A blob may be a file that a record
    /// shows, which the relay cannot see: that it is snapshot content is only its uploader's word.
    /// Nothing of the account's other databases goes.
    pub(crate) fn make_room_for(&mut self, sync_id: &SyncId, size: u64) -> Result<Room, Refusal> {
        let room = self.room(sync_id)?;
        if room.fits(size) {
            return Ok(room);
        }
        let named = self.database(sync_id)?.named_by_resets();
        let heads = self.store.batch_heads(sync_id).map_err(internal)?;
        let mut budget = self.settings.deletion_batches;
        for (id, cutoff) in named {
            if budget > 0 && heads.get(&id).is_some_and(|head| *head > cutoff) {
                budget -= self
                    .store
                    .delete_batches_above(sync_id, &id, cutoff, budget)
                    .map_err(internal)?;
            }
        }
        self.room(sync_id)
    }

    /// Counts in `room` a grant or a snapshot header of `size` bytes, in the transaction that
    /// stores it. One that does not fit the account's limit is added to the reserve it used.
    pub(crate) fn use_room(&mut self, room: &mut Room, size: u64) -> Result<(), Refusal> {
        if let Some(account) = &mut room.account
            && !account.fits(size)
        {
            account.reserve_used = account.reserve_used.saturating_add(size);
            self.store
                .set_account_reserve(
                    &account.account,
                    Reserve {
                        used: account.reserve_used,
                        limit: account.limit,
                    },
                )
                .map_err(internal)?;
        }
        room.add(size);
        Ok(())
    }
}
