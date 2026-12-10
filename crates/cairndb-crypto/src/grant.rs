//! Grants (`spec/encryption.md` section 8): an epoch's database key sent to one device, or to
//! the identity, through HPKE with X-Wing, sealed and signed.

use hpke::aead::ExportOnlyAead;
use hpke::kdf::HkdfSha256;
use hpke::kem::XWing;
use hpke::rand_core::{TryCryptoRng, TryRng};
use hpke::{Deserializable, Kem, OpModeR, OpModeS, Serializable};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::key::{KEY_LENGTH, Key};
use crate::keys::{PrivateKeys, PublicKeys};
use crate::kind::ObjectKind;
use crate::labels::SignatureLabel;
use crate::random::RandomSource;
use crate::seal::{SEAL_OVERHEAD, open_key, seal};
use crate::signature::SIGNATURE_LENGTH;

/// The suite id of suite 1, the only suite this version knows.
pub const SUITE_1: u16 = 1;
/// The length of a grant's header, in bytes: kind, suite, sync id, epoch and two fingerprints.
pub const GRANT_HEADER_LENGTH: usize = 1 + 2 + 16 + 4 + 32 + 32;
/// The length of X-Wing's encapsulated key, in bytes.
const ENC_LENGTH: usize = 1120;
/// The length of the sealed database key, in bytes.
const SEALED_LENGTH: usize = KEY_LENGTH + SEAL_OVERHEAD;
/// The length of a grant in suite 1, in bytes: 4,684.
pub const GRANT_LENGTH: usize = GRANT_HEADER_LENGTH + ENC_LENGTH + SEALED_LENGTH + SIGNATURE_LENGTH;
/// The randomness of one X-Wing encapsulation, in bytes.
const ENCAPSULATION_RANDOMNESS_LENGTH: usize = 64;
/// The exporter context that gives the grant key.
const GRANT_KEY_CONTEXT: &[u8] = b"cairndb/s1/grant-key";

/// What a grant's header says: for which database, epoch and recipient, and by whom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantHeader {
    /// The database's sync id.
    pub sync_id: [u8; 16],
    /// The epoch whose database key the grant holds.
    pub epoch: u32,
    /// The fingerprint of the recipient's keys.
    pub recipient: [u8; 32],
    /// The fingerprint of the maker's keys.
    pub maker: [u8; 32],
}

impl GrantHeader {
    /// Reads a received grant's header, with the first checks of section 8.3: the kind byte, the
    /// suite and the length. A device then checks that the recipient is itself (else it leaves
    /// the grant alone) and that the maker may give this key, before [`open_grant`].
    ///
    /// # Errors
    ///
    /// [`Error::WrongKind`] when the kind byte is not a grant's; [`Error::UnsupportedSuite`]
    /// when the suite is not suite 1; [`Error::Length`] when the grant is not 4,684 bytes.
    pub fn read(grant: &[u8]) -> Result<Self, Error> {
        ObjectKind::Grant.check(grant)?;
        let suite = grant.get(1..3).ok_or(Error::Length)?;
        if suite != SUITE_1.to_be_bytes() {
            return Err(Error::UnsupportedSuite);
        }
        if grant.len() != GRANT_LENGTH {
            return Err(Error::Length);
        }
        let mut header = Self {
            sync_id: [0; 16],
            epoch: 0,
            recipient: [0; 32],
            maker: [0; 32],
        };
        let mut epoch = [0; 4];
        header.sync_id.copy_from_slice(&grant[3..19]);
        epoch.copy_from_slice(&grant[19..23]);
        header.epoch = u32::from_be_bytes(epoch);
        header.recipient.copy_from_slice(&grant[23..55]);
        header.maker.copy_from_slice(&grant[55..87]);
        Ok(header)
    }

