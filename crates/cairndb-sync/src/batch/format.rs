//! A batch's bytes (`spec/encryption.md` sections 9.1 to 9.3): the signed message and the hash
//! that names it, the body and its padded plaintext, the clear header, and the sealed object.

use cairndb_crypto::{
    Key, ObjectKind, PrivateKeys, RandomSource, SIGNATURE_LENGTH, SUITE_1, SignatureLabel, seal,
};
use sha2::{Digest, Sha256};

use crate::device_list::{DeviceId, Hash, SyncId};
use crate::error::Error;
use crate::padded::{pad, unpad};

/// The length of a sealed batch's clear header: `0x01 || suite (u16) || sync id || device id ||
/// number (u64) || epoch (u32)`.
pub const HEADER_LENGTH: usize = 1 + 2 + 16 + 16 + 8 + 4;

/// The longest sealed batch, in bytes: 5 MiB (`spec/sync.md` section 14). A longer one is
/// refused before it is opened.
pub const MAX_SEALED_BATCH_BYTES: usize = 5 << 20;

/// The longest canonical encoding of one transaction, and the most a batch holds in all: 4 MiB
/// (`spec/sync.md` section 14). A batch of that much, padded and sealed, stays under
/// [`MAX_SEALED_BATCH_BYTES`].
pub const MAX_TRANSACTION_BYTES: usize = 4 << 20;

/// The fewest bytes a transaction's canonical encoding can take, rounded down: its six parts
/// with an empty `saw` and one write. A shorter one is refused before the signature is checked,
/// so that a batch cannot claim many tiny transactions, each costing a digest.
pub(crate) const MIN_TRANSACTION_BYTES: usize = 40;

/// The body's bytes before its transactions: signature suite, previous, signature and count.
const BODY_START: usize = 2 + 32 + SIGNATURE_LENGTH + 4;

/// The clear header of a sealed batch (9.3), which the relay reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The suite the batch is sealed in.
    pub suite: u16,
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The device id the batch's transactions were made under.
    pub device_id: DeviceId,
    /// The batch's number among that device id's batches, from 1.
    pub number: u64,
    /// The epoch whose key sealed it.
    pub epoch: u32,
}

impl Header {
    /// Reads the header of a sealed batch, with the first checks of 9.4 step 1: the kind byte,
    /// then the suite.
    ///
    /// # Errors
    ///
    /// [`Error::Tampered`] when the object does not start with the kind byte `0x01` or is shorter
    /// than a header, or names batch number 0; [`Error::UnsupportedSuite`] when its suite is not
    /// suite 1.
    pub fn read(object: &[u8]) -> Result<Self, Error> {
        ObjectKind::Batch
            .check(object)
            .map_err(|_| Error::Tampered)?;
        let suite = object
            .get(1..3)
            .map(|suite| u16::from_be_bytes([suite[0], suite[1]]))
            .ok_or(Error::Tampered)?;
        if suite != SUITE_1 {
            return Err(Error::UnsupportedSuite);
        }
        let header: &[u8; HEADER_LENGTH] = object.first_chunk().ok_or(Error::Tampered)?;
        let number = u64::from_be_bytes(bytes(header, 35));
        if number == 0 {
            return Err(Error::Tampered);
        }
        Ok(Self {
            suite,
            sync_id: bytes(header, 3),
            device_id: bytes(header, 19),
            number,
            epoch: u32::from_be_bytes(bytes(header, 43)),
        })
    }

    /// The header's bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; HEADER_LENGTH] {
        let mut header = [0; HEADER_LENGTH];
        header[0] = ObjectKind::Batch.byte();
        header[1..3].copy_from_slice(&self.suite.to_be_bytes());
        header[3..19].copy_from_slice(&self.sync_id);
        header[19..35].copy_from_slice(&self.device_id);
        header[35..43].copy_from_slice(&self.number.to_be_bytes());
        header[43..].copy_from_slice(&self.epoch.to_be_bytes());
        header
    }
}

