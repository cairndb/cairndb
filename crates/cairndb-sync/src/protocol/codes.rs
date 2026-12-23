//! The error codes of the protocol (`spec/sync.md` section 13): their numbers, names, the kind
//! of value each carries, and what a device does about each.

/// An error code of `spec/sync.md` section 13, as `error` messages, `results` items, `goodbye`
/// and `loginResult` carry it. Names are the spec's, the same in every language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
#[repr(u8)]
pub enum ErrorCode {
    /// 1: a message or object is not in its form.
    Malformed = 1,
    /// 2: the relay does not serve the version, or a kind is unknown.
    UnsupportedVersion = 2,
    /// 3: no login, an old or used nonce, or a token that is not valid.
    Unauthenticated = 3,
    /// 4: the login signature does not check.
    BadLogin = 4,
    /// 5: the signer is not a device of the database.
    NotDevice = 5,
    /// 6: the signer was removed.
    DeviceRemoved = 6,
    /// 7: no database has this sync id.
    UnknownDatabase = 7,
    /// 8: `createDatabase` for a sync id in use.
    DatabaseExists = 8,
    /// 9: the relay's admission policy said no.
    AdmissionRefused = 9,
    /// 10: a batch number leaves a gap, or a snapshot names a batch the relay lacks.
    Gap = 10,
    /// 11: other bytes are stored under the same batch number, or a report is not new.
    Conflict = 11,
    /// 12: a batch or grant of an epoch the list does not have.
    UnknownEpoch = 12,
    /// 13: a batch of a device id that no device of the list has.
    UnknownDevice = 13,
    /// 14: an entry whose parent the relay lacks.
    UnknownParent = 14,
    /// 15: an entry or grant that fails its checks.
    InvalidEntry = 15,
    /// 16: a batch of a removed device above its cut-off.
    BeyondCutoff = 16,
    /// 17: the batches asked for were deleted.
    SnapshotRequired = 17,
    /// 18: a snapshot that does not follow the current one.
    SnapshotConflict = 18,
    /// 19: no such blob.
    BlobNotFound = 19,
    /// 20: over a limit of section 14.
    TooLarge = 20,
    /// 21: too many requests.
    RateLimited = 21,
    /// 22: the database's quota is used up.
    QuotaExceeded = 22,
    /// 23: the relay cannot serve now.
    Unavailable = 23,
    /// 24: a fault in the relay.
    Internal = 24,
    /// 25: the session is over.
    SessionExpired = 25,
    /// 26: a mailbox slot holds other bytes.
    SlotTaken = 26,
    /// 27: a blob's SHA-256 is not its address.
    AddressMismatch = 27,
    /// 28: an object's signature does not check.
    BadSignature = 28,
    /// 29: an object of a suite the receiver does not know.
    UnsupportedSuite = 29,
    /// 30: a removal, a reset or a snapshot made on an older device list than the relay's.
    ListChanged = 30,
    /// 31: a removal or a reset with a cut-off below what the relay deleted or its snapshot
    /// holds.
    CutoffTooLow = 31,
}

/// The kind of `value` an error code carries (`spec/sync.md` section 13, column "Value").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueKind {
    /// `null`.
    Null,
    /// An unsigned integer.
    Uint,
    /// A 32-byte byte string.
    Bytes32,
    /// A 16-byte byte string or `null`.
    Bytes16OrNull,
}

/// What a device does about an error (`spec/sync.md` section 13, column "Device").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Handling {
    /// Try again later, with backoff, or after the time the error gives.
    Retry,
    /// Send what is missing, then try again.
    Fix,
    /// Stop that item or database and tell the app.
    Report,
    /// Log in again.
    Login,
    /// Drop the item (a batch beyond its device's cut-off).
    Drop,
}

/// Every code, in the order of their numbers, from 1.
const ALL: [ErrorCode; 31] = [
    ErrorCode::Malformed,
    ErrorCode::UnsupportedVersion,
    ErrorCode::Unauthenticated,
    ErrorCode::BadLogin,
    ErrorCode::NotDevice,
    ErrorCode::DeviceRemoved,
    ErrorCode::UnknownDatabase,
    ErrorCode::DatabaseExists,
    ErrorCode::AdmissionRefused,
    ErrorCode::Gap,
    ErrorCode::Conflict,
    ErrorCode::UnknownEpoch,
    ErrorCode::UnknownDevice,
    ErrorCode::UnknownParent,
    ErrorCode::InvalidEntry,
    ErrorCode::BeyondCutoff,
    ErrorCode::SnapshotRequired,
    ErrorCode::SnapshotConflict,
    ErrorCode::BlobNotFound,
    ErrorCode::TooLarge,
    ErrorCode::RateLimited,
    ErrorCode::QuotaExceeded,
    ErrorCode::Unavailable,
    ErrorCode::Internal,
    ErrorCode::SessionExpired,
    ErrorCode::SlotTaken,
    ErrorCode::AddressMismatch,
    ErrorCode::BadSignature,
    ErrorCode::UnsupportedSuite,
    ErrorCode::ListChanged,
    ErrorCode::CutoffTooLow,
];

