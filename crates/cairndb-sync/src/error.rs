//! The crate's one error type.

use std::fmt;

/// Why sync refused something it received, with the names of `spec/sync.md` section 13 and
/// `spec/encryption.md` section 12. Two cases share the name `tampered`: [`Error::BrokenChain`]
/// says more than [`Error::Tampered`], because the caller keeps proof of it.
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
    /// An entry, a sealed batch or a report longer than its limit in section 14 (64 KiB, 5 MiB,
    /// 64 KiB), refused before it is read.
    TooLarge,
    /// An entry signed by a device that is not current in the state of the entry's ancestors; or
    /// a report whose device is not current.
    DeviceRemoved,
    /// A received batch or report that fails its seal, its padding, its length, its body or its
    /// write numbers (`spec/encryption.md` section 9.4).
    Tampered,
    /// A received batch, validly signed, whose chain disagrees with a batch held of the same
    /// device id (9.4 step 6): its `previous` is not the held batch before it, or the held batch
    /// after it does not name it. Both are signed by the device's keys, so the device signed two
    /// histories: the caller keeps the pair as proof and reports `equivocation`. Named
    /// `tampered`.
    BrokenChain,
    /// An option outside its allowed values (`spec/sync.md` section 16).
    InvalidValue,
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
            Self::Tampered | Self::BrokenChain => "tampered",
            Self::InvalidValue => "invalidValue",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for Error {}

/// Why a device could not make a batch or a report to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError<E> {
    /// The random source had no random bytes to give; its error, unchanged.
    Random(E),
    /// What it was asked to make breaks a rule: [`Error::InvalidValue`] for transactions that
    /// do not continue the device id's chain, [`Error::TooLarge`] for a report over 64 KiB.
    Refused(Error),
}

impl<E: fmt::Debug> fmt::Display for SendError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Random(error) => write!(f, "no random bytes: {error:?}"),
            Self::Refused(error) => write!(f, "{error}"),
        }
    }
}

impl<E: fmt::Debug> std::error::Error for SendError<E> {}
