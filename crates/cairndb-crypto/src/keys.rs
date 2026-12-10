//! A device's or the identity's keys (`spec/encryption.md` section 6.2): an Ed25519 and an
//! ML-DSA-65 signing pair and an X-Wing KEM pair, made from three 32-byte seeds.

use ed25519_dalek::{SigningKey as Ed25519SigningKey, VerifyingKey as Ed25519VerifyingKey};
use hpke::kem::XWing;
use hpke::{Deserializable, Kem, Serializable};
use ml_dsa::{EncodedVerifyingKey, ExpandedSigningKey, MlDsa65, Seed, VerifyingKey};
use zeroize::Zeroize;

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::fingerprint::{
    ED25519_PUBLIC_KEY_LENGTH, MLDSA65_PUBLIC_KEY_LENGTH, XWING_PUBLIC_KEY_LENGTH, fingerprint,
};
use crate::key::{KEY_LENGTH, Key};
use crate::random::RandomSource;
use crate::signature::check_ed25519_point;

/// The three 32-byte seeds that a device's or the identity's keys are made from. A device keeps
/// its seeds in the platform's key store; the identity's come from the recovery root.
pub struct Seeds {
    /// The Ed25519 private key.
    pub ed25519: Key,
    /// The ML-DSA-65 seed ξ, expanded by ML-DSA.KeyGen_internal (FIPS 204, algorithm 6).
    pub mldsa65: Key,
    /// The X-Wing private key, expanded as X-Wing's key generation says.
    pub xwing: Key,
}

impl Seeds {
    /// New seeds for a device's keys: 32 random bytes each.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn generate<R: RandomSource + ?Sized>(random: &R) -> Result<Self, R::Error> {
        let seed = || -> Result<Key, R::Error> {
            let mut key = Key::from_bytes([0; KEY_LENGTH]);
            random.fill_random(key.as_mut_bytes())?;
            Ok(key)
        };
        Ok(Self {
            ed25519: seed()?,
            mldsa65: seed()?,
            xwing: seed()?,
        })
    }

    /// The identity's seeds, derived from the 32-byte recovery root with the labels
    /// `identity-ed25519`, `identity-mldsa65` and `identity-xwing`. Callers outside the crate use
    /// [`RecoveryRoot::identity_seeds`](crate::RecoveryRoot::identity_seeds), which also takes a
    /// 16-byte root.
    #[must_use]
    pub(crate) fn identity(root: &Key) -> Self {
        Self {
            ed25519: derive(root.as_bytes(), DeriveLabel::IdentityEd25519, &[]),
            mldsa65: derive(root.as_bytes(), DeriveLabel::IdentityMldsa65, &[]),
            xwing: derive(root.as_bytes(), DeriveLabel::IdentityXwing, &[]),
        }
    }
}

/// A device's or the identity's private keys: they sign (section 7) and open grants (8.3).
/// Wiped from memory when dropped.
pub struct PrivateKeys {
    pub(crate) ed25519: Ed25519SigningKey,
    pub(crate) mldsa65: Box<ExpandedSigningKey<MlDsa65>>,
    pub(crate) xwing: <XWing as Kem>::PrivateKey,
    public: PublicKeys,
}

impl PrivateKeys {
    /// The keys made from `seeds`.
    ///
    /// # Panics
    ///
    /// Never: an X-Wing private key is any 32 bytes.
    #[must_use]
    pub fn from_seeds(seeds: &Seeds) -> Self {
        let ed25519 = Ed25519SigningKey::from_bytes(seeds.ed25519.as_bytes());

        let mut xi = Seed::from(*seeds.mldsa65.as_bytes());
        let mldsa65 = Box::new(ExpandedSigningKey::<MlDsa65>::from_seed(&xi));
        xi.zeroize();

        let xwing = <XWing as Kem>::PrivateKey::from_bytes(seeds.xwing.as_bytes())
            .expect("an X-Wing private key is any 32 bytes");

        let public = PublicKeys {
            ed25519: ed25519.verifying_key(),
            mldsa65: Box::new(mldsa65.verifying_key()),
            xwing: XWing::sk_to_pk(&xwing),
        };
        Self {
            ed25519,
            mldsa65,
            xwing,
            public,
        }
    }

    /// The public keys that go with these keys.
    #[must_use]
    pub fn public_keys(&self) -> &PublicKeys {
        &self.public
    }
}

impl std::fmt::Debug for PrivateKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateKeys(..)")
    }
}

/// A device's or the identity's public keys: they check signatures (section 7) and receive
/// grants (8.2), and their [`fingerprint`](PublicKeys::fingerprint) names them.
#[derive(Clone)]
pub struct PublicKeys {
    pub(crate) ed25519: Ed25519VerifyingKey,
    pub(crate) mldsa65: Box<VerifyingKey<MlDsa65>>,
    pub(crate) xwing: <XWing as Kem>::PublicKey,
}

impl PublicKeys {
    /// The public keys with these encodings, checked: the Ed25519 key MUST be a canonical
    /// encoding of a point that is not of small order (section 7), and the X-Wing key's ML-KEM
    /// part a valid encoding (FIPS 203's modulus check).
    ///
    /// # Errors
    ///
    /// [`Error::PublicKey`] when a check fails.
    pub fn from_bytes(
        ed25519: &[u8; ED25519_PUBLIC_KEY_LENGTH],
        mldsa65: &[u8; MLDSA65_PUBLIC_KEY_LENGTH],
        xwing: &[u8; XWING_PUBLIC_KEY_LENGTH],
    ) -> Result<Self, Error> {
        check_ed25519_point(ed25519).map_err(|_| Error::PublicKey)?;
        let ed25519 = Ed25519VerifyingKey::from_bytes(ed25519).map_err(|_| Error::PublicKey)?;
        let mldsa65 = Box::new(VerifyingKey::<MlDsa65>::decode(&EncodedVerifyingKey::<
            MlDsa65,
        >::from(*mldsa65)));
        let xwing = <XWing as Kem>::PublicKey::from_bytes(xwing).map_err(|_| Error::PublicKey)?;
        Ok(Self {
            ed25519,
            mldsa65,
            xwing,
        })
    }

    /// The Ed25519 public key's encoding.
    #[must_use]
    pub fn ed25519_bytes(&self) -> [u8; ED25519_PUBLIC_KEY_LENGTH] {
        self.ed25519.to_bytes()
    }

    /// The ML-DSA-65 public key's encoding.
    #[must_use]
    pub fn mldsa65_bytes(&self) -> [u8; MLDSA65_PUBLIC_KEY_LENGTH] {
        self.mldsa65.encode().into()
    }

    /// The X-Wing public key's encoding.
    #[must_use]
    pub fn xwing_bytes(&self) -> [u8; XWING_PUBLIC_KEY_LENGTH] {
        self.xwing.to_bytes().into()
    }

    /// The keys' fingerprint (section 4.3).
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        fingerprint(
            &self.ed25519_bytes(),
            &self.mldsa65_bytes(),
            &self.xwing_bytes(),
        )
    }
}

impl std::fmt::Debug for PublicKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PublicKeys")
            .field(&Hex(&self.fingerprint()))
            .finish()
    }
}

/// Bytes shown as lower-case hexadecimal.
struct Hex<'a>(&'a [u8]);

impl std::fmt::Debug for Hex<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}
