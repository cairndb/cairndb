//! Device list entries (`spec/sync.md` section 6.1): their fields, their deterministic CBOR, the
//! signed message, the hash that names them, and a device's id from its keys.

use std::collections::BTreeMap;

use cairndb_crypto::{
    ED25519_PUBLIC_KEY_LENGTH, HashLabel, MLDSA65_PUBLIC_KEY_LENGTH, PrivateKeys, PublicKeys,
    RandomSource, SUITE_1, SignatureLabel, XWING_PUBLIC_KEY_LENGTH, fingerprint, labelled_hash,
};
use sha2::{Digest, Sha256};

use crate::cbor::Item;
use crate::error::Error;

/// The longest entry, in bytes: 64 KiB (`spec/sync.md` section 14). A `create`, the longest
/// kind, is about 7.1 KiB in suite 1.
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;

/// The most device ids a `create` of this crate names (`spec/sync.md` section 14): an entry
/// that removes the device gives the cut-off of each, and must stay below [`MAX_ENTRY_BYTES`].
pub const MAX_FIRST_DEVICE_IDS: usize = 512;

/// A SHA-256 hash: an entry's name in parents and heads, or a batch's hash in a cut-off.
pub type Hash = [u8; 32];
/// The fingerprint of a device's or the identity's keys (`spec/encryption.md` section 4.3).
pub type Fingerprint = [u8; 32];
/// A device id: 16 bytes, the id a device's writes carry.
pub type DeviceId = [u8; 16];
/// A database's sync id: 16 random bytes.
pub type SyncId = [u8; 16];

/// A device list entry: `[suite, body, signature]`, the body kept as the bytes that were signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    suite: u16,
    body: Body,
    body_bytes: Vec<u8>,
    signature: Vec<u8>,
}

/// An entry's body: what its signer signs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    /// The database's sync id.
    pub sync_id: SyncId,
    /// 1 for `create`; otherwise one more than the highest number among the parents.
    pub number: u64,
    /// The hashes of the heads its signer held, sorted (none for `create`).
    pub parents: Vec<Hash>,
    /// The fingerprint of the identity or of the device that signs it.
    pub signer: Fingerprint,
    /// The kind of entry and its fields.
    pub kind: Kind,
}

/// The kinds of entry, with their fields (section 6.1's table).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Kind 1: the identity creates the database's list, with its first device.
    Create {
        /// The database's suite.
        suite: u16,
        /// The identity's public keys.
        identity_keys: KeyBytes,
        /// The first device's public keys.
        device_keys: KeyBytes,
        /// The ids the first device's log already uses: sorted, not empty.
        device_ids: Vec<DeviceId>,
        /// Epoch 1's key check value.
        key_check: [u8; 32],
        /// The grant of epoch 1's key to the identity.
        identity_grant: Vec<u8>,
    },
    /// Kind 2: a device or the identity adds a device.
    AddDevice {
        /// The added device's public keys; its one device id is derived from them.
        device_keys: KeyBytes,
    },
    /// Kind 4: a device or the identity removes a device.
    RemoveDevice {
        /// The removed device's fingerprint.
        device: Fingerprint,
        /// For each of its device ids, the last batch that stays accepted.
        cutoffs: BTreeMap<DeviceId, LastBatch>,
        /// The epoch it starts: none when a device removes itself.
        epoch: Option<EpochStart>,
    },
    /// Kind 5: a device or the identity starts a new epoch.
    Rotate(EpochStart),
    /// Kind 6: the identity restates the list with the recovery words.
    Reset {
        /// The fingerprints of the devices it keeps: sorted, not empty.
        keep: Vec<Fingerprint>,
        /// For each device id of the known devices it does not keep, the last accepted batch.
        cutoffs: BTreeMap<DeviceId, LastBatch>,
        /// The epoch it starts.
        epoch: EpochStart,
    },
}

