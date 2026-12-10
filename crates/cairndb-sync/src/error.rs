//! The crate's one error type.

use std::fmt;

/// Why sync refused something it received, with the names of `spec/sync.md` section 13.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The bytes are not in their form: not deterministic CBOR, wrong field counts or lengths.
    Malformed,
    /// A kind this version does not know (an entry of a reserved kind).
    UnsupportedVersion,
    /// A suite this version does not know.
    UnsupportedSuite,
    /// An entry that fails its checks (6.2, 6.3): of another database, not authorised, or built
    /// on an entry that was refused.
    InvalidEntry,
    /// An entry whose signature does not check under its signer's keys.
    BadSignature,
    /// An entry longer than the limit of section 14 (64 KiB), refused before it is read.
    TooLarge,
    /// An entry signed by a device that is not current in the state of the entry's ancestors.
    DeviceRemoved,
}

impl Error {
    /// The error's name in the spec, the same in every language.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::UnsupportedVersion => "unsupportedVersion",
            Self::UnsupportedSuite => "unsupportedSuite",
            Self::InvalidEntry => "invalidEntry",
            Self::BadSignature => "badSignature",
            Self::TooLarge => "tooLarge",
            Self::DeviceRemoved => "deviceRemoved",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for Error {}
