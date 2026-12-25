//! The database's quota (`spec/sync.md` sections 6.7 and 10.3): what makes room when it is needed,
//! and the reserve that grants and snapshot headers may use beyond it.

use cairndb_sync::device_list::SyncId;

use crate::access::Access;
use crate::relay::{Refusal, Relay, internal};
use crate::settings::QUOTA_RESERVE;
use crate::store::RelayStore;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// The database's bytes once room was made for `size` more within `limit`, as far as it can be:
    /// batches of removed devices above a cut-off that a reset names go first, up to
    /// [`Settings::deletion_batches`](crate::Settings::deletion_batches). The identity signed that
    /// cut-off, so no later reset raises it, and no device takes those batches in.
    ///
    /// The rest stays. A cut-off that only a removal names can be a thief's, or that of a device
    /// that left, and a reset may bring back what it cut off. A blob may be a file that a record
    /// shows, which the relay cannot see: that it is snapshot content is only its uploader's word.
    pub(crate) fn make_room_for(
        &mut self,
        sync_id: &SyncId,
        size: u64,
        limit: u64,
    ) -> Result<u64, Refusal> {
        let used = self.store.used(sync_id).map_err(internal)?;
        if used.saturating_add(size) <= limit {
            return Ok(used);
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
        self.store.used(sync_id).map_err(internal)
    }

    /// Whether `size` more bytes of a grant or a snapshot header fit, when the database uses
    /// `used`: they may use the reserve too, so that a full quota does not keep out a removal's
    /// keys, nor the header of a snapshot whose content, a blob within the quota, is stored.
    pub(crate) fn fits_with_reserve(&self, used: u64, size: u64) -> bool {
        let quota = self.settings.quota_bytes;
        quota.is_none_or(|quota| used.saturating_add(size) <= quota.saturating_add(QUOTA_RESERVE))
    }
}
