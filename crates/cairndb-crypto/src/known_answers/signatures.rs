//! The signature algorithms' known answers: Ed25519 (RFC 8032, section 7.1, tests 1 to 3) and
//! ML-DSA-65 (FIPS 204, samples of NIST's ACVP tests in `ml-dsa-65.json`: key generation from a
//! seed, deterministic signing with a context string, and verification).

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use ed25519_dalek::{Signature, Signer, SigningKey};
use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, ExpandedSigningKey, ExpandedSigningKeyBytes, MlDsa65,
    Seed, VerifyingKey,
};
use sha2::{Digest, Sha256};

use super::{bytes, hex, vector};

#[test]
fn ed25519_rfc_8032() {
    let cases = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ];
    for (secret, public, message, signature) in cases {
        let key = SigningKey::from_bytes(&hex(secret).try_into().unwrap());
        assert_eq!(key.verifying_key().to_bytes().as_slice(), hex(public));
        let made = key.sign(&hex(message));
        assert_eq!(made.to_bytes().as_slice(), hex(signature));
        key.verifying_key()
            .verify_strict(
                &hex(message),
                &Signature::from_bytes(&hex(signature).try_into().unwrap()),
            )
            .unwrap();
    }
}

#[test]
fn ml_dsa_65_acvp() {
    let samples = vector(include_str!("ml-dsa-65.json"));

    for case in samples["keyGen"].as_array().unwrap() {
        let seed = Seed::try_from(bytes(&case["seed"]).as_slice()).unwrap();
        let key = ExpandedSigningKey::<MlDsa65>::from_seed(&seed);
        assert_eq!(
            key.verifying_key().encode().as_slice(),
            bytes(&case["pk"]),
            "keyGen {}",
            case["tcId"]
        );
        #[allow(deprecated, reason = "the expanded encoding is what ACVP gives")]
        let expanded = key.to_expanded();
        assert_eq!(
            Sha256::digest(expanded.as_slice()).as_slice(),
            bytes(&case["skSha256"]),
            "keyGen {}",
            case["tcId"]
        );
    }

    for case in samples["sigGen"].as_array().unwrap() {
        let encoded =
            ExpandedSigningKeyBytes::<MlDsa65>::try_from(bytes(&case["sk"]).as_slice()).unwrap();
        #[allow(deprecated, reason = "ACVP gives the expanded encoding, not a seed")]
        let key = ExpandedSigningKey::<MlDsa65>::from_expanded(&encoded);
        let signature = key
            .sign_deterministic(&bytes(&case["message"]), &bytes(&case["context"]))
            .unwrap();
        assert_eq!(
            signature.encode().as_slice(),
            bytes(&case["signature"]),
            "sigGen {}",
            case["tcId"]
        );
    }

    for case in samples["sigVer"].as_array().unwrap() {
        let key = VerifyingKey::<MlDsa65>::decode(
            &EncodedVerifyingKey::<MlDsa65>::try_from(bytes(&case["pk"]).as_slice()).unwrap(),
        );
        let encoded =
            EncodedSignature::<MlDsa65>::try_from(bytes(&case["signature"]).as_slice()).unwrap();
        let valid = ml_dsa::Signature::<MlDsa65>::decode(&encoded).is_some_and(|signature| {
            key.verify_with_context(
                &bytes(&case["message"]),
                &bytes(&case["context"]),
                &signature,
            )
        });
        assert_eq!(
            valid,
            case["valid"].as_bool().unwrap(),
            "sigVer {}: {}",
            case["tcId"],
            case["reason"]
        );
    }
}
