//! The crate's one error type.

/// Why sealed bytes were refused. The cases tell a caller what failed, because the spec names the
/// same failure differently by where the bytes came from (`spec/encryption.md` section 12):
///
/// - A received batch, grant or attachment that fails is `tampered`, whatever the case; that is
///   what [`Error::name`] gives.
/// - A key slot (section 5.2) whose commitment fails is `wrongKey`; one that is too short, or
///   whose commitment matches but whose tag or length fails, is damage: `storage`. A page or WAL frame that does not open is
///   `storage`. Those callers map the cases themselves and do not use [`Error::name`].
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
    /// The plaintext opened, but is not the length expected (a key that is not 32 bytes).
    Length,
}

impl Error {
    /// The error's name for a received object (a batch, a grant or an attachment): always
    /// `tampered`. Callers that open a key slot, a page or a WAL frame map the cases themselves
    /// (see [`Error`]).
    #[must_use]
    pub fn name(self) -> &'static str {
        "tampered"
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
        })
    }
}

impl std::error::Error for Error {}
