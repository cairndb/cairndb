//! Where random bytes come from: a source the caller gives, never a global generator.

/// A cryptographically secure source of random bytes: the platform's (the operating system's
/// generator, `crypto.getRandomValues` on the web).
///
/// The facade or a binding implements it over its platform; its error passes through unchanged.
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
