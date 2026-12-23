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
        if transactions.is_empty()
            || transactions.iter().map(Vec::len).sum::<usize>() > MAX_TRANSACTION_BYTES
        {
            return Err(invalid());
        }
        let mut last_write = self.last_write;
        for transaction in &transactions {
            if transaction.len() < MIN_TRANSACTION_BYTES {
                return Err(invalid());
            }
            let span = span(transaction).ok_or_else(invalid)?;
            if span.device_id != self.device_id || Some(span.first) != last_write.checked_add(1) {
                return Err(invalid());
            }
            last_write = span.last;
        }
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
}
