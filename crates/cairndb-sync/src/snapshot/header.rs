//! A snapshot's header (`spec/sync.md` section 8.4, "Header"): its fields, their deterministic
//! CBOR, the signed message, and the key of the snapshot's content.

use std::collections::BTreeMap;

use cairndb_crypto::{
    DeriveLabel, Key, PrivateKeys, PublicKeys, RandomSource, SUITE_1, SignatureLabel, derive,
};

use sha2::{Digest, Sha256};

use super::content::ContentForm;
use crate::cbor::Item;
use crate::compression::Compression;
use crate::device_list::{DeviceId, Fingerprint, Hash, SyncId};
use crate::error::Error;

/// The largest snapshot header a device reads: 64 KiB, as a report (`spec/sync.md` section
/// 14). A larger one is `tooLarge`.
pub const MAX_SNAPSHOT_HEADER_BYTES: usize = 64 << 10;

/// A snapshot's id: 16 random bytes.
pub type SnapshotId = [u8; 16];

/// A snapshot's frontier: for each device id it names, the last batch the content covers, by
/// number (from 1) and hash. An id it does not name counts as number 0, nothing covered.
pub type Frontier = BTreeMap<DeviceId, (u64, Hash)>;

/// What a snapshot's signer signs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderBody {
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The snapshot's id.
    pub snapshot_id: SnapshotId,
    /// The id of the snapshot that was current when it was made, if any.
    pub previous: Option<SnapshotId>,
    /// The heads of the device list the signer held, sorted.
    pub heads: Vec<Hash>,
    /// The last batch of each device id the content covers.
    pub frontier: Frontier,
    /// The epoch whose key the content's key is derived from.
    pub epoch: u32,
    /// The address of the blob that holds the encrypted content (its SHA-256).
    pub address: [u8; 32],
    /// The blob's size in bytes, as it is stored and downloaded.
    pub size: u64,
    /// The content's compression in the blob's stream, and its size before compression.
    pub content: ContentForm,
    /// The fingerprint of the device that signs it.
    pub signer: Fingerprint,
}

/// A snapshot header: `[suite, body, signature]`, the body kept as the bytes that were signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotHeader {
    suite: u16,
    body: HeaderBody,
    body_bytes: Vec<u8>,
    signature: Vec<u8>,
}

impl SnapshotHeader {
    /// Signs `body` with the device's `keys` in suite 1.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn sign<R: RandomSource + ?Sized>(
        body: HeaderBody,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Self, R::Error> {
        let body_bytes = body.encode();
        let signature = keys
            .sign(
                SignatureLabel::Snapshot,
                &signed_fields(SUITE_1, &body_bytes),
                random,
            )?
            .to_vec();
        Ok(Self {
            suite: SUITE_1,
            body,
            body_bytes,
            signature,
        })
    }

    /// A header with the signature given, signed or not: for test vectors, whose signatures are
    /// placeholders.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_signature(body: HeaderBody, signature: Vec<u8>) -> Self {
        Self {
            suite: SUITE_1,
            body_bytes: body.encode(),
            body,
            signature,
        }
    }

    /// Reads a header, refusing any other form. Its signature is checked by
    /// [`SnapshotHeader::verify`].
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] when the bytes are not a header in deterministic CBOR with its
    /// fields: a frontier number of 0, an epoch that does not fit in 32 bits, or heads that are
    /// not sorted are not in form; [`Error::UnsupportedSuite`] for a suite other than suite 1.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_SNAPSHOT_HEADER_BYTES {
            return Err(Error::TooLarge);
        }
        let Item::Array(items) = Item::decode(bytes).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let [suite, Item::Bytes(body_bytes), Item::Bytes(signature)] =
            <[Item; 3]>::try_from(items).map_err(|_| Error::Malformed)?
        else {
            return Err(Error::Malformed);
        };
        if unsigned(&suite)? != u64::from(SUITE_1) {
            return Err(Error::UnsupportedSuite);
        }
        let body = HeaderBody::decode(&body_bytes)?;
        Ok(Self {
            suite: SUITE_1,
            body,
            body_bytes,
            signature,
        })
    }

    /// The header's encoding: `[suite, body, signature]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        Item::Array(vec![
            Item::Unsigned(u64::from(self.suite)),
            Item::Bytes(self.body_bytes.clone()),
            Item::Bytes(self.signature.clone()),
        ])
        .encode()
    }

    /// The signed message: `"cairndb/s1/snapshot" || 0x00 || suite (u16) || body`.
    #[must_use]
    pub fn signed_message(&self) -> Vec<u8> {
        [
            SignatureLabel::Snapshot.as_str().as_bytes(),
            &[0],
            &signed_fields(self.suite, &self.body_bytes),
        ]
        .concat()
    }

    /// The header's body.
    #[must_use]
    pub fn body(&self) -> &HeaderBody {
        &self.body
    }

    /// The SHA-256 of the body's bytes: what tells two headers of one snapshot id apart.
    #[must_use]
    pub fn hash(&self) -> Hash {
        Sha256::digest(&self.body_bytes).into()
    }

    /// The body's bytes, as signed.
    #[must_use]
    pub fn body_bytes(&self) -> &[u8] {
        &self.body_bytes
    }

    /// Checks the signature under the signer's `keys`.
    ///
    /// # Errors
    ///
    /// [`Error::BadSignature`] when it does not check.
    pub fn verify(&self, keys: &PublicKeys) -> Result<(), Error> {
        keys.verify(
            SignatureLabel::Snapshot,
            &signed_fields(self.suite, &self.body_bytes),
            &self.signature,
        )
        .map_err(|_| Error::BadSignature)
    }
}

