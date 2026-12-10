//! The vectors of the recovery root, the identity's keys, grants and the passphrase slot:
//! `recovery-001` to `recovery-003`, `grant-001`, `grant-002` and the passphrase slot of
//! `keyfile-001`. They run natively and in WebAssembly. (`signature-001` checks whole messages
//! under other context strings, so it runs inside the crate.)

mod support;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::RefCell;

use cairndb_crypto::{
    DeriveLabel, Error, GrantHeader, Key, PassphraseCost, PrivateKeys, PublicKeys, RecoveryRoot,
    Seeds, WordCount, check_values_match, database_key_check, derive, make_grant, open_grant,
    passphrase_secret, verify_grant,
};
use serde_json::Value;
use support::Fixed;

#[test]
fn recovery_001_and_002() {
    let vectors = [
        include_str!("../../../spec/vectors/encryption/recovery-001.json"),
        include_str!("../../../spec/vectors/encryption/recovery-002.json"),
    ];
    for (text, count) in vectors
        .into_iter()
        .zip([WordCount::TwentyFour, WordCount::Twelve])
    {
        let vector = vector(text);
        let root = RecoveryRoot::from_bytes(&hex(&vector["root"])).unwrap();
        assert_eq!(root.word_count(), count);
        assert_eq!(root.to_words().as_str(), vector["words"].as_str().unwrap());
        assert_eq!(root.root32().as_bytes().as_slice(), hex(&vector["root32"]));

        let seeds = root.identity_seeds();
        assert_eq!(
            seeds.ed25519.as_bytes().as_slice(),
            hex(&vector["seeds"]["ed25519"])
        );
        assert_eq!(
            seeds.mldsa65.as_bytes().as_slice(),
            hex(&vector["seeds"]["mldsa65"])
        );
        assert_eq!(
            seeds.xwing.as_bytes().as_slice(),
            hex(&vector["seeds"]["xwing"])
        );
        check_public_keys(
            PrivateKeys::from_seeds(&seeds).public_keys(),
            &vector["keys"],
        );

        let read = RecoveryRoot::from_words(vector["words"].as_str().unwrap()).unwrap();
        assert_eq!(read.as_bytes(), root.as_bytes());
    }
}

#[test]
fn recovery_003() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/recovery-003.json"
    ));
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 9);
    // The rule each refused case breaks: the error says which (section 6.1).
    let rule = |note: &str| match note {
        "two words swapped: the checksum fails" | "12 words, two swapped: the checksum fails" => {
            Error::WordChecksum
        }
        "23 words" => Error::WrongWordCount,
        "an unknown word" | "the first five letters of a longer word" => Error::UnknownWord,
        "a letter outside ASCII" => Error::WordCharacter,
        _ => panic!("no rule named for {note}"),
    };
    for case in cases {
        let note = case["note"].as_str().unwrap();
        let read = RecoveryRoot::from_words(case["words"].as_str().unwrap());
        if let Some(root) = case["expect"].get("root") {
            assert_eq!(read.unwrap().as_bytes(), hex(root), "{note}");
        } else {
            let error = read.unwrap_err();
            assert_eq!(
                error.name(),
                case["expect"]["error"].as_str().unwrap(),
                "{note}"
            );
            assert_eq!(error, rule(note), "{note}");
        }
    }
    // Neither 12 nor 24, at the edges; a word longer than any of the list.
    let words = vector["cases"][0]["words"].as_str().unwrap();
    let words: Vec<&str> = words.split_whitespace().collect();
    for count in [0, 11, 13, 25] {
        let text = words
            .iter()
            .cycle()
            .take(count)
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            RecoveryRoot::from_words(&text).unwrap_err(),
            Error::WrongWordCount
        );
    }
    let mut long = words[..12].to_vec();
    long[0] = "abandonment";
    assert_eq!(
        RecoveryRoot::from_words(&long.join(" ")).unwrap_err(),
        Error::UnknownWord
    );
}

#[test]
fn a_root_is_16_or_32_bytes() {
    for length in [0, 15, 17, 31, 33] {
        assert_eq!(
            RecoveryRoot::from_bytes(&vec![0; length])
                .unwrap_err()
                .name(),
            "invalidValue"
        );
    }
    let random = Fixed(RefCell::new(vec![9; 16]));
    let root = RecoveryRoot::generate(WordCount::Twelve, &random).unwrap();
    assert_eq!(root.as_bytes(), [9; 16]);
    assert_eq!(format!("{root:?}"), "RecoveryRoot(..)");
}

