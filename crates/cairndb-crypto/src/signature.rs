//! Hybrid signatures (`spec/encryption.md` section 7): an Ed25519 signature followed by an
//! ML-DSA-65 signature over the same message, and a verifier that requires both.

use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{Signature as Ed25519Signature, Signer};
use ml_dsa::{B32, EncodedSignature, MlDsa65, Signature as MlDsaSignature};
use zeroize::Zeroize;

use crate::error::Error;
use crate::keys::{PrivateKeys, PublicKeys};
use crate::labels::SignatureLabel;
use crate::random::RandomSource;

/// The length of an Ed25519 signature, in bytes.
const ED25519_SIGNATURE_LENGTH: usize = 64;
/// The length of an ML-DSA-65 signature, in bytes.
const MLDSA65_SIGNATURE_LENGTH: usize = 3309;
/// The length of a hybrid signature, in bytes: 64 + 3,309.
pub const SIGNATURE_LENGTH: usize = ED25519_SIGNATURE_LENGTH + MLDSA65_SIGNATURE_LENGTH;

impl PrivateKeys {
    /// Signs `label || 0x00 || fields` with both keys: the hybrid signature of section 7. The
    /// ML-DSA half takes the label as its context string and is hedged: its 32 bytes of fresh
    /// randomness come from `random` (all zeros give FIPS 204's deterministic variant, which the
    /// test vectors use).
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    ///
    /// # Panics
    ///
    /// Never: every signature label is shorter than 256 bytes, as ML-DSA's context must be.
    pub fn sign<R: RandomSource + ?Sized>(
        &self,
        label: SignatureLabel,
        fields: &[u8],
        random: &R,
    ) -> Result<[u8; SIGNATURE_LENGTH], R::Error> {
        let mut rnd = B32::default();
        random.fill_random(&mut rnd)?;
        let message = message(label, fields);
        let context = label.as_str().as_bytes();

        let mut signature = [0; SIGNATURE_LENGTH];
        signature[..ED25519_SIGNATURE_LENGTH]
            .copy_from_slice(&self.ed25519.sign(&message).to_bytes());
        // ML-DSA.Sign (FIPS 204, algorithm 2): M' = 0 || |ctx| || ctx || M, then the internal
        // signing of algorithm 7 with `rnd`.
        let context_length =
            u8::try_from(context.len()).expect("every signature label is under 256 bytes");
        let mldsa = self
            .mldsa65
            .sign_internal(&[&[0, context_length], context, &message], &rnd);
        rnd.zeroize();
        signature[ED25519_SIGNATURE_LENGTH..].copy_from_slice(&mldsa.encode());
        Ok(signature)
    }
}

impl PublicKeys {
    /// Checks a hybrid signature of `label || 0x00 || fields` (section 7): both halves, the
    /// ML-DSA half with the label as its context string, the Ed25519 half strictly.
    ///
    /// # Errors
    ///
    /// [`Error::BadSignature`] when `signature` is not 3,373 bytes or either half is not valid.
    pub fn verify(
        &self,
        label: SignatureLabel,
        fields: &[u8],
        signature: &[u8],
    ) -> Result<(), Error> {
        self.verify_message(
            label.as_str().as_bytes(),
            &message(label, fields),
            signature,
        )
    }

    /// Checks a hybrid signature of a whole `message` with the ML-DSA context string `context`.
    pub(crate) fn verify_message(
        &self,
        context: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), Error> {
        let (ed25519, mldsa) = signature
            .split_first_chunk::<ED25519_SIGNATURE_LENGTH>()
            .ok_or(Error::BadSignature)?;
        let mldsa =
            EncodedSignature::<MlDsa65>::try_from(mldsa).map_err(|_| Error::BadSignature)?;

        // Ed25519, strictly: `R` and the key canonical and not of small order, `S` below `L`,
        // and the equation without the cofactor.
        let r: &[u8; 32] = ed25519.first_chunk().ok_or(Error::BadSignature)?;
        check_ed25519_point(r)?;
        self.ed25519
            .verify_strict(message, &Ed25519Signature::from_bytes(ed25519))
            .map_err(|_| Error::BadSignature)?;

        let mldsa = MlDsaSignature::<MlDsa65>::decode(&mldsa).ok_or(Error::BadSignature)?;
        if self.mldsa65.verify_with_context(message, context, &mldsa) {
            Ok(())
        } else {
            Err(Error::BadSignature)
        }
    }
}

/// The signed message: `label || 0x00 || fields`.
fn message(label: SignatureLabel, fields: &[u8]) -> Vec<u8> {
    [label.as_str().as_bytes(), &[0], fields].concat()
}