/// The fields of an entry that starts an epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpochStart {
    /// The epoch's number.
    pub epoch: u32,
    /// The epoch's key check value (`spec/encryption.md` section 8.1).
    pub key_check: [u8; 32],
    /// The grant of the epoch's key to the identity, made by the entry's signer.
    pub identity_grant: Vec<u8>,
}

/// A cut-off as an entry names it: the last batch that stays accepted, by number and hash, or
/// number 0 and no hash when none does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastBatch {
    /// The batch's number; 0 for none.
    pub number: u64,
    /// The batch's hash; none exactly when the number is 0.
    pub hash: Option<Hash>,
}

/// A device's or the identity's public keys as an entry carries them: Ed25519, ML-DSA-65 and
/// X-Wing encodings. They are checked ([`PublicKeys::from_bytes`]) before an entry is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyBytes {
    /// The Ed25519 public key.
    pub ed25519: [u8; ED25519_PUBLIC_KEY_LENGTH],
    /// The ML-DSA-65 public key.
    pub mldsa65: Box<[u8; MLDSA65_PUBLIC_KEY_LENGTH]>,
    /// The X-Wing public key.
    pub xwing: Box<[u8; XWING_PUBLIC_KEY_LENGTH]>,
}

/// A device's one device id, derived from its keys when another device or the identity adds it:
/// the first 16 bytes of `H("device-id", syncId || fingerprint)` (section 6.1).
#[must_use]
pub fn device_id(sync_id: &SyncId, device: &Fingerprint) -> DeviceId {
    let hash = labelled_hash(HashLabel::DeviceId, &[&sync_id[..], &device[..]].concat());
    let mut id = [0; 16];
    id.copy_from_slice(&hash[..16]);
    id
}

impl Entry {
    /// Signs `body` with `keys` in suite 1. The signature's randomness comes from `random`.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn sign<R: RandomSource + ?Sized>(
        body: Body,
        keys: &PrivateKeys,
        random: &R,
    ) -> Result<Self, R::Error> {
        let body_bytes = body.encode();
        let signature = keys
            .sign(
                SignatureLabel::DeviceList,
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

    /// Reads an entry, refusing any other form. Nothing is checked against a device list here:
    /// [`DeviceList::receive`](crate::DeviceList::receive) does that.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] when the bytes are longer than [`MAX_ENTRY_BYTES`];
    /// [`Error::Malformed`] when the bytes are not an entry in deterministic CBOR with its
    /// kind's fields; [`Error::UnsupportedVersion`] for a kind this version does not know;
    /// [`Error::UnsupportedSuite`] for a suite other than suite 1; [`Error::InvalidEntry`] when
    /// an epoch does not fit in 32 bits, a cut-off names number 0 with a hash or another number
    /// without one, or a removal names some of an epoch's fields but not all.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_ENTRY_BYTES {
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
        let suite = suite_of(&suite)?;
        let body = Body::decode(&body_bytes)?;
        Ok(Self {
            suite,
            body,
            body_bytes,
            signature,
        })
    }

    /// The entry's encoding: `[suite, body, signature]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        Item::Array(vec![
            Item::Unsigned(u64::from(self.suite)),
            Item::Bytes(self.body_bytes.clone()),
            Item::Bytes(self.signature.clone()),
        ])
        .encode()
    }

    /// The signed message: `"cairndb/s1/device-list" || 0x00 || suite (u16) || body`.
    #[must_use]
    pub fn signed_message(&self) -> Vec<u8> {
        [
            SignatureLabel::DeviceList.as_str().as_bytes(),
            &[0],
            &signed_fields(self.suite, &self.body_bytes),
        ]
        .concat()
    }

    /// The entry's hash, SHA-256 of the signed message: its name in parents and heads.
    #[must_use]
    pub fn hash(&self) -> Hash {
        Sha256::digest(self.signed_message()).into()
    }

    /// The entry's suite.
    #[must_use]
    pub fn suite(&self) -> u16 {
        self.suite
    }

    /// The entry's body.
    #[must_use]
    pub fn body(&self) -> &Body {
        &self.body
    }

    /// The body's bytes, as signed.
    #[must_use]
    pub fn body_bytes(&self) -> &[u8] {
        &self.body_bytes
    }

    /// The hybrid signature.
    #[must_use]
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    /// Checks the signature under `keys`.
    pub(crate) fn verify(&self, keys: &PublicKeys) -> Result<(), Error> {
        keys.verify(
            SignatureLabel::DeviceList,
            &signed_fields(self.suite, &self.body_bytes),
            &self.signature,
        )
        .map_err(|_| Error::BadSignature)
    }
}

