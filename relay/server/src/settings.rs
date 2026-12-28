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
/// A connection with no login is closed this long after it opened or sent its last mailbox
/// request (12.2): a pairing's mailbox reads keep it open.
pub(crate) const LOGIN_WAIT: u64 = MINUTE;
/// The least time between two `heads` pushes to one connection (5.2).
pub(crate) const PUSH_INTERVAL: u64 = 1_000;
/// The time between two devices that come back after the relay stopped (4.2): a login takes the
/// relay about a millisecond, so half of its time is left for sync.
pub(crate) const BETWEEN_RETURNS: u64 = 2;
/// The most that the last of them waits longer than the first, which more than 12,500 connections
/// reach.
pub(crate) const LONGEST_SPREAD: u64 = 25_000;
/// How long a mailbox lives from its first put (9.4).
pub(crate) const MAILBOX_LIFETIME: u64 = 10 * MINUTE;
/// The mailbox's slots (9.1, 9.2).
pub(crate) const MAILBOX_SLOTS: std::ops::RangeInclusive<u64> = 1..=4;
/// The most bytes of entries or grants in one reply, before `more` (section 14).
pub(crate) const MAX_REPLY_OBJECTS: usize = 4 << 20;
/// How long the batches a removed device stored above its cut-off are kept after the cut-off
/// was last set or moved (6.7): a reset may yet restate it.
pub(crate) const BEYOND_CUTOFF_KEPT: u64 = 90 * DAY;
/// After a removal or a reset was refused with `listChanged`: how long no other entry of a
/// device is taken, so that it is signed again on a list that stands still (6.7).
pub(crate) const REMOVALS_FIRST: u64 = 30_000;
/// The most heads an entry may leave the list with (6.7). Well below the 256 parents an entry
/// holds, so that a removal, which names every head, can always be made; devices that add to
/// one list at the same moment leave a few.
pub(crate) const MAX_HEADS: usize = 64;
/// The most that the time between two tries of such a removal counts. Longer than a device waits
/// between them: 30 seconds, and 2 minutes for batches that do not come (7.7).
pub(crate) const LOW_CUTOFF_GAP: u64 = 3 * 60 * 1000;
/// How long a device tries a removal whose cut-off is too low before the relay takes it (6.7).
pub(crate) const LOW_CUTOFF_WAIT: u64 = 10 * MINUTE;
/// The most snapshot headers the relay keeps for one database: the current one and those it
/// replaced, until the grace period deletes them or a new one takes the oldest's place
/// (section 14).
pub(crate) const MAX_KEPT_SNAPSHOTS: usize = 64;
/// The most grants the relay keeps to one recipient of one epoch's key (10.3), within the
/// 16,384 it keeps to the recipient: a current device that fills them blocks grants of that
/// epoch only, and the epoch its removal starts has room again. One that also starts and fills
/// 256 epochs reaches the 16,384, which outlasts its removal (threat-model.md 5.3).
pub(crate) const MAX_GRANTS_PER_EPOCH: u64 = 64;
/// What grants and snapshot headers may use beyond a database's quota, and beyond an account's
/// limit (section 14), so that a device that fills either can still be removed: some 200 grants. A snapshot's content is a blob
/// and must fit the quota itself. Fixed, as a device that adds without end must meet a limit.
pub(crate) const QUOTA_RESERVE: u64 = 1 << 20;
/// How far past the last deletion pass the clock may be before the next pass takes it for a
/// clock set wrong and is held back: a day, in milliseconds.
pub(crate) const CLOCK_JUMP: u64 = DAY;

