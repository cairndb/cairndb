//! The standards' known-answer tests for every primitive under this crate, and what they share.
//! They run natively and in WebAssembly.

mod argon2id;
mod kem;
mod signatures;
mod symmetric;

use serde_json::Value;

use crate::random::RandomSource;

/// A random source that gives zeros: with it, ML-DSA signs in FIPS 204's deterministic variant,
/// as the test vectors do.
pub(crate) struct Zeros;

impl RandomSource for Zeros {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        bytes.fill(0);
        Ok(())
    }
}

/// Parses a vector file's text.
pub(crate) fn vector(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// The bytes of a vector's hexadecimal string.
pub(crate) fn bytes(value: &Value) -> Vec<u8> {
    hex(value.as_str().unwrap())
}

/// The bytes of a hexadecimal string.
pub(crate) fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