#[test]
fn grant_001() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/grant-001.json"
    ));
    let maker = PrivateKeys::from_seeds(&seeds(&vector["maker"]["seeds"]));
    check_public_keys(maker.public_keys(), &vector["maker"]["keys"]);
    let recipient = PrivateKeys::from_seeds(&seeds(&vector["recipient"]["seeds"]));
    check_public_keys(recipient.public_keys(), &vector["recipient"]["keys"]);

    let sync_id: [u8; 16] = hex(&vector["syncId"]).try_into().unwrap();
    let epoch = u32::try_from(vector["epoch"].as_u64().unwrap()).unwrap();
    let database_key = key(&vector["databaseKey"]);
    assert_eq!(
        database_key_check(&database_key, &sync_id, epoch).as_slice(),
        hex(&vector["keyCheck"])
    );

    // The randomness, in the order the grant draws it: X-Wing's, the seal's nonce, then zeros
    // for ML-DSA's deterministic variant.
    let random = Fixed(RefCell::new(
        [hex(&vector["eseed"]), hex(&vector["nonce"]), vec![0; 32]].concat(),
    ));
    let grant = make_grant(
        &sync_id,
        epoch,
        &database_key,
        recipient.public_keys(),
        &maker,
        &random,
    )
    .unwrap();
    let expected = hex(&vector["grant"]);
    assert_eq!(grant.len(), 4684);
    assert_eq!(grant[..87], hex(&vector["header"]));
    assert_eq!(grant[87..87 + 1120], hex(&vector["enc"]));
    assert_eq!(grant[87 + 1120..87 + 1120 + 104], hex(&vector["sealed"]));
    assert_eq!(grant, expected);

    let header = GrantHeader::read(&grant).unwrap();
    assert_eq!(header.to_bytes().as_slice(), hex(&vector["header"]));
    assert_eq!(header.sync_id, sync_id);
    assert_eq!(header.epoch, epoch);
    assert_eq!(header.recipient, recipient.public_keys().fingerprint());
    assert_eq!(header.maker, maker.public_keys().fingerprint());
}

#[test]
fn grant_002() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/grant-002.json"
    ));
    let recipient = PrivateKeys::from_seeds(&seeds(&vector["recipient"]["seeds"]));
    let maker = PrivateKeys::from_seeds(&seeds(&vector["maker"]["seeds"]));
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 6);
    // The check of section 8.3 each refused case fails.
    let check = |note: &str| match note {
        "one byte short" => Error::Length,
        "a byte of enc changed: the signature fails"
        | "signed by device B, though the header names device A as maker" => Error::BadSignature,
        "validly signed by A, but the key is sealed under another key: the commitment fails" => {
            Error::Commitment
        }
        "the epoch's key check value differs from the key found" => Error::KeyCheck,
        _ => panic!("no check named for {note}"),
    };
    for case in cases {
        let note = case["note"].as_str().unwrap();
        let grant = hex(&case["grant"]);
        let key_check: [u8; 32] = hex(&case["keyCheck"]).try_into().unwrap();
        let opened = open_grant(
            &grant,
            &recipient,
            maker.public_keys(),
            &[[0; 32], key_check],
        );
        if let Some(database_key) = case["expect"].get("databaseKey") {
            let (key, matched) = opened.unwrap();
            assert_eq!(key.as_bytes().as_slice(), hex(database_key), "{note}");
            assert_eq!(matched, 1, "{note}");
            assert!(verify_grant(&grant, maker.public_keys()).is_ok());
        } else {
            let error = opened.unwrap_err();
            assert_eq!(
                error.name(),
                case["expect"]["error"].as_str().unwrap(),
                "{note}"
            );
            assert_eq!(error, check(note), "{note}");
        }
    }

    // A grant is opened only by its recipient: the maker's own keys are another recipient.
    let grant = hex(&cases[0]["grant"]);
    let key_check: [u8; 32] = hex(&cases[0]["keyCheck"]).try_into().unwrap();
    assert_eq!(
        open_grant(&grant, &maker, maker.public_keys(), &[key_check]).unwrap_err(),
        Error::OtherRecipient
    );
    // No key check value to match: refused.
    assert_eq!(
        open_grant(&grant, &recipient, maker.public_keys(), &[]).unwrap_err(),
        Error::KeyCheck
    );
    // Checked without opening, as a device that is not the recipient does: the header is read
    // and the signature checked; another maker's keys fail.
    let header = verify_grant(&grant, maker.public_keys()).unwrap();
    assert_eq!(header.maker, maker.public_keys().fingerprint());
    assert_eq!(
        verify_grant(&grant, recipient.public_keys()).unwrap_err(),
        Error::BadSignature
    );
    // Another kind byte, and another suite.
    let mut changed = grant.clone();
    changed[0] = 0x01;
    assert_eq!(GrantHeader::read(&changed).unwrap_err().name(), "tampered");
    let mut changed = grant;
    changed[2] = 0x02;
    assert_eq!(
        GrantHeader::read(&changed).unwrap_err().name(),
        "unsupportedSuite"
    );
}

