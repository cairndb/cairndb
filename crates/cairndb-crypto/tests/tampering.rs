//! Changed sealed bytes never open: every byte flipped, every length cut short, and a seal under
//! one key opened under another. They run natively and in WebAssembly.

mod support;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::RefCell;

use cairndb_crypto::{Error, Key, NONCE_LENGTH, SEAL_OVERHEAD, open, open_key, seal};
use support::Fixed;

const AAD: &[u8] = b"associated data";
const PLAINTEXT: &[u8] = b"a plaintext of a few bytes";

fn sealed() -> (Key, Vec<u8>) {
    let key = Key::from_bytes([0x5a; 32]);
    let random = Fixed(RefCell::new(vec![0x11; NONCE_LENGTH]));
    let sealed = seal(&key, AAD, PLAINTEXT, &random).unwrap();
    assert_eq!(sealed.len(), PLAINTEXT.len() + SEAL_OVERHEAD);
    (key, sealed)
}

#[test]
fn each_flipped_byte_is_tampered() {
    let (key, sealed) = sealed();
    assert_eq!(open(&key, AAD, &sealed).unwrap(), PLAINTEXT);
    for index in 0..sealed.len() {
        for bit in 0..8 {
            let mut changed = sealed.clone();
            changed[index] ^= 1 << bit;
            let error = open(&key, AAD, &changed).unwrap_err();
            assert_eq!(error.name(), "tampered");
            // The nonce and the commitment are covered by the commitment; the rest by the tag.
            let expected = if index < NONCE_LENGTH + 32 {
                Error::Commitment
            } else {
                Error::Tag
            };
            assert_eq!(error, expected, "byte {index}, bit {bit}");
        }
    }
}

#[test]
fn cut_short_or_lengthened_is_tampered() {
    let (key, sealed) = sealed();
    for length in 0..sealed.len() {
        let error = open(&key, AAD, &sealed[..length]).unwrap_err();
        let expected = if length < SEAL_OVERHEAD {
            Error::TooShort
        } else {
            Error::Tag
        };
        assert_eq!(error, expected, "length {length}");
    }
    let mut longer = sealed.clone();
    longer.push(0);
    assert_eq!(open(&key, AAD, &longer), Err(Error::Tag));
}

#[test]
fn another_key_or_associated_data_fails_the_commitment() {
    let (key, sealed) = sealed();
    assert_eq!(
        open(&Key::from_bytes([0x5b; 32]), AAD, &sealed),
        Err(Error::Commitment)
    );
    assert_eq!(open(&key, b"other data", &sealed), Err(Error::Commitment));
}

#[test]
fn each_seal_takes_a_new_nonce() {
    let key = Key::from_bytes([1; 32]);
    let random = Fixed(RefCell::new((0..48).collect()));
    let first = seal(&key, AAD, PLAINTEXT, &random).unwrap();
    let second = seal(&key, AAD, PLAINTEXT, &random).unwrap();
    assert_ne!(first[..NONCE_LENGTH], second[..NONCE_LENGTH]);
    assert_eq!(
        seal(&key, AAD, PLAINTEXT, &random),
        Err("no random bytes left")
    );
}

#[test]
fn a_key_opens_only_at_its_length() {
    let key = Key::from_bytes([2; 32]);
    let random = Fixed(RefCell::new(vec![3; 2 * NONCE_LENGTH]));
    let sealed_key = seal(&key, AAD, &[9; 32], &random).unwrap();
    assert_eq!(
        open_key(&key, AAD, &sealed_key).unwrap().as_bytes(),
        &[9; 32]
    );
    let sealed_other = seal(&key, AAD, &[9; 31], &random).unwrap();
    assert_eq!(
        open_key(&key, AAD, &sealed_other).unwrap_err(),
        Error::Length
    );

    let mut changed = sealed_key.clone();
    *changed.last_mut().unwrap() ^= 1;
    assert_eq!(open_key(&key, AAD, &changed).unwrap_err(), Error::Tag);
    assert_eq!(
        open_key(&key, b"other", &sealed_key).unwrap_err(),
        Error::Commitment
    );
}