/// What a signature covers after the label: `suite (u16) || body`.
fn signed_fields(suite: u16, body: &[u8]) -> Vec<u8> {
    [&suite.to_be_bytes()[..], body].concat()
}

/// The kind numbers, and the reserved ones a version cannot read (section 6.1).
const CREATE: u64 = 1;
const ADD_DEVICE: u64 = 2;
const REMOVE_DEVICE: u64 = 4;
const ROTATE: u64 = 5;
const RESET: u64 = 6;

impl Kind {
    /// The kind's number (section 6.1), as `spec/storage.md` section 15.1 keeps it.
    #[must_use]
    pub fn number(&self) -> u64 {
        match self {
            Self::Create { .. } => CREATE,
            Self::AddDevice { .. } => ADD_DEVICE,
            Self::RemoveDevice { .. } => REMOVE_DEVICE,
            Self::Rotate(..) => ROTATE,
            Self::Reset { .. } => RESET,
        }
    }
}

impl Body {
    /// The body's deterministic CBOR: `[syncId, number, parents, signer, kind, …the kind's
    /// fields]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut items = vec![
            Item::Bytes(self.sync_id.to_vec()),
            Item::Unsigned(self.number),
            hashes(&self.parents),
            Item::Bytes(self.signer.to_vec()),
        ];
        match &self.kind {
            Kind::Create {
                suite,
                identity_keys,
                device_keys,
                device_ids,
                key_check,
                identity_grant,
            } => items.extend([
                Item::Unsigned(CREATE),
                Item::Unsigned(u64::from(*suite)),
                identity_keys.to_item(),
                device_keys.to_item(),
                Item::Array(
                    device_ids
                        .iter()
                        .map(|id| Item::Bytes(id.to_vec()))
                        .collect(),
                ),
                Item::Bytes(key_check.to_vec()),
                Item::Bytes(identity_grant.clone()),
            ]),
            Kind::AddDevice { device_keys } => {
                items.extend([Item::Unsigned(ADD_DEVICE), device_keys.to_item()]);
            }
            Kind::RemoveDevice {
                device,
                cutoffs,
                epoch,
            } => {
                items.extend([
                    Item::Unsigned(REMOVE_DEVICE),
                    Item::Bytes(device.to_vec()),
                    cutoff_map(cutoffs),
                ]);
                match epoch {
                    Some(epoch) => items.extend(epoch.to_items()),
                    None => items.extend([Item::Null, Item::Null, Item::Null]),
                }
            }
            Kind::Rotate(epoch) => {
                items.push(Item::Unsigned(ROTATE));
                items.extend(epoch.to_items());
            }
            Kind::Reset {
                keep,
                cutoffs,
                epoch,
            } => {
                items.extend([Item::Unsigned(RESET), hashes(keep), cutoff_map(cutoffs)]);
                items.extend(epoch.to_items());
            }
        }
        Item::Array(items).encode()
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let Item::Array(items) = Item::decode(bytes).map_err(|_| Error::Malformed)? else {
            return Err(Error::Malformed);
        };
        let kind = match items.get(4) {
            Some(Item::Unsigned(kind)) => *kind,
            _ => return Err(Error::Malformed),
        };
        let fields = match kind {
            CREATE => 6,
            ADD_DEVICE => 1,
            REMOVE_DEVICE | RESET => 5,
            ROTATE => 3,
            // Kind 3 is retired, 7 to 31 are reserved, and any other is unknown: a device
            // cannot compute the state without knowing it.
            _ => return Err(Error::UnsupportedVersion),
        };
        if items.len() != 5 + fields {
            return Err(Error::Malformed);
        }
        let mut items = items.into_iter();
        let mut next = || items.next().expect("the count was checked");
        let sync_id = fixed(&next())?;
        let number = unsigned(&next())?;
        let parents = fixed_list(&next())?;
        let signer = fixed(&next())?;
        next();
        let kind = match kind {
            CREATE => Kind::Create {
                suite: suite_of(&next())?,
                identity_keys: KeyBytes::from_item(&next())?,
                device_keys: KeyBytes::from_item(&next())?,
                device_ids: fixed_list(&next())?,
                key_check: fixed(&next())?,
                identity_grant: byte_string(next())?,
            },
            ADD_DEVICE => Kind::AddDevice {
                device_keys: KeyBytes::from_item(&next())?,
            },
            REMOVE_DEVICE => Kind::RemoveDevice {
                device: fixed(&next())?,
                cutoffs: cutoffs(&next())?,
                epoch: EpochStart::from_items_or_null(&next(), &next(), next())?,
            },
            ROTATE => Kind::Rotate(EpochStart::from_items(&next(), &next(), next())?),
            _ => Kind::Reset {
                keep: fixed_list(&next())?,
                cutoffs: cutoffs(&next())?,
                epoch: EpochStart::from_items(&next(), &next(), next())?,
            },
        };
        Ok(Self {
            sync_id,
            number,
            parents,
            signer,
            kind,
        })
    }

    /// The epoch the entry starts, if it starts one. A `create` starts epoch 1.
    #[must_use]
    pub fn epoch(&self) -> Option<u32> {
        match &self.kind {
            Kind::Create { .. } => Some(1),
            Kind::AddDevice { .. } => None,
            Kind::RemoveDevice { epoch, .. } => epoch.as_ref().map(|epoch| epoch.epoch),
            Kind::Rotate(epoch) | Kind::Reset { epoch, .. } => Some(epoch.epoch),
        }
    }

    /// The epoch's key check value and the identity's grant, for an entry that starts an epoch.
    #[must_use]
    pub fn key_check_and_grant(&self) -> Option<(&[u8; 32], &[u8])> {
        match &self.kind {
            Kind::Create {
                key_check,
                identity_grant,
                ..
            } => Some((key_check, identity_grant)),
            Kind::AddDevice { .. } | Kind::RemoveDevice { epoch: None, .. } => None,
            Kind::RemoveDevice {
                epoch: Some(epoch), ..
            }
            | Kind::Rotate(epoch)
            | Kind::Reset { epoch, .. } => Some((&epoch.key_check, &epoch.identity_grant)),
        }
    }
}

