//! A batch's bytes (`spec/encryption.md` sections 9.1 to 9.3): the signed message and the hash
//! that names it, the body and its padded plaintext, the clear header, and the sealed object. The
//! payload inside the body is the `content` module's.

use cairndb_crypto::{
    Key, ObjectKind, PrivateKeys, PublicKeys, RandomSource, SIGNATURE_LENGTH, SUITE_1,
    SignatureLabel, seal,
};
use sha2::{Digest, Sha256};

use super::content::{Content, Payload};
use crate::compression::Compression;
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

/// The body's bytes before its payload: signature suite, previous, signature, compression and
/// the content's length.
pub(super) const BODY_START: usize = 2 + 32 + SIGNATURE_LENGTH + 1 + 4;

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
/// device's signature (9.1, 9.2), and the payload that carries them, which the signature covers. It
/// is the same whatever epoch or suite seals it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    sync_id: SyncId,
    device_id: DeviceId,
    number: u64,
    previous: Hash,
    content: Content,
    signature: Vec<u8>,
}

/// A body whose signature is not checked yet: nothing of its payload is read.
pub(super) struct SignedBody {
    previous: Hash,
    signature: Vec<u8>,
    payload: Payload,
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
    /// When `number` is 0.
    pub fn sign<R: RandomSource + ?Sized>(
        sync_id: SyncId,
        device_id: DeviceId,
        number: u64,
        previous: Hash,
        content: Content,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Self, R::Error> {
        assert!(number >= 1, "batches are numbered from 1");
        Self::unsigned(sync_id, device_id, number, previous, content).signed(keys, random)
    }

    /// The batch before [`Batch::signed`]: it has its hash already.
    pub(super) fn unsigned(
        sync_id: SyncId,
        device_id: DeviceId,
        number: u64,
        previous: Hash,
        content: Content,
    ) -> Self {
        Self {
            sync_id,
            device_id,
            number,
            previous,
            content,
            signature: Vec::new(),
        }
    }

    /// This batch with a signature of `keys`.
    pub(super) fn signed<R: RandomSource + ?Sized>(
        mut self,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Self, R::Error> {
        self.signature = keys
            .sign(SignatureLabel::Batch, &self.signed_fields(), random)?
            .to_vec();
        Ok(self)
    }

    /// Its content, taken out.
    pub(super) fn into_content(self) -> Content {
        self.content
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
        self.content.transactions()
    }

    /// Its transactions' canonical encodings, taken out.
    #[must_use]
    pub fn into_transactions(self) -> Vec<Vec<u8>> {
        self.content.into_transactions()
    }

    /// How its payload is compressed.
    #[must_use]
    pub fn compression(&self) -> Compression {
        self.content.payload().compression
    }

    /// The device's hybrid signature over the signed message.
    #[must_use]
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    /// The signed message `M` (9.1): `"cairndb/s1/batch" || 0x00 || signature suite || sync id
    /// || device id || number || previous || compression || content length || SHA-256(payload)`.
    #[must_use]
    pub fn signed_message(&self) -> Vec<u8> {
        [
            SignatureLabel::Batch.as_str().as_bytes(),
            &[0],
            &self.signed_fields(),
        ]
        .concat()
    }

    /// The batch's hash, SHA-256 of the signed message: it names the batch's payload, whoever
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
    /// The sealed bytes are made before the batch is first sent, and sent unchanged every time
    /// after (`spec/sync.md` section 7.5). Only for a relay that lost the batch are they made anew.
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

    /// The body (9.2): `signature suite || previous || signature || compression || content
    /// length || payload`.
    pub(crate) fn body(&self) -> Vec<u8> {
        let payload = self.content.payload();
        let mut body = Vec::with_capacity(BODY_START + payload.bytes.len());
        body.extend_from_slice(&SUITE_1.to_be_bytes());
        body.extend_from_slice(&self.previous);
        body.extend_from_slice(&self.signature);
        body.push(payload.compression.number());
        body.extend_from_slice(&payload.content_length.to_be_bytes());
        body.extend_from_slice(&payload.bytes);
        body
    }

    /// The plaintext: `length of the body (u32) || body`, padded with zeros (9.2).
    pub(crate) fn plaintext(&self, padding_minimum: u64) -> Vec<u8> {
        pad(&self.body(), padding_minimum)
    }

    /// The signed fields, after the label and its zero byte.
    fn signed_fields(&self) -> Vec<u8> {
        signed_fields(
            &self.sync_id,
            &self.device_id,
            self.number,
            &self.previous,
            self.content.payload(),
        )
    }
}

impl SignedBody {
    /// The body a plaintext holds: its padding, its length and its signature's suite are checked
    /// (9.4 step 3).
    pub(super) fn from_plaintext(plaintext: &[u8]) -> Result<Self, Error> {
        let body = unpad(plaintext).ok_or(Error::Tampered)?;
        let (fixed, payload) = body.split_at_checked(BODY_START).ok_or(Error::Tampered)?;
        let (suite, fixed) = fixed.split_at(2);
        let (previous, fixed) = fixed.split_at(32);
        let (signature, fixed) = fixed.split_at(SIGNATURE_LENGTH);
        let (compression, content_length) = fixed.split_at(1);
        if suite != SUITE_1.to_be_bytes() {
            return Err(Error::UnsupportedSuite);
        }
        Ok(Self {
            previous: previous.try_into().expect("32 bytes"),
            signature: signature.to_vec(),
            payload: Payload {
                compression: Compression::from_number(compression[0]),
                content_length: u32::from_be_bytes(content_length.try_into().expect("four bytes")),
                bytes: payload.to_vec(),
            },
        })
    }

    /// Checks the signature under the `signer`'s keys, for the header the body was sealed with,
    /// and only then reads the payload (9.4 step 5).
    ///
    /// # Errors
    ///
    /// [`Error::BadSignature`] when the signature does not check, and then as
    /// [`Content::unpack`].
    pub(super) fn verify(self, header: &Header, signer: &PublicKeys) -> Result<Batch, Error> {
        let fields = signed_fields(
            &header.sync_id,
            &header.device_id,
            header.number,
            &self.previous,
            &self.payload,
        );
        signer
            .verify(SignatureLabel::Batch, &fields, &self.signature)
            .map_err(|_| Error::BadSignature)?;
        Ok(Batch {
            sync_id: header.sync_id,
            device_id: header.device_id,
            number: header.number,
            previous: self.previous,
            content: Content::unpack(self.payload)?,
            signature: self.signature,
        })
    }
}

/// `signature suite || sync id || device id || number || previous || compression || content
/// length || SHA-256(payload)`.
fn signed_fields(
    sync_id: &SyncId,
    device_id: &DeviceId,
    number: u64,
    previous: &Hash,
    payload: &Payload,
) -> Vec<u8> {
    [
        &SUITE_1.to_be_bytes()[..],
        sync_id,
        device_id,
        &number.to_be_bytes(),
        previous,
        &[payload.compression.number()],
        &payload.content_length.to_be_bytes(),
        &Sha256::digest(&payload.bytes),
    ]
    .concat()
}

fn bytes<const N: usize>(header: &[u8; HEADER_LENGTH], at: usize) -> [u8; N] {
    header[at..at + N].try_into().expect("inside the header")
}
