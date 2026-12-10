//! The crate's one error type.

/// Why bytes, keys, a passphrase's cost or recovery words were refused. The cases tell a caller
/// what failed, because the spec names the same failure differently by where the bytes came from
/// (`spec/encryption.md` section 12). [`Error::name`] gives the name for a received object (a
/// batch, a grant or an attachment) and for the cases that have one name wherever they come from:
///
/// - A received object whose seal, kind, length or key check fails is `tampered`; one whose
///   signature fails is `badSignature`; one of an unknown suite is `unsupportedSuite`.
/// - A key slot (section 5.2) whose commitment fails is `wrongKey`; one that is too short, or
///   whose commitment matches but whose tag or length fails, is damage: `storage`. A page or WAL
///   frame that does not open is `storage`. Those callers map the seal's cases themselves.
/// - A passphrase slot's cost outside the limits, or memory the device cannot give, is
///   `storage`; recovery words or a root that are not valid, or a passphrase too long to
///   stretch, are `invalidValue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The bytes are shorter than their format allows.
    TooShort,
    /// The seal's commitment does not match: another key, or other associated data.
    Commitment,
    /// The commitment matches but the tag does not: the ciphertext was changed or damaged.
    Tag,
    /// The kind byte is not the one expected.
    WrongKind,
    /// The bytes are not the length their format fixes (a grant that is not 4,684 bytes), or the
    /// plaintext opened but is not the length expected (a key that is not 32 bytes).
    Length,
    /// A hybrid signature is not valid: either half fails, it is not 3,373 bytes, or the keys
    /// that should have made it are not the ones named.
    BadSignature,
    /// The object names a suite this version does not know.
    UnsupportedSuite,
    /// A grant is for another recipient. A caller reads the grant's header first and leaves such a
    /// grant alone (section 8.3, step 3).
    OtherRecipient,
    /// The key a grant holds does not have the key check value of the epoch.
    KeyCheck,
    /// A public key is not valid: an Ed25519 key that is not a canonical encoding or is of small
    /// order, or an X-Wing key whose ML-KEM part is not a valid encoding.
    PublicKey,
    /// A passphrase slot's Argon2id cost is outside the limits of section 5.1, so it was not run.
    CostOutOfLimits,
    /// The memory Argon2id needs could not be had.
    OutOfMemory,
    /// A passphrase too long to stretch: over a third of 4 GiB.
    PassphraseTooLong,
    /// Recovery root bytes that are neither 16 nor 32 bytes long.
    RootLength,
    /// Recovery words hold a character that is neither an ASCII letter nor white space.
    WordCharacter,
    /// There are not 12 or 24 recovery words.
    WrongWordCount,
    /// A recovery word is neither a word of the list nor the first four letters of one.
    UnknownWord,
    /// The recovery words' checksum does not match.
    WordChecksum,
}

impl Error {
    /// The error's name, as `spec/encryption.md` section 12 gives it for a received object, a
    /// passphrase slot or recovery words. Callers that open a key slot, a page or a WAL frame map
    /// the seal's cases themselves (see [`Error`]). [`Error::OtherRecipient`] has no name in the
    /// spec, because a grant for another recipient is left alone, not refused; it is `tampered`
    /// here only for a caller that opened such a grant without reading its header first.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::TooShort
            | Self::Commitment
            | Self::Tag
            | Self::WrongKind
            | Self::Length
            | Self::OtherRecipient
            | Self::KeyCheck
            | Self::PublicKey => "tampered",
            Self::BadSignature => "badSignature",
            Self::UnsupportedSuite => "unsupportedSuite",
            Self::CostOutOfLimits | Self::OutOfMemory => "storage",
            Self::PassphraseTooLong
            | Self::RootLength
            | Self::WordCharacter
            | Self::WrongWordCount
            | Self::UnknownWord
            | Self::WordChecksum => "invalidValue",
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooShort => "the sealed bytes are too short",
            Self::Commitment => {
                "the seal's commitment does not match (another key or other associated data)"
            }
            Self::Tag => "the sealed bytes were changed or damaged",
            Self::WrongKind => "the kind byte is not the one expected",
            Self::Length => "the opened plaintext is not the length expected",
            Self::BadSignature => "the signature is not valid",
            Self::UnsupportedSuite => "the object names a suite this version does not know",
            Self::OtherRecipient => "the grant is for another recipient",
            Self::KeyCheck => "the key does not have the epoch's key check value",
            Self::PublicKey => "the public key is not valid",
            Self::CostOutOfLimits => {
                "the passphrase slot's cost is outside the limits (memory 64 MiB to 1 GiB, \
                 passes 3 to 64, lanes 1 to 16)"
            }
            Self::OutOfMemory => "this device cannot give the memory the passphrase slot asks for",
            Self::PassphraseTooLong => "the passphrase is too long to stretch",
            Self::RootLength => "a recovery root is 16 or 32 bytes",
            Self::WordCharacter => "recovery words hold only ASCII letters and white space",
            Self::WrongWordCount => "there must be 12 or 24 recovery words",
            Self::UnknownWord => {
                "a recovery word is not in the list, nor the first four letters of one"
            }
            Self::WordChecksum => {
                "the recovery words' checksum does not match: a word is wrong or out of order"
            }
        })
    }
}

impl std::error::Error for Error {}