/// The key of a snapshot's content: `derive(epoch's database key, "snapshot-key", sync id ||
/// epoch (u32) || snapshot id)` (8.4, "Content"). The content is encrypted under it as an
/// attachment's stream is (`spec/encryption.md` section 10).
#[must_use]
pub fn snapshot_key(
    database_key: &Key,
    sync_id: &SyncId,
    epoch: u32,
    snapshot_id: &SnapshotId,
) -> Key {
    let context = [&sync_id[..], &epoch.to_be_bytes(), &snapshot_id[..]].concat();
    derive(database_key.as_bytes(), DeriveLabel::SnapshotKey, &context)
}

/// What a signature covers after the label: `suite (u16) || body`.
fn signed_fields(suite: u16, body: &[u8]) -> Vec<u8> {
    [&suite.to_be_bytes()[..], body].concat()
}

impl HeaderBody {
    /// The body's deterministic CBOR: `[syncId, snapshotId, previous, heads, frontier, epoch,
    /// address, size, compression, contentSize, signer]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let bytes = |b: &[u8]| Item::Bytes(b.to_vec());
        Item::Array(vec![
            bytes(&self.sync_id),
            bytes(&self.snapshot_id),
            self.previous.map_or(Item::Null, |id| bytes(&id)),
            Item::Array(self.heads.iter().map(|hash| bytes(hash)).collect()),
            Item::Map(
                self.frontier
                    .iter()
                    .map(|(id, (number, hash))| {
                        (
                            bytes(id),
                            Item::Array(vec![Item::Unsigned(*number), bytes(hash)]),
                        )
                    })
                    .collect(),
            ),
            Item::Unsigned(u64::from(self.epoch)),
            bytes(&self.address),
            Item::Unsigned(self.size),
            Item::Unsigned(u64::from(self.content.compression.number())),
            Item::Unsigned(self.content.size),
            bytes(&self.signer),
        ])
        .encode()
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let Item::Array(items) = Item::decode(bytes).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let [
            sync_id,
            snapshot_id,
            previous,
            heads,
            frontier,
            epoch,
            address,
            size,
            compression,
            content_size,
            signer,
        ] = <[Item; 11]>::try_from(items).map_err(|_| Error::Malformed)?;
        let previous = match previous {
            Item::Null => None,
            item => Some(fixed(&item)?),
        };
        let Item::Array(heads) = heads else {
            return Err(Error::Malformed);
        };
        let heads: Vec<Hash> = heads.iter().map(fixed).collect::<Result<_, _>>()?;
        if heads.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(Error::Malformed);
        }
        let Item::Map(pairs) = frontier else {
            return Err(Error::Malformed);
        };
        let mut frontier = Frontier::new();
        for (id, batch) in &pairs {
            let Item::Array(batch) = batch else {
                return Err(Error::Malformed);
            };
            let [number, hash] = batch.as_slice() else {
                return Err(Error::Malformed);
            };
            let number = unsigned(number)?;
            if number == 0 {
                return Err(Error::Malformed);
            }
            frontier.insert(fixed(id)?, (number, fixed(hash)?));
        }
        Ok(Self {
            sync_id: fixed(&sync_id)?,
            snapshot_id: fixed(&snapshot_id)?,
            previous,
            heads,
            frontier,
            epoch: u32::try_from(unsigned(&epoch)?).map_err(|_| Error::Malformed)?,
            address: fixed(&address)?,
            size: unsigned(&size)?,
            // One this version does not know is read: the snapshot counts all the same.
            content: ContentForm {
                compression: u8::try_from(unsigned(&compression)?)
                    .map(Compression::from_number)
                    .map_err(|_| Error::Malformed)?,
                size: unsigned(&content_size)?,
            },
            signer: fixed(&signer)?,
        })
    }
}

fn unsigned(item: &Item) -> Result<u64, Error> {
    match item {
        Item::Unsigned(n) => Ok(*n),
        _ => Err(Error::Malformed),
    }
}

/// A byte string of exactly `N` bytes.
fn fixed<const N: usize>(item: &Item) -> Result<[u8; N], Error> {
    match item {
        Item::Bytes(bytes) => bytes.as_slice().try_into().map_err(|_| Error::Malformed),
        _ => Err(Error::Malformed),
    }
}