/// Checks that `bytes` is a canonical encoding of an Edwards point that is not of small order: a
/// `y` less than p = 2²⁵⁵ − 19, not `x` = 0 with the sign bit set (section 7). Decoding and
/// encoding again gives the same bytes only for a canonical encoding.
pub(crate) fn check_ed25519_point(bytes: &[u8; 32]) -> Result<(), Error> {
    let point = CompressedEdwardsY(*bytes)
        .decompress()
        .ok_or(Error::BadSignature)?;
    if point.compress().as_bytes() != bytes || point.is_small_order() {
        return Err(Error::BadSignature);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The vector `signature-001`, which also checks whole messages under another context
    //! string, so it uses [`PublicKeys::verify_message`].

    use super::*;
    use crate::fingerprint::{ED25519_PUBLIC_KEY_LENGTH, MLDSA65_PUBLIC_KEY_LENGTH};
    use crate::keys::Seeds;
    use crate::known_answers::{bytes as hex, vector};
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn signature_001() {
        let vector = vector(include_str!(
            "../../../spec/vectors/encryption/signature-001.json"
        ));
        let signer = &vector["signer"];
        let seeds = Seeds {
            ed25519: crate::Key::from_bytes(hex(&signer["seeds"]["ed25519"]).try_into().unwrap()),
            mldsa65: crate::Key::from_bytes(hex(&signer["seeds"]["mldsa65"]).try_into().unwrap()),
            xwing: crate::Key::from_bytes(hex(&signer["seeds"]["xwing"]).try_into().unwrap()),
        };
        let keys = PrivateKeys::from_seeds(&seeds);
        let public = keys.public_keys();
        assert_eq!(
            public.fingerprint().as_slice(),
            hex(&signer["keys"]["fingerprint"])
        );

        let mldsa65: [u8; MLDSA65_PUBLIC_KEY_LENGTH] =
            hex(&vector["mldsa65PublicKey"]).try_into().unwrap();
        let cases = vector["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 6);
        for case in cases {
            let note = case["note"].as_str().unwrap();
            let ed25519: [u8; ED25519_PUBLIC_KEY_LENGTH] =
                hex(&case["ed25519PublicKey"]).try_into().unwrap();
            let context = hex(case.get("context").unwrap_or(&vector["context"]));
            let message = hex(&case["message"]);
            let signature = hex(&case["signature"]);
            // A small-order key is refused as it enters (`PublicKeys::from_bytes`); the
            // signature check refuses it too, which this builds the keys around.
            let checked = match PublicKeys::from_bytes(&ed25519, &mldsa65, &public.xwing_bytes()) {
                Ok(keys) => keys.verify_message(&context, &message, &signature),
                Err(error) => {
                    assert_eq!(error, Error::PublicKey, "{note}");
                    let mut keys = public.clone();
                    keys.ed25519 = ed25519_dalek::VerifyingKey::from_bytes(&ed25519).unwrap();
                    keys.verify_message(&context, &message, &signature)
                }
            };
            assert_eq!(checked.is_ok(), case["valid"].as_bool().unwrap(), "{note}");
            if case["valid"].as_bool().unwrap() {
                // The vector's signature is the deterministic variant: signing again with zeros
                // for randomness gives its bytes.
                let label = SignatureLabel::Batch;
                assert_eq!(context, label.as_str().as_bytes());
                let fields = &message[label.as_str().len() + 1..];
                let zeros = crate::known_answers::Zeros;
                let made = keys.sign(label, fields, &zeros).unwrap();
                assert_eq!(made.as_slice(), signature, "{note}");
                public.verify(label, fields, &made).unwrap();
            }
        }
    }

    #[test]
    fn a_signature_of_another_length_is_refused() {
        let seeds = Seeds::identity(&crate::Key::from_bytes([1; 32]));
        let keys = PrivateKeys::from_seeds(&seeds);
        let zeros = crate::known_answers::Zeros;
        let signature = keys.sign(SignatureLabel::Login, b"x", &zeros).unwrap();
        let public = keys.public_keys();
        assert_eq!(
            public.verify(SignatureLabel::Login, b"x", &signature),
            Ok(())
        );
        assert_eq!(
            public.verify(SignatureLabel::Report, b"x", &signature),
            Err(Error::BadSignature)
        );
        assert_eq!(
            public.verify(
                SignatureLabel::Login,
                b"x",
                &signature[..SIGNATURE_LENGTH - 1]
            ),
            Err(Error::BadSignature)
        );
        assert_eq!(
            public.verify(
                SignatureLabel::Login,
                b"x",
                &[signature.as_slice(), &[0]].concat()
            ),
            Err(Error::BadSignature)
        );
    }
}