#[test]
fn keyfile_001_passphrase_slot() {
    let vector = vector(include_str!(
        "../../../spec/vectors/encryption/keyfile-001.json"
    ));
    let slot = vector["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|slot| slot["kind"] == 2)
        .unwrap();
    let params = hex(&slot["params"]);
    let cost = PassphraseCost {
        memory_kib: u32::from_be_bytes(params[0..4].try_into().unwrap()),
        passes: u32::from_be_bytes(params[4..8].try_into().unwrap()),
        lanes: params[8],
    };
    assert_eq!(
        u64::from(cost.memory_kib),
        slot["memoryKiB"].as_u64().unwrap()
    );
    assert_eq!(u64::from(cost.passes), slot["passes"].as_u64().unwrap());
    assert_eq!(u64::from(cost.lanes), slot["lanes"].as_u64().unwrap());
    let salt: [u8; 16] = params[9..].try_into().unwrap();
    assert_eq!(salt.as_slice(), hex(&slot["salt"]));

    let secret = passphrase_secret(slot["passphrase"].as_str().unwrap(), cost, &salt).unwrap();
    assert_eq!(secret.as_bytes().as_slice(), hex(&slot["argon2id"]));
    let context = [hex(&vector["fileId"]), hex(&slot["slotId"])].concat();
    let slot_key = derive(secret.as_bytes(), DeriveLabel::SlotKey, &context);
    assert_eq!(slot_key.as_bytes().as_slice(), hex(&slot["slotKey"]));
}

#[test]
fn a_passphrase_is_stretched_in_nfc() {
    // "é" as one code point, and as "e" with a combining accent: the same secret.
    let salt = [7; 16];
    let composed = passphrase_secret("caf\u{e9}", PassphraseCost::MINIMUM, &salt).unwrap();
    let decomposed = passphrase_secret("cafe\u{301}", PassphraseCost::MINIMUM, &salt).unwrap();
    assert_eq!(composed.as_bytes(), decomposed.as_bytes());
}

#[test]
fn signing_keys_check_their_public_keys() {
    let root = RecoveryRoot::from_bytes(&[3; 32]).unwrap();
    let keys = PrivateKeys::from_seeds(&root.identity_seeds());
    let public = keys.public_keys();
    let mut ed25519 = public.ed25519_bytes();
    let mldsa65 = public.mldsa65_bytes();
    let xwing = public.xwing_bytes();
    assert!(PublicKeys::from_bytes(&ed25519, &mldsa65, &xwing).is_ok());
    // A small-order key (the identity point) and a non-canonical one (y = p, which is y = 0).
    let small_order: [u8; 32] = std::array::from_fn(|i| u8::from(i == 0));
    let mut non_canonical = [0xff; 32];
    non_canonical[0] = 0xed;
    non_canonical[31] = 0x7f;
    for bad in [small_order, non_canonical] {
        assert_eq!(
            PublicKeys::from_bytes(&bad, &mldsa65, &xwing).unwrap_err(),
            Error::PublicKey
        );
    }
    // An X-Wing key whose ML-KEM part has a coefficient of q or more (12 bits all ones).
    let mut bad_xwing = xwing;
    bad_xwing[0] = 0xff;
    bad_xwing[1] |= 0x0f;
    assert_eq!(
        PublicKeys::from_bytes(&public.ed25519_bytes(), &mldsa65, &bad_xwing).unwrap_err(),
        Error::PublicKey
    );
    // The same point with the sign bit set while x = 0 is not canonical either.
    ed25519.copy_from_slice(&small_order);
    ed25519[31] |= 0x80;
    assert!(PublicKeys::from_bytes(&ed25519, &mldsa65, &xwing).is_err());
}

#[test]
fn key_check_values_are_compared_whole() {
    let a = [5; 32];
    assert!(check_values_match(&a, &a));
    for i in [0, 17, 31] {
        let mut b = a;
        b[i] ^= 1;
        assert!(!check_values_match(&a, &b));
    }
}

#[test]
fn device_seeds_come_from_the_random_source() {
    let random = Fixed(RefCell::new((0..96).collect()));
    let seeds = Seeds::generate(&random).unwrap();
    assert_eq!(seeds.ed25519.as_bytes()[0], 0);
    assert_eq!(seeds.mldsa65.as_bytes()[0], 32);
    assert_eq!(seeds.xwing.as_bytes()[0], 64);
    assert!(Seeds::generate(&random).is_err());
}

fn check_public_keys(keys: &PublicKeys, expected: &Value) {
    assert_eq!(
        keys.ed25519_bytes().as_slice(),
        hex(&expected["ed25519PublicKey"])
    );
    assert_eq!(
        keys.mldsa65_bytes().as_slice(),
        hex(&expected["mldsa65PublicKey"])
    );
    assert_eq!(
        keys.xwing_bytes().as_slice(),
        hex(&expected["xwingPublicKey"])
    );
    assert_eq!(keys.fingerprint().as_slice(), hex(&expected["fingerprint"]));
}

fn seeds(value: &Value) -> Seeds {
    Seeds {
        ed25519: key(&value["ed25519"]),
        mldsa65: key(&value["mldsa65"]),
        xwing: key(&value["xwing"]),
    }
}

fn key(value: &Value) -> Key {
    Key::from_bytes(hex(value).try_into().unwrap())
}

/// Parses a vector file's text.
fn vector(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// The bytes of a vector's hexadecimal string.
fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
