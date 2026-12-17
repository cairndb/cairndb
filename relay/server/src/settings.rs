//! The operator's settings (`spec/sync.md` section 16, "Relay operator settings") and the fixed
//! times and limits of sections 4, 7, 9 and 14 that the relay applies.

/// One minute, in milliseconds.
pub(crate) const MINUTE: u64 = 60_000;
/// One day, in milliseconds.
pub(crate) const DAY: u64 = 24 * 60 * MINUTE;

/// How long a challenge's nonce is valid (7.1 step 1).
pub(crate) const NONCE_LIFETIME: u64 = MINUTE;
/// How long a token is valid from its login (7.1 step 4).
pub(crate) const TOKEN_LIFETIME: u64 = DAY;
/// How long a token outlives the WebSocket that made it (7.1 step 4).
pub(crate) const TOKEN_AFTER_CLOSE: u64 = 10 * MINUTE;
/// A connection that has sent nothing for this long is closed (4.2).
pub(crate) const SILENCE: u64 = 90_000;
/// The least time between two `heads` pushes to one connection (5.2).
pub(crate) const PUSH_INTERVAL: u64 = 1_000;
/// How long a mailbox lives from its first put (9.4).
pub(crate) const MAILBOX_LIFETIME: u64 = 10 * MINUTE;
/// The mailbox's slots (9.1, 9.2).
pub(crate) const MAILBOX_SLOTS: std::ops::RangeInclusive<u64> = 1..=4;
/// The most bytes of entries or grants in one reply, before `more` (section 14).
pub(crate) const MAX_REPLY_OBJECTS: usize = 4 << 20;

/// What the operator sets. [`Settings::new`] gives the defaults of the spec for a relay whose
/// public origin is `origin`; the operator may lower the limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The relay's public origin, as devices configure it (7.1 step 2), for example
    /// `https://relay.example.org`. Logins are checked against it.
    pub origin: String,
    /// How long after the relay stored a device's removal that device may still send a
    /// `removeDevice` authorised in its own state (6.7). 10 minutes by default.
    pub race_window: u64,
    /// The largest sealed batch the relay takes, at most 5 MiB (section 14).
    pub max_batch_bytes: usize,
    /// The largest blob the relay takes (section 14: snapshots up to the operator's quota).
    /// 1 GiB by default.
    pub max_blob_bytes: u64,
    /// The bytes a database may use (10.3); `None` for no quota.
    pub quota_bytes: Option<u64>,
    /// The databases one admission value may create (10.3); `None` for no limit.
    pub databases_per_admission: Option<u64>,
    /// Device list entries a device may add in a day (6.7). 100 by default.
    pub entries_per_device_per_day: u64,
    /// Device list entries a database may hold (6.7). 10,000 by default.
    pub entries_per_database: u64,
    /// Logins a minute from one address (section 14). 10 by default.
    pub logins_per_minute: u32,
    /// Mailbox requests a minute from one address (section 14). 60 by default.
    pub mailbox_requests_per_minute: u32,
    /// Batches a second one device may store, and the burst allowed above it (section 14).
    /// 50 and 500 by default.
    pub batches_per_second: u32,
    /// The burst of batches allowed above `batches_per_second`.
    pub batch_burst: u32,
}

impl Settings {
    /// The spec's defaults, for a relay whose public origin is `origin`.
    #[must_use]
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_owned(),
            race_window: 10 * MINUTE,
            max_batch_bytes: cairndb_sync::batch::MAX_SEALED_BATCH_BYTES,
            max_blob_bytes: 1 << 30,
            quota_bytes: None,
            databases_per_admission: None,
            entries_per_device_per_day: 100,
            entries_per_database: 10_000,
            logins_per_minute: 10,
            mailbox_requests_per_minute: 60,
            batches_per_second: 50,
            batch_burst: 500,
        }
    }
}
