//! The end of a device's own chain of batches under one of its device ids (`spec/sync.md`
//! section 7.5, "Sealing"): the next batch's number and `previous`, and where its writes must
//! start. The caller keeps it in the database and in the record outside the file, and moves it
//! on only once the batch it signed is recorded.

use cairndb_crypto::{PrivateKeys, RandomSource};

use super::content::{Content, MIN_TRANSACTION_BYTES, Packing};
use super::format::{Batch, MAX_TRANSACTION_BYTES};
use super::transaction::span;
use crate::device_list::{DeviceId, Hash, SyncId};
use crate::error::{Error, SendError};

/// The last batch a device signed under one of its device ids: numbered from 1 with no holes,
/// each naming the hash of the one before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnChain {
    /// The device id.
    pub device_id: DeviceId,
    /// The number of the last batch signed; 0 when none is.
    pub number: u64,
    /// The last batch's hash; zeros when none is.
    pub hash: Hash,
    /// The last write number the last batch holds; 0 when none is.
    pub last_write: u64,
}

impl OwnChain {
    /// The chain of `device_id` before its first batch.
    #[must_use]
    pub fn new(device_id: DeviceId) -> Self {
        Self {
            device_id,
            number: 0,
            hash: [0; 32],
            last_write: 0,
        }
    }

    /// Signs the next batch of the chain with the device's `keys`, and returns it with the
    /// chain moved past it. The transactions must be this device id's next ones: made under it,
    /// consecutive, the first just after the chain's last write, at most 4 MiB together. They are
    /// packed as `packing` says.
    ///
    /// # Errors
    ///
    /// [`SendError::Refused`] with [`Error::InvalidValue`] when the transactions are none, too
    /// large together, or do not continue the chain; [`SendError::Random`] when `random` has no
    /// random bytes to give.
    pub fn sign_next<R: RandomSource + ?Sized>(
        &self,
        sync_id: SyncId,
        transactions: Vec<Vec<u8>>,
        packing: Packing,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<(Batch, Self), SendError<R::Error>> {
        let invalid = || SendError::Refused(Error::InvalidValue);
        let last_write = self.last_write_with(&transactions).ok_or_else(invalid)?;
        let number = self.number.checked_add(1).ok_or_else(invalid)?;
        let batch = Batch::sign(
            sync_id,
            self.device_id,
            number,
            self.hash,
            Content::pack(transactions, packing),
            keys,
            random,
        )
        .map_err(SendError::Random)?;
        let next = Self {
            device_id: self.device_id,
            number,
            hash: batch.hash(),
            last_write,
        };
        Ok((batch, next))
    }

    /// Makes the next batch of the chain, whose `hash` is known, once more from its
    /// `transactions`, for a relay that lost it (`spec/sync.md` section 7.5, "A relay that lost
    /// data"): the same signed message, with a new signature of the device's `keys`. `None` when
    /// they do not give a batch with that hash: another one MUST NOT be signed under its number.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn sign_again<R: RandomSource + ?Sized>(
        &self,
        sync_id: SyncId,
        transactions: Vec<Vec<u8>>,
        hash: &Hash,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Option<Batch>, R::Error> {
        let Some(number) = self.number.checked_add(1) else {
            return Ok(None);
        };
        if self.last_write_with(&transactions).is_none() {
            return Ok(None);
        }
        let unsigned =
            |content| Batch::unsigned(sync_id, self.device_id, number, self.hash, content);
        let mut batch = unsigned(Content::plain(transactions));
        if batch.hash() != *hash {
            batch = unsigned(batch.into_content().compressed());
        }
        if batch.hash() != *hash {
            return Ok(None);
        }
        batch.signed(keys, random).map(Some)
    }

    /// The last write of `transactions` if they can be the chain's next batch: one or more made
    /// under its id, consecutive, the first just after its last write, at most 4 MiB together.
    fn last_write_with(&self, transactions: &[Vec<u8>]) -> Option<u64> {
        if transactions.is_empty()
            || transactions.iter().map(Vec::len).sum::<usize>() > MAX_TRANSACTION_BYTES
        {
            return None;
        }
        let mut last_write = self.last_write;
        for transaction in transactions {
            if transaction.len() < MIN_TRANSACTION_BYTES {
                return None;
            }
            let span = span(transaction)?;
            if span.device_id != self.device_id || Some(span.first) != last_write.checked_add(1) {
                return None;
            }
            last_write = span.last;
        }
        Some(last_write)
    }
}