impl EpochStart {
    fn to_items(&self) -> [Item; 3] {
        [
            Item::Unsigned(u64::from(self.epoch)),
            Item::Bytes(self.key_check.to_vec()),
            Item::Bytes(self.identity_grant.clone()),
        ]
    }

    fn from_items(epoch: &Item, key_check: &Item, grant: Item) -> Result<Self, Error> {
        Ok(Self {
            // Grants and batches carry epochs in 32 bits.
            epoch: u32::try_from(unsigned(epoch)?).map_err(|_| Error::InvalidEntry)?,
            key_check: fixed(key_check)?,
            identity_grant: byte_string(grant)?,
        })
    }

    /// A removal's epoch fields: all three null (a device leaving by itself), or all three set.
    fn from_items_or_null(
        epoch: &Item,
        key_check: &Item,
        grant: Item,
    ) -> Result<Option<Self>, Error> {
        match (epoch, key_check, &grant) {
            (Item::Null, Item::Null, Item::Null) => Ok(None),
            (Item::Null, _, _) | (_, Item::Null, _) | (_, _, Item::Null) => {
                Err(Error::InvalidEntry)
            }
            _ => Self::from_items(epoch, key_check, grant).map(Some),
        }
    }
}

impl KeyBytes {
    /// The encodings of `keys`.
    #[must_use]
    pub fn of(keys: &PublicKeys) -> Self {
        Self {
            ed25519: keys.ed25519_bytes(),
            mldsa65: Box::new(keys.mldsa65_bytes()),
            xwing: Box::new(keys.xwing_bytes()),
        }
    }