    /// The header's 87 bytes: `0x02 || suite id || sync id || epoch || recipient || maker`.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; GRANT_HEADER_LENGTH] {
        let mut bytes = [0; GRANT_HEADER_LENGTH];
        bytes[0] = ObjectKind::Grant.byte();
        bytes[1..3].copy_from_slice(&SUITE_1.to_be_bytes());
        bytes[3..19].copy_from_slice(&self.sync_id);
        bytes[19..23].copy_from_slice(&self.epoch.to_be_bytes());
        bytes[23..55].copy_from_slice(&self.recipient);
        bytes[55..87].copy_from_slice(&self.maker);
        bytes
    }
}

/// Makes a grant of `database_key`, the key of `epoch` (from 1) of the database `sync_id`, to the holder
/// of `recipient`, signed by `maker` (section 8.2): `header || enc || sealed || signature`,
/// [`GRANT_LENGTH`] bytes. The encapsulation's 64 bytes of randomness, the seal's nonce and the
/// signature's randomness come from `random`, in that order.
///
/// # Errors
///
/// When `random` has no random bytes to give; its error is returned unchanged.
///
/// # Panics
///
/// Never: X-Wing encapsulates to any public key that [`PublicKeys`] holds, and HPKE exports
/// 32 bytes.
pub fn make_grant<R: RandomSource + ?Sized>(
    sync_id: &[u8; 16],
    epoch: u32,
    database_key: &Key,
    recipient: &PublicKeys,
    maker: &PrivateKeys,
    random: &R,
) -> Result<Vec<u8>, R::Error> {
    let header = GrantHeader {
        sync_id: *sync_id,
        epoch,
        recipient: recipient.fingerprint(),
        maker: maker.public_keys().fingerprint(),
    }
    .to_bytes();

    let mut randomness = Given([0; ENCAPSULATION_RANDOMNESS_LENGTH], 0);
    random.fill_random(&mut randomness.0)?;
    let (enc, context) = hpke::setup_sender_with_rng::<ExportOnlyAead, HkdfSha256, XWing>(
        &OpModeS::Base,
        &recipient.xwing,
        &header,
        &mut randomness,
    )
    .expect("X-Wing encapsulates to any valid public key");
    let mut grant_key = Key::from_bytes([0; KEY_LENGTH]);
    context
        .export(GRANT_KEY_CONTEXT, grant_key.as_mut_bytes())
        .expect("HPKE exports 32 bytes");
    let enc = enc.to_bytes();

    let mut grant = Vec::with_capacity(GRANT_LENGTH);
    grant.extend_from_slice(&header);
    grant.extend_from_slice(&enc);
    let sealed = seal(&grant_key, &grant, database_key.as_bytes(), random)?;
    grant.extend_from_slice(&sealed);
    let signature = maker.sign(SignatureLabel::Grant, &grant, random)?;
    grant.extend_from_slice(&signature);
    Ok(grant)
}

/// Checks a received grant without opening it (section 8.3 steps 1, 2 and 5): the kind byte, the
/// suite, the length, that the header names `maker`'s keys as the maker, and the signature. A
/// device or the relay that checks the identity's grant in a device list entry, which only the
/// identity can open, uses this; [`open_grant`] does it first too. The caller still checks the
/// returned header against what it expects: the sync id, the epoch and the recipient (for the
/// identity's grant, sync.md 6.3 checks 2 to 4), and whether the maker may give this key (8.3
/// step 4), from the device list.
///
/// # Errors
///
/// As [`GrantHeader::read`]; [`Error::BadSignature`] when the header names another maker or
/// the signature is not valid.
pub fn verify_grant(grant: &[u8], maker: &PublicKeys) -> Result<GrantHeader, Error> {
    let header = GrantHeader::read(grant)?;
    if header.maker != maker.fingerprint() {
        return Err(Error::BadSignature);
    }
    let (signed, signature) = grant.split_at(GRANT_LENGTH - SIGNATURE_LENGTH);
    maker.verify(SignatureLabel::Grant, signed, signature)?;
    Ok(header)
}