impl ErrorCode {
    /// The code for a number, if this version knows it.
    #[must_use]
    pub fn from_code(code: u64) -> Option<Self> {
        let index = usize::try_from(code.checked_sub(1)?).ok()?;
        ALL.get(index).copied()
    }

    /// The code's number on the wire.
    #[must_use]
    pub fn code(self) -> u64 {
        u64::from(self as u8)
    }

    /// The code's name in the spec.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::UnsupportedVersion => "unsupportedVersion",
            Self::Unauthenticated => "unauthenticated",
            Self::BadLogin => "badLogin",
            Self::NotDevice => "notDevice",
            Self::DeviceRemoved => "deviceRemoved",
            Self::UnknownDatabase => "unknownDatabase",
            Self::DatabaseExists => "databaseExists",
            Self::AdmissionRefused => "admissionRefused",
            Self::Gap => "gap",
            Self::Conflict => "conflict",
            Self::UnknownEpoch => "unknownEpoch",
            Self::UnknownDevice => "unknownDevice",
            Self::UnknownParent => "unknownParent",
            Self::InvalidEntry => "invalidEntry",
            Self::BeyondCutoff => "beyondCutoff",
            Self::SnapshotRequired => "snapshotRequired",
            Self::SnapshotConflict => "snapshotConflict",
            Self::BlobNotFound => "blobNotFound",
            Self::TooLarge => "tooLarge",
            Self::RateLimited => "rateLimited",
            Self::QuotaExceeded => "quotaExceeded",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
            Self::SessionExpired => "sessionExpired",
            Self::SlotTaken => "slotTaken",
            Self::AddressMismatch => "addressMismatch",
            Self::BadSignature => "badSignature",
            Self::UnsupportedSuite => "unsupportedSuite",
            Self::ListChanged => "listChanged",
            Self::CutoffTooLow => "cutoffTooLow",
        }
    }

    /// What a device does about the error, in general. Some codes depend on the request:
    /// `notDevice` is retried while joining, `addressMismatch` is retried once, and
    /// `snapshotConflict` is fixed by fetching the current snapshot.
    #[must_use]
    pub fn handling(self) -> Handling {
        match self {
            Self::Unauthenticated | Self::SessionExpired => Handling::Login,
            Self::Gap
            | Self::UnknownEpoch
            | Self::UnknownDevice
            | Self::UnknownParent
            | Self::SnapshotRequired
            | Self::SnapshotConflict
            | Self::ListChanged
            | Self::CutoffTooLow => Handling::Fix,
            Self::BeyondCutoff => Handling::Drop,
            Self::RateLimited | Self::Unavailable | Self::Internal | Self::AddressMismatch => {
                Handling::Retry
            }
            _ => Handling::Report,
        }
    }

    /// The kind of value the code carries.
    pub(crate) fn value_kind(self) -> ValueKind {
        match self {
            Self::UnsupportedVersion
            | Self::Gap
            | Self::UnknownEpoch
            | Self::BeyondCutoff
            | Self::TooLarge
            | Self::RateLimited
            | Self::Unavailable
            | Self::UnsupportedSuite => ValueKind::Uint,
            Self::Conflict | Self::UnknownParent => ValueKind::Bytes32,
            Self::SnapshotRequired | Self::SnapshotConflict => ValueKind::Bytes16OrNull,
            _ => ValueKind::Null,
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn codes_and_numbers_round_trip() {
        for (n, code) in (1..).zip(ALL) {
            assert_eq!(code.code(), n);
            assert_eq!(ErrorCode::from_code(n), Some(code));
        }
        assert_eq!(ErrorCode::from_code(0), None);
        assert_eq!(ErrorCode::from_code(32), None);
        assert_eq!(ErrorCode::from_code(u64::MAX), None);
        assert_eq!(ErrorCode::Gap.name(), "gap");
        assert_eq!(ErrorCode::UnsupportedSuite.code(), 29);
    }
}