    /// The keys' fingerprint.
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        fingerprint(&self.ed25519, &self.mldsa65, &self.xwing)
    }

    /// The keys, checked as `spec/encryption.md` section 7 asks before they are kept.
    pub(crate) fn check(&self) -> Result<PublicKeys, Error> {
        PublicKeys::from_bytes(&self.ed25519, &self.mldsa65, &self.xwing)
            .map_err(|_| Error::InvalidEntry)
    }

    pub(crate) fn to_item(&self) -> Item {
        Item::Array(vec![
            Item::Bytes(self.ed25519.to_vec()),
            Item::Bytes(self.mldsa65.to_vec()),
            Item::Bytes(self.xwing.to_vec()),
        ])
    }

    pub(crate) fn from_item(item: &Item) -> Result<Self, Error> {
        let Item::Array(keys) = item else {
            return Err(Error::Malformed);
        };
        let [ed25519, mldsa65, xwing] = keys.as_slice() else {
            return Err(Error::Malformed);
        };
        Ok(Self {
            ed25519: fixed(ed25519)?,
            mldsa65: Box::new(fixed(mldsa65)?),
            xwing: Box::new(fixed(xwing)?),
        })
    }
}

fn hashes<const N: usize>(list: &[[u8; N]]) -> Item {
    Item::Array(list.iter().map(|hash| Item::Bytes(hash.to_vec())).collect())
}

fn cutoff_map(cutoffs: &BTreeMap<DeviceId, LastBatch>) -> Item {
    Item::Map(
        cutoffs
            .iter()
            .map(|(id, cutoff)| {
                let hash = cutoff
                    .hash
                    .map_or(Item::Null, |hash| Item::Bytes(hash.to_vec()));
                (
                    Item::Bytes(id.to_vec()),
                    Item::Array(vec![Item::Unsigned(cutoff.number), hash]),
                )
            })
            .collect(),
    )
}

fn cutoffs(item: &Item) -> Result<BTreeMap<DeviceId, LastBatch>, Error> {
    let Item::Map(pairs) = item else {
        return Err(Error::Malformed);
    };
    let mut cutoffs = BTreeMap::new();
    for (id, cutoff) in pairs {
        let Item::Array(cutoff) = cutoff else {
            return Err(Error::Malformed);
        };
        let [number, hash] = cutoff.as_slice() else {
            return Err(Error::Malformed);
        };
        let number = unsigned(number)?;
        let hash = match hash {
            Item::Null => None,
            hash => Some(fixed(hash)?),
        };
        // `[0, null]` for no batch, otherwise a number and its hash. No batch has a number above
        // 2^63 - 1, the highest a relay's store can hold.
        if (number == 0) != hash.is_none() || i64::try_from(number).is_err() {
            return Err(Error::InvalidEntry);
        }
        cutoffs.insert(fixed(id)?, LastBatch { number, hash });
    }
    Ok(cutoffs)
}

fn suite_of(item: &Item) -> Result<u16, Error> {
    match unsigned(item)? {
        suite if suite == u64::from(SUITE_1) => Ok(SUITE_1),
        _ => Err(Error::UnsupportedSuite),
    }
}

fn unsigned(item: &Item) -> Result<u64, Error> {
    match item {
        Item::Unsigned(n) => Ok(*n),
        _ => Err(Error::Malformed),
    }
}

fn byte_string(item: Item) -> Result<Vec<u8>, Error> {
    match item {
        Item::Bytes(bytes) => Ok(bytes),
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

fn fixed_list<const N: usize>(item: &Item) -> Result<Vec<[u8; N]>, Error> {
    match item {
        Item::Array(items) => items.iter().map(fixed).collect(),
        _ => Err(Error::Malformed),
    }
}