/// A signed batch: one or more consecutive transactions of one device id, in their canonical
/// encodings (`spec/storage.md` section 5.6), with the number, the previous batch's hash and the
/// device's signature (9.1, 9.2). It is the same whatever epoch or suite seals it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    sync_id: SyncId,
    device_id: DeviceId,
    number: u64,
    previous: Hash,
    transactions: Vec<Vec<u8>>,
    signature: Vec<u8>,
}

impl Batch {
    /// Signs batch `number` of `device_id` with the device's `keys`: `previous` is the hash of
    /// batch `number - 1` of the same device id (32 zero bytes for batch 1). The signature's
    /// randomness comes from `random`.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    ///
    /// # Panics
    ///
    /// When `number` is 0, `transactions` is empty, or their encodings come to more than
    /// [`MAX_TRANSACTION_BYTES`] together: the sender groups its transactions within these
    /// bounds ([`Gatherer`](super::Gatherer)).
    pub fn sign<R: RandomSource + ?Sized>(
        sync_id: SyncId,
        device_id: DeviceId,
        number: u64,
        previous: Hash,
        transactions: Vec<Vec<u8>>,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Self, R::Error> {
        assert!(number >= 1, "batches are numbered from 1");
        assert!(
            !transactions.is_empty(),
            "a batch holds a transaction or more"
        );
        assert!(
            transactions.iter().map(Vec::len).sum::<usize>() <= MAX_TRANSACTION_BYTES,
            "a batch holds at most 4 MiB of transactions"
        );
        let mut batch = Self {
            sync_id,
            device_id,
            number,
            previous,
            transactions,
            signature: Vec::new(),
        };
        batch.signature = keys
            .sign(SignatureLabel::Batch, &batch.signed_fields(), random)?
            .to_vec();
        Ok(batch)
    }

    /// The database's sync id.
    #[must_use]
    pub fn sync_id(&self) -> SyncId {
        self.sync_id
    }

    /// The device id its transactions were made under.
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// Its number among that device id's batches, from 1.
    #[must_use]
    pub fn number(&self) -> u64 {
        self.number
    }

    /// The hash of the batch before it of the same device id; zeros for batch 1.
    #[must_use]
    pub fn previous(&self) -> Hash {
        self.previous
    }

    /// Its transactions' canonical encodings, in order.
    #[must_use]
    pub fn transactions(&self) -> &[Vec<u8>] {
        &self.transactions
    }

    /// Its transactions' canonical encodings, taken out.
    #[must_use]
    pub fn into_transactions(self) -> Vec<Vec<u8>> {
        self.transactions
    }

    /// The device's hybrid signature over the signed message.
    #[must_use]
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    /// The signed message `M` (9.1): `"cairndb/s1/batch" || 0x00 || signature suite || sync id
    /// || device id || number || previous || k || d1 || … || dk`, where each `d` is a
    /// transaction's digest, the SHA-256 of its canonical encoding.
    #[must_use]
    pub fn signed_message(&self) -> Vec<u8> {
        [
            SignatureLabel::Batch.as_str().as_bytes(),
            &[0],
            &self.signed_fields(),
        ]
        .concat()
    }

    /// The batch's hash, SHA-256 of the signed message: it names the batch's content, whoever
    /// seals or passes it on, and the next batch names it as `previous`.
    #[must_use]
    pub fn hash(&self) -> Hash {
        Sha256::digest(self.signed_message()).into()
    }

    /// Seals the batch (9.3) under `database_key`, the key of `epoch`: the header, then the
    /// padded plaintext sealed under the epoch's batch key with the header as associated data.
    /// `padding_minimum` is the app's `paddingMinimum` (encryption.md section 11), already
    /// checked. The seal's nonce comes from `random`.
    ///
    /// The sealed bytes are made once, before the batch is first sent, and sent unchanged every
    /// time after (`spec/sync.md` section 7.5).
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn seal<R: RandomSource + ?Sized>(
        &self,
        epoch: u32,
        batch_key: &Key,
        padding_minimum: u64,
        random: &R,
    ) -> Result<Vec<u8>, R::Error> {
        let header = Header {
            suite: SUITE_1,
            sync_id: self.sync_id,
            device_id: self.device_id,
            number: self.number,
            epoch,
        }
        .to_bytes();
        let sealed = seal(batch_key, &header, &self.plaintext(padding_minimum), random)?;
        Ok([&header[..], &sealed].concat())
    }

    /// The body (9.2): `signature suite || previous || signature || k`, then each transaction's
    /// length (`u32`) and encoding.
    pub(crate) fn body(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(
            BODY_START
                + self
                    .transactions
                    .iter()
                    .map(|transaction| 4 + transaction.len())
                    .sum::<usize>(),
        );
        body.extend_from_slice(&SUITE_1.to_be_bytes());
        body.extend_from_slice(&self.previous);
        body.extend_from_slice(&self.signature);
        body.extend_from_slice(&count(self.transactions.len()).to_be_bytes());
        for transaction in &self.transactions {
            body.extend_from_slice(&count(transaction.len()).to_be_bytes());
            body.extend_from_slice(transaction);
        }
        body
    }

    /// The plaintext: `length of the body (u32) || body`, padded with zeros (9.2).
    pub(crate) fn plaintext(&self, padding_minimum: u64) -> Vec<u8> {
        pad(&self.body(), padding_minimum)
    }

    /// The batch a plaintext holds, for the header it was sealed with: its padding and body are
    /// checked (9.4 step 3); the signature is not.
    pub(crate) fn from_plaintext(header: &Header, plaintext: &[u8]) -> Result<Self, Error> {
        let body = unpad(plaintext).ok_or(Error::Tampered)?;
        let (fixed, mut rest) = body.split_at_checked(BODY_START).ok_or(Error::Tampered)?;
        let (suite, fixed) = fixed.split_at(2);
        let (previous, fixed) = fixed.split_at(32);
        let (signature, k) = fixed.split_at(SIGNATURE_LENGTH);
        let k = u32::from_be_bytes(k.try_into().expect("four bytes"));
        if k == 0 {
            return Err(Error::Tampered);
        }

        // A claimed count reserves no more than the transactions that fit in what is left.
        let mut transactions = Vec::with_capacity(
            usize::try_from(k).map_or(0, |k| k.min(rest.len() / (4 + MIN_TRANSACTION_BYTES))),
        );
        for _ in 0..k {
            let (length, after) = rest.split_first_chunk::<4>().ok_or(Error::Tampered)?;
            let length =
                usize::try_from(u32::from_be_bytes(*length)).map_err(|_| Error::Tampered)?;
            if !(MIN_TRANSACTION_BYTES..=MAX_TRANSACTION_BYTES).contains(&length) {
                return Err(Error::Tampered);
            }
            let (transaction, after) = after.split_at_checked(length).ok_or(Error::Tampered)?;
            transactions.push(transaction.to_vec());
            rest = after;
        }
        if !rest.is_empty() {
            return Err(Error::Tampered);
        }
        if suite != SUITE_1.to_be_bytes() {
            return Err(Error::UnsupportedSuite);
        }
        Ok(Self {
            sync_id: header.sync_id,
            device_id: header.device_id,
            number: header.number,
            previous: previous.try_into().expect("32 bytes"),
            transactions,
            signature: signature.to_vec(),
        })
    }

    /// The signed fields, after the label and its zero byte.
    pub(crate) fn signed_fields(&self) -> Vec<u8> {
        let mut fields =
            Vec::with_capacity(2 + 16 + 16 + 8 + 32 + 4 + 32 * self.transactions.len());
        fields.extend_from_slice(&SUITE_1.to_be_bytes());
        fields.extend_from_slice(&self.sync_id);
        fields.extend_from_slice(&self.device_id);
        fields.extend_from_slice(&self.number.to_be_bytes());
        fields.extend_from_slice(&self.previous);
        fields.extend_from_slice(&count(self.transactions.len()).to_be_bytes());
        for transaction in &self.transactions {
            fields.extend_from_slice(&Sha256::digest(transaction));
        }
        fields
    }
}

/// A count or length as a `u32`. Batches hold at most 4 MiB of transactions, so it fits.
fn count(n: usize) -> u32 {
    u32::try_from(n).expect("a batch's counts and lengths are under 4 GiB")
}

fn bytes<const N: usize>(header: &[u8; HEADER_LENGTH], at: usize) -> [u8; N] {
    header[at..at + N].try_into().expect("inside the header")
}
