//! Where random bytes come from: a source the caller gives, never a global generator.

/// A cryptographically secure source of random bytes: the operating system's generator
/// (`crypto.getRandomValues` on the web).
///
/// The facade or a binding implements it over the operating system's generator, never over an
/// app's `Platform` (`spec/encryption.md` section 2); its error passes through unchanged. Tests
/// may give a fixed source.
pub trait RandomSource {
    /// What the source returns when it has no secure random bytes to give.
    type Error;

    /// Fills `bytes` with secure random bytes.
    ///
    /// # Errors
    ///
    /// When the platform has no secure random source.
    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error>;
}

/// The operating system's generator, through `getrandom` (`crypto.getRandomValues` in
/// WebAssembly, where the build turns on `getrandom`'s `wasm_js` feature): the one source of
/// production key material, which the facade and the bindings give the crate.
#[cfg(feature = "os-random")]
#[derive(Clone, Copy, Debug, Default)]
pub struct OsRandom;

#[cfg(feature = "os-random")]
impl RandomSource for OsRandom {
    type Error = getrandom::Error;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        getrandom::fill(bytes)
    }
}

#[cfg(all(test, feature = "os-random"))]
mod tests {
    use super::{OsRandom, RandomSource};
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn the_operating_system_gives_bytes_that_differ() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        OsRandom.fill_random(&mut a).unwrap();
        OsRandom.fill_random(&mut b).unwrap();
        assert_ne!(a, [0; 32]);
        assert_ne!(a, b);
    }
}