/// What the operator sets. [`Settings::new`] gives the defaults of the spec for a relay whose
/// public origin is `origin`; the operator may lower the limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The relay's public origin, as devices configure it (7.1 step 2), for example
    /// `https://relay.example.org`. Logins are checked against it.
    pub origin: String,
    /// The largest sealed batch the relay takes, at most 5 MiB (section 14).
    pub max_batch_bytes: usize,
    /// The largest blob the relay takes (section 14: snapshots up to the operator's quota).
    /// 1 GiB by default.
    pub max_blob_bytes: u64,
    /// The bytes a database may use (10.3); `None` for no quota.
    pub quota_bytes: Option<u64>,
    /// The bytes the databases of one account may use together (10.4), for an account with no
    /// limit of its own ([`Relay::set_account_limit`](crate::Relay::set_account_limit)); `None`
    /// for no limit. With 0, an account stores nothing until it is given a limit.
    pub account_bytes: Option<u64>,
    /// The databases one admission value may create (10.3), counted under what the admission
    /// policy says ([`Admit`](crate::Admit)); `None` for no limit.
    pub databases_per_admission: Option<u64>,
    /// The databases one address may create in a day, an IPv6 address counting by its /64;
    /// `None` for no limit. A floor for a relay whose admission is open: it is counted in
    /// memory, so a restart forgets it, and it does not stop someone with many addresses.
    pub databases_per_address: Option<u32>,
    /// Device list entries a device may add in a day, and the identity too (6.7). 100 by default.
    pub entries_per_device_per_day: u64,
    /// Device list entries a database may hold before no device adds more (6.7). The identity
    /// still does, and removals and resets are always taken. 10,000 by default.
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
    /// The bytes of device list entries the relay keeps in memory, over every database: past
    /// it, the lists used least recently are dropped, and read from the store again when
    /// needed. The list in use is kept whatever its size. 64 MiB by default.
    pub device_list_cache_bytes: usize,
    /// How long a snapshot is current before the batches it covers are deleted, and how long
    /// a snapshot no longer current is kept, with its blob (8.4). At least a day; 30 days by
    /// default.
    pub snapshot_grace: u64,
    /// How long a whole attachment blob is kept after a current device asked to delete it,
    /// counted from the first request still standing (4.1): a device removed before then
    /// deletes nothing. At least 7 days; 30 days by default.
    pub attachment_grace: u64,
    /// How long a blob not whole is kept after its last part, before it is deleted (10.3). At
    /// least a day, so that an upload can go on with its session's token; 7 days by default.
    pub unfinished_blob_lifetime: u64,
    /// The batches, and marked attachment blobs (each counted as one), one deletion pass
    /// deletes in a database, so that no transaction runs long; the rest go at the next tick. At least 1; 10,000 by default.
    pub deletion_batches: usize,
    /// Whether the first deletion pass after start accepts the clock as it is. A pass is held
    /// back while the clock is more than a day past the last pass, as when it was set wrong;
    /// an operator who has checked it, or whose relay was stopped that long, sets this once.
    /// False by default.
    pub accept_clock: bool,
    /// How often a connection that is logged in is checked for its 90 seconds of silence, for a
    /// server where each check costs; at most 10 minutes (4.2). 0 by default: it is closed as
    /// soon as it was silent that long.
    pub silence_check: u64,
}

