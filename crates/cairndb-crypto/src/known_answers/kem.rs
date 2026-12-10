//! X-Wing's known answers (draft-connolly-cfrg-xwing-kem-11, appendix C, in `x-wing.json`), and
//! the differential test that ADR 0011 asks for: the ML-KEM-768 inside X-Wing checked against a
//! second implementation, `libcrux-ml-kem`, on the same inputs.

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use hpke::aead::ExportOnlyAead;
use hpke::kdf::HkdfSha256;
use hpke::kem::XWing;
use hpke::{Deserializable, Kem, OpModeS, Serializable};
use x_wing::kem::Decapsulate;

use super::{bytes, vector};
use crate::grant::Given;

/// ML-KEM-768's encapsulation key and ciphertext lengths: the first parts of X-Wing's.
const MLKEM768_PUBLIC_KEY_LENGTH: usize = 1184;
const MLKEM768_CIPHERTEXT_LENGTH: usize = 1088;

/// X-Wing's public key from `seed` and its ciphertext from `eseed`, as the crate makes them
/// (through HPKE, as a grant does).
fn x_wing(seed: &[u8; 32], eseed: &[u8; 64]) -> (Vec<u8>, Vec<u8>) {
    let private = <XWing as Kem>::PrivateKey::from_bytes(seed).unwrap();
    let public = XWing::sk_to_pk(&private);
    let (enc, _) = hpke::setup_sender_with_rng::<ExportOnlyAead, HkdfSha256, XWing>(
        &OpModeS::Base,
        &public,
        b"",
        &mut Given(*eseed, 0),
    )
    .unwrap();
    (public.to_bytes().to_vec(), enc.to_bytes().to_vec())
}

#[test]
fn x_wing_draft_11() {
    let vectors = vector(include_str!("x-wing.json"));
    let vectors = vectors["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 3);
    for case in vectors {
        let seed: [u8; 32] = bytes(&case["seed"]).try_into().unwrap();
        let eseed: [u8; 64] = bytes(&case["eseed"]).try_into().unwrap();
        let (public, ciphertext) = x_wing(&seed, &eseed);
        assert_eq!(public, bytes(&case["pk"]));
        assert_eq!(ciphertext, bytes(&case["ct"]));

        // The shared secret, from the same X-Wing code that HPKE uses inside.
        let private: x_wing::DecapsulationKey = seed.into();
        let ciphertext = x_wing::Ciphertext::try_from(ciphertext.as_slice()).unwrap();
        assert_eq!(
            private.decapsulate(&ciphertext).as_slice(),
            bytes(&case["ss"])
        );
    }
}

#[test]
fn ml_kem_768_matches_a_second_implementation() {
    let vectors = vector(include_str!("x-wing.json"));
    let mut inputs: Vec<([u8; 32], [u8; 64])> = vectors["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            (
                bytes(&case["seed"]).try_into().unwrap(),
                bytes(&case["eseed"]).try_into().unwrap(),
            )
        })
        .collect();
    // More inputs, each byte a function of its place and the case.
    for case in 0u8..8 {
        let seed = std::array::from_fn(|i| u8::try_from(i).unwrap().wrapping_mul(31) ^ case);
        let eseed = std::array::from_fn(|i| u8::try_from(i).unwrap().wrapping_mul(7) ^ !case);
        inputs.push((seed, eseed));
    }

    for (seed, eseed) in inputs {
        let (public, ciphertext) = x_wing(&seed, &eseed);

        // X-Wing expands its private key with SHAKE256 into ML-KEM's d and z, then X25519's key.
        let expanded = libcrux_sha3::shake256::<96>(&seed);
        let pair = libcrux_ml_kem::mlkem768::generate_key_pair(expanded[..64].try_into().unwrap());
        assert_eq!(
            pair.public_key().as_slice(),
            &public[..MLKEM768_PUBLIC_KEY_LENGTH]
        );

        // Its encapsulation gives ML-KEM the first 32 bytes of the randomness.
        let (other_ciphertext, other_secret) = libcrux_ml_kem::mlkem768::encapsulate(
            pair.public_key(),
            eseed[..32].try_into().unwrap(),
        );
        assert_eq!(
            other_ciphertext.as_slice(),
            &ciphertext[..MLKEM768_CIPHERTEXT_LENGTH]
        );
        assert_eq!(
            libcrux_ml_kem::mlkem768::decapsulate(pair.private_key(), &other_ciphertext),
            other_secret
        );
    }
}