/// Opens a grant made for `recipient` by the holder of `maker`, with the checks of section 8.3
/// that need no device list, in its order: kind, suite and length; that the header names these
/// recipient and maker keys; the signature; the seal; and that the key found has one of
/// `key_checks`, the key check values of the entries that start the grant's epoch. Whether the
/// maker may give this key (step 4) is the caller's to check, from the device list, before
/// calling this.
///
/// Returns the database key and the index in `key_checks` of the value it matched: the device
/// keeps the key with the entry it matched (step 7).
///
/// # Errors
///
/// As [`GrantHeader::read`]; [`Error::OtherRecipient`] when the grant is for other keys;
/// [`Error::BadSignature`] when the header names another maker or the signature is not valid;
/// [`Error::Commitment`] or [`Error::Tag`] when the key does not open; [`Error::KeyCheck`]
/// when the key found has none of `key_checks`.
///
/// # Panics
///
/// Never: HPKE exports 32 bytes.
pub fn open_grant(
    grant: &[u8],
    recipient: &PrivateKeys,
    maker: &PublicKeys,
    key_checks: &[[u8; 32]],
) -> Result<(Key, usize), Error> {
    let header = GrantHeader::read(grant)?;
    if header.recipient != recipient.public_keys().fingerprint() {
        return Err(Error::OtherRecipient);
    }
    verify_grant(grant, maker)?;

    let signed = &grant[..GRANT_LENGTH - SIGNATURE_LENGTH];
    let (header_and_enc, sealed) = signed.split_at(GRANT_HEADER_LENGTH + ENC_LENGTH);
    let (header_bytes, enc) = header_and_enc.split_at(GRANT_HEADER_LENGTH);
    let enc = <XWing as Kem>::EncappedKey::from_bytes(enc).map_err(|_| Error::Length)?;
    // X-Wing's decapsulation does not fail today; should a later version refuse a ciphertext
    // (an all-zero X25519 secret), the grant is refused as tampered, never a panic.
    let context = hpke::setup_receiver::<ExportOnlyAead, HkdfSha256, XWing>(
        &OpModeR::Base,
        &recipient.xwing,
        &enc,
        header_bytes,
    )
    .map_err(|_| Error::Tag)?;
    let mut grant_key = Key::from_bytes([0; KEY_LENGTH]);
    context
        .export(GRANT_KEY_CONTEXT, grant_key.as_mut_bytes())
        .expect("HPKE exports 32 bytes");

    let database_key = open_key(&grant_key, header_and_enc, sealed)?;
    let check = database_key_check(&database_key, &header.sync_id, header.epoch);
    // Every value is compared, in constant time; the index of the last match is kept.
    let mut matched = None;
    for (index, expected) in key_checks.iter().enumerate() {
        if bool::from(check.ct_eq(expected)) {
            matched = Some(index);
        }
    }
    match matched {
        Some(index) => Ok((database_key, index)),
        None => Err(Error::KeyCheck),
    }
}

/// The key check value of an epoch's database key (section 8.1):
/// `derive(database key, "database-key-check", sync id || epoch)`.
#[must_use]
pub fn database_key_check(database_key: &Key, sync_id: &[u8; 16], epoch: u32) -> [u8; 32] {
    let mut context = [0; 20];
    context[..16].copy_from_slice(sync_id);
    context[16..].copy_from_slice(&epoch.to_be_bytes());
    *derive(
        database_key.as_bytes(),
        DeriveLabel::DatabaseKeyCheck,
        &context,
    )
    .as_bytes()
}

/// Whether two key check values are equal, compared in constant time.
#[must_use]
pub fn check_values_match(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.ct_eq(b).into()
}

/// Random bytes drawn from the caller's source beforehand, handed to HPKE, which wants an
/// infallible generator. It gives each byte once; HPKE asks for exactly the 64 of one X-Wing
/// encapsulation.
pub(crate) struct Given(
    pub(crate) [u8; ENCAPSULATION_RANDOMNESS_LENGTH],
    pub(crate) usize,
);

impl TryRng for Given {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        let mut bytes = [0; 4];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut bytes = [0; 8];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        let end = self.1 + dst.len();
        dst.copy_from_slice(
            self.0
                .get(self.1..end)
                .expect("HPKE asks for one X-Wing encapsulation's randomness"),
        );
        self.1 = end;
        Ok(())
    }
}

impl TryCryptoRng for Given {}

impl Drop for Given {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