impl Settings {
    /// The spec's defaults, for a relay whose public origin is `origin`.
    #[must_use]
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_owned(),
            max_batch_bytes: cairndb_sync::batch::MAX_SEALED_BATCH_BYTES,
            max_blob_bytes: 1 << 30,
            quota_bytes: None,
            account_bytes: None,
            databases_per_admission: None,
            databases_per_address: None,
            entries_per_device_per_day: 100,
            entries_per_database: 10_000,
            logins_per_minute: 10,
            mailbox_requests_per_minute: 60,
            batches_per_second: 50,
            batch_burst: 500,
            device_list_cache_bytes: 64 << 20,
            snapshot_grace: 30 * DAY,
            attachment_grace: 30 * DAY,
            unfinished_blob_lifetime: 7 * DAY,
            deletion_batches: 10_000,
            accept_clock: false,
            silence_check: 0,
        }
    }

    /// Checks the limits of section 14: each may be lowered, never raised, and none that
    /// would stop the relay from working may be 0; the largest blob fits a signed 64-bit size,
    /// the device-list cache is at least 1 MiB, and the snapshot grace period and the life of an
    /// unfinished blob are at least a day. The
    /// program that serves the relay calls it before [`Relay::new`](crate::Relay::new).
    ///
    /// # Errors
    ///
    /// The first setting out of its range, by its field's name.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        let spec = Self::new(&self.origin);
        let one = |field, value: u64, most: u64| (field, value, 1, most);
        let ranges: [(&'static str, u64, u64, u64); 17] = [
            ("silence_check", self.silence_check, 0, 10 * MINUTE),
            (
                "account_bytes",
                self.account_bytes.unwrap_or(0),
                0,
                crate::accounts::MAX_ACCOUNT_BYTES,
            ),
            one(
                "max_batch_bytes",
                self.max_batch_bytes as u64,
                spec.max_batch_bytes as u64,
            ),
            one(
                "entries_per_device_per_day",
                self.entries_per_device_per_day,
                spec.entries_per_device_per_day,
            ),
            one(
                "entries_per_database",
                self.entries_per_database,
                spec.entries_per_database,
            ),
            one(
                "logins_per_minute",
                self.logins_per_minute.into(),
                spec.logins_per_minute.into(),
            ),
            one(
                "mailbox_requests_per_minute",
                self.mailbox_requests_per_minute.into(),
                spec.mailbox_requests_per_minute.into(),
            ),
            one(
                "batches_per_second",
                self.batches_per_second.into(),
                spec.batches_per_second.into(),
            ),
            one(
                "batch_burst",
                self.batch_burst.into(),
                spec.batch_burst.into(),
            ),
            // Stores keep sizes as signed 64-bit integers.
            one("max_blob_bytes", self.max_blob_bytes, i64::MAX as u64),
            (
                "device_list_cache_bytes",
                self.device_list_cache_bytes as u64,
                MIN_DEVICE_LIST_CACHE,
                u64::MAX,
            ),
            // A day at least, so that devices away for a while still find what they need.
            ("snapshot_grace", self.snapshot_grace, DAY, u64::MAX),
            // A week at least, so that a stolen device's requests fall with its removal.
            ("attachment_grace", self.attachment_grace, 7 * DAY, u64::MAX),
            (
                "unfinished_blob_lifetime",
                self.unfinished_blob_lifetime,
                DAY,
                u64::MAX,
            ),
            (
                "databases_per_admission",
                self.databases_per_admission.unwrap_or(1),
                1,
                u64::MAX,
            ),
            (
                "databases_per_address",
                self.databases_per_address.map_or(1, u64::from),
                1,
                u64::MAX,
            ),
            (
                "deletion_batches",
                self.deletion_batches as u64,
                1,
                u64::MAX,
            ),
        ];
        for (field, value, least, most) in ranges {
            if value < least || value > most {
                return Err(InvalidSetting { field, least, most });
            }
        }
        Ok(())
    }
}

/// A setting outside its range: from `least` to `most`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSetting {
    /// The field of [`Settings`].
    pub field: &'static str,
    /// The least it may be.
    pub least: u64,
    /// The most it may be: for the limits of section 14, the spec's.
    pub most: u64,
}

/// The smallest cache of device lists: 1 MiB.
const MIN_DEVICE_LIST_CACHE: u64 = 1 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_may_be_lowered_not_raised_nor_zero() {
        let origin = "https://relay.example.org";
        assert_eq!(Settings::new(origin).check(), Ok(()));
        let lowered = Settings {
            logins_per_minute: 5,
            ..Settings::new(origin)
        };
        assert_eq!(lowered.check(), Ok(()));
        for (settings, field) in [
            (
                Settings {
                    logins_per_minute: 11,
                    ..Settings::new(origin)
                },
                "logins_per_minute",
            ),
            (
                Settings {
                    batch_burst: 0,
                    ..Settings::new(origin)
                },
                "batch_burst",
            ),
        ] {
            assert_eq!(settings.check().map_err(|e| e.field), Err(field));
        }
    }
}
