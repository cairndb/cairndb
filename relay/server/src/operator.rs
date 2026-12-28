//! What the operator sets, read from variables by name (`spec/sync.md` section 16, "Relay operator
//! settings"): the relay's public origin, who may create a database, the limits, the keys shared
//! with the app's server, and the web origins let in. Every server that runs the relay reads them
//! here, so that a variable means the same everywhere. The origin and the admission policy are
//! required; the limits of section 14 may be lowered, never raised ([`Settings::check`]). Reading
//! files and the environment is the server's part.

use cairndb_crypto::Key;
use cairndb_sync::protocol::{Connection, SyncOptions};

use crate::access::{Access, AdmissionRequest, Admit, Open};
use crate::admission::TokenAdmission;
use crate::keys::AccountKeys;
use crate::origin::normalize;
use crate::settings::{DAY, MINUTE, Settings};

/// What the operator sets for any server that runs the relay.
#[derive(Clone, Debug)]
pub struct Operator {
    /// The relay's settings, its public origin from `CAIRNDB_RELAY_ORIGIN`.
    pub settings: Settings,
    /// Who may create a database (`CAIRNDB_RELAY_ADMISSION`).
    pub admission: Admission,
    /// The keys of the requests about accounts (`CAIRNDB_RELAY_ACCOUNT_KEYS`).
    pub account_keys: AccountKeys,
    /// The web origins let in (`CAIRNDB_RELAY_ALLOWED_ORIGINS`).
    pub allowed_origins: Vec<String>,
    /// The most connections open at once (`CAIRNDB_RELAY_MAX_CONNECTIONS`).
    pub max_connections: usize,
    /// The most connections one client address may hold open
    /// (`CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS`).
    pub connections_per_address: usize,
    /// The most blob uploads and downloads one client address may have in flight
    /// (`CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS`).
    pub transfers_per_address: usize,
}

impl Operator {
    /// What `variable` gives, for example `std::env::var`, with the keys that `keys` reads for a
    /// variable's name: [`parse_keys`](crate::parse_keys) of its text, or of a file's.
    ///
    /// # Errors
    ///
    /// A message naming the variable that is missing or not valid. It never shows a key.
    pub fn from_variables(
        variable: &impl Fn(&str) -> Option<String>,
        mut keys: impl FnMut(&str) -> Result<Option<Vec<Key>>, String>,
    ) -> Result<Self, String> {
        let origin = variable("CAIRNDB_RELAY_ORIGIN")
            .ok_or("CAIRNDB_RELAY_ORIGIN is required: the relay's public origin, such as https://relay.example.org")?;
        let mut settings = Settings::new(&relay_origin(&origin)?);
        let admission_keys = keys(ADMISSION_KEYS)?;
        let hashes = AccountKeys::new(admission_keys.as_deref().unwrap_or_default());
        let admission = admission(variable, admission_keys)?;
        let account_keys = account_keys(variable, &admission, &hashes, keys(ACCOUNT_KEYS)?)?;
        settings.quota_bytes = Some(DEFAULT_QUOTA);
        database_limits(variable, &admission, &mut settings)?;
        settings.accept_clock = accept_clock(variable)?;
        for (name, field) in VARIABLES {
            let Some(text) = variable(name) else {
                continue;
            };
            let value: u64 = text
                .parse()
                .map_err(|_| format!("{name}: not a whole number: {text}"))?;
            set(&mut settings, field, value).map_err(|()| format!("{name}: too large"))?;
        }
        settings.check().map_err(|invalid| {
            let name = VARIABLES
                .iter()
                .find(|(_, field)| *field == invalid.field)
                .map_or(invalid.field, |(name, _)| name);
            if IN_DAYS.contains(&invalid.field) {
                format!("{name}: a number of days, at least {}", invalid.least / DAY)
            } else if invalid.field == "silence_check" {
                format!(
                    "{name}: a number of minutes, at most {}",
                    invalid.most / MINUTE
                )
            } else {
                format!("{name}: from {} to {}", invalid.least, invalid.most)
            }
        })?;
        Ok(Self {
            settings,
            admission,
            account_keys,
            allowed_origins: allowed_origins(variable)?,
            max_connections: number(variable, "CAIRNDB_RELAY_MAX_CONNECTIONS", 10_000, 1)?,
            connections_per_address: number(
                variable,
                "CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS",
                32,
                1,
            )?,
            transfers_per_address: number(variable, "CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS", 8, 1)?,
        })
    }
}

/// The policy alone, for a server with no hook of the app's.
impl Access for Admission {
    fn admit(&self, request: &AdmissionRequest<'_>) -> Admit {
        match self {
            Self::Open => Open.admit(request),
            Self::Closed => Admit::Refused,
            Self::Token(tokens) => tokens.admit(request),
        }
    }
}

/// The keys of the requests about accounts; with `_FILE` after it, the file that holds them.
const ACCOUNT_KEYS: &str = "CAIRNDB_RELAY_ACCOUNT_KEYS";

/// The account keys, none of them one of the `admission_keys`. What is about accounts is set only
/// with `token`: an account is a token's subject.
fn account_keys(
    variable: &impl Fn(&str) -> Option<String>,
    admission: &Admission,
    admission_keys: &AccountKeys,
    keys: Option<Vec<Key>>,
) -> Result<AccountKeys, String> {
    const KEYS: &str = ACCOUNT_KEYS;
    let is_set = keys.is_some() || variable(ACCOUNT_BYTES).is_some();
    if is_set && !matches!(admission, Admission::Token(_)) {
        return Err(format!(
            "{KEYS}, {KEYS}_FILE and {ACCOUNT_BYTES}: only with CAIRNDB_RELAY_ADMISSION=token"
        ));
    }
    let keys = keys.unwrap_or_default();
    if keys.iter().any(|key| admission_keys.accept(key.as_bytes())) {
        return Err(format!(
            "{KEYS}: one of them is an admission key too; make another, so that who can make \
             tokens cannot delete accounts"
        ));
    }
    Ok(AccountKeys::new(&keys))
}

/// Who may create a database (`spec/sync.md` section 10.3).
#[derive(Clone, Debug)]
pub enum Admission {
    /// Anyone who reaches the relay (`open`): from one address, at most
    /// `CAIRNDB_RELAY_DATABASES_PER_ADDRESS` a day (10 by default).
    Open,
    /// No one (`closed`); the databases already on the relay keep working.
    Closed,
    /// A device whose admission value is a valid token that the app's server signed with one
    /// of the keys of `CAIRNDB_RELAY_ADMISSION_KEYS` or of the file
    /// `CAIRNDB_RELAY_ADMISSION_KEYS_FILE` (`token`).
    Token(TokenAdmission),
}

/// Databases one address may create in a day on an open relay, unless the operator sets
/// another number.
const DEFAULT_DATABASES_PER_ADDRESS: u32 = 10;

/// Each database's quota unless the operator sets one: 1 GiB.
const DEFAULT_QUOTA: u64 = 1 << 30;

/// What all the databases of one account may use together, unless the app's server sets another
/// limit.
const ACCOUNT_BYTES: &str = "CAIRNDB_RELAY_ACCOUNT_BYTES";

/// The admission keys; with `_FILE` after it, the file that holds them.
const ADMISSION_KEYS: &str = "CAIRNDB_RELAY_ADMISSION_KEYS";

/// The variables that hold settings, each with the field of [`Settings`] it sets.
const VARIABLES: &[(&str, &str)] = &[
    ("CAIRNDB_RELAY_QUOTA_BYTES", "quota_bytes"),
    (ACCOUNT_BYTES, "account_bytes"),
    ("CAIRNDB_RELAY_MAX_BLOB_BYTES", "max_blob_bytes"),
    (
        "CAIRNDB_RELAY_ENTRIES_PER_DEVICE_PER_DAY",
        "entries_per_device_per_day",
    ),
    ("CAIRNDB_RELAY_ENTRIES_PER_DATABASE", "entries_per_database"),
    ("CAIRNDB_RELAY_LOGINS_PER_MINUTE", "logins_per_minute"),
    (
        "CAIRNDB_RELAY_MAILBOX_REQUESTS_PER_MINUTE",
        "mailbox_requests_per_minute",
    ),
    ("CAIRNDB_RELAY_BATCHES_PER_SECOND", "batches_per_second"),
    ("CAIRNDB_RELAY_BATCH_BURST", "batch_burst"),
    (
        "CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES",
        "device_list_cache_bytes",
    ),
    ("CAIRNDB_RELAY_SILENCE_CHECK_MINUTES", "silence_check"),
    ("CAIRNDB_RELAY_SNAPSHOT_GRACE_DAYS", "snapshot_grace"),
    ("CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS", "attachment_grace"),
    (
        "CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS",
        "unfinished_blob_lifetime",
    ),
];

/// The settings given in days, kept in milliseconds.
const IN_DAYS: &[&str] = &[
    "snapshot_grace",
    "attachment_grace",
    "unfinished_blob_lifetime",
];

/// `CAIRNDB_RELAY_ADMISSION`, and with `token` its keys. No default: whether anyone may
/// create databases is the operator's choice to make.
fn admission(
    variable: &impl Fn(&str) -> Option<String>,
    keys: Option<Vec<Key>>,
) -> Result<Admission, String> {
    const KEYS: &str = ADMISSION_KEYS;
    const TOKEN_MINUTES: &str = "CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES";
    let admission = match variable("CAIRNDB_RELAY_ADMISSION").as_deref() {
        Some("open") => Admission::Open,
        Some("closed") => Admission::Closed,
        Some("token") => {
            let keys = keys.ok_or(format!(
                "CAIRNDB_RELAY_ADMISSION=token needs {KEYS} or {KEYS}_FILE"
            ))?;
            let minutes = number(variable, TOKEN_MINUTES, 60, 1)?;
            let longest = u64::try_from(minutes)
                .ok()
                .and_then(|m| m.checked_mul(60_000))
                .ok_or(format!("{TOKEN_MINUTES}: too large"))?;
            let tokens = TokenAdmission::new(keys).ok_or(format!("{KEYS}: no key"))?;
            return Ok(Admission::Token(tokens.with_longest_life(longest)));
        }
        other => {
            return Err(format!(
                "CAIRNDB_RELAY_ADMISSION is required: `open` (anyone may create databases), \
                 `token` (a device with a token your app's server signed) or `closed`, not {}",
                other.unwrap_or("unset")
            ));
        }
    };
    if keys.is_some() || variable(TOKEN_MINUTES).is_some() {
        return Err(format!(
            "{KEYS}, {KEYS}_FILE and {TOKEN_MINUTES}: only with CAIRNDB_RELAY_ADMISSION=token"
        ));
    }
    Ok(admission)
}

/// The limits on creating databases: per address a day (10 by default on an open relay) and,
/// with token admission, per subject.
fn database_limits(
    variable: &impl Fn(&str) -> Option<String>,
    admission: &Admission,
    settings: &mut Settings,
) -> Result<(), String> {
    settings.databases_per_address = match variable("CAIRNDB_RELAY_DATABASES_PER_ADDRESS") {
        Some(text) => Some(text.parse().ok().filter(|n| *n > 0).ok_or(format!(
            "CAIRNDB_RELAY_DATABASES_PER_ADDRESS: a whole number from 1, not {text}"
        ))?),
        None => matches!(admission, Admission::Open).then_some(DEFAULT_DATABASES_PER_ADDRESS),
    };
    if let Some(text) = variable("CAIRNDB_RELAY_DATABASES_PER_SUBJECT") {
        if !matches!(admission, Admission::Token(_)) {
            return Err(
                "CAIRNDB_RELAY_DATABASES_PER_SUBJECT: only with CAIRNDB_RELAY_ADMISSION=token"
                    .to_owned(),
            );
        }
        settings.databases_per_admission = Some(text.parse().ok().filter(|n| *n > 0).ok_or(
            format!("CAIRNDB_RELAY_DATABASES_PER_SUBJECT: a whole number from 1, not {text}"),
        )?);
    }
    Ok(())
}

/// `CAIRNDB_RELAY_ACCEPT_CLOCK`: whether the first deletion pass accepts the clock.
fn accept_clock(variable: impl Fn(&str) -> Option<String>) -> Result<bool, String> {
    match variable("CAIRNDB_RELAY_ACCEPT_CLOCK").as_deref() {
        None | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(other) => Err(format!("CAIRNDB_RELAY_ACCEPT_CLOCK: 1 or 0, not {other}")),
    }
}

/// `CAIRNDB_RELAY_ALLOWED_ORIGINS`: the web origins whose pages may make requests, each
/// written as a browser writes it; none when it is not set.
fn allowed_origins(variable: impl Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    let Some(text) = variable("CAIRNDB_RELAY_ALLOWED_ORIGINS") else {
        return Ok(Vec::new());
    };
    text.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            normalize(part).ok_or(format!(
                "CAIRNDB_RELAY_ALLOWED_ORIGINS: not an origin such as https://app.example.org: {part}"
            ))
        })
        .collect()
}

/// `CAIRNDB_RELAY_ORIGIN` as devices sign it at login (`spec/sync.md` section 7.1): scheme and
/// host in lower case, the port only if it is not the scheme's default. One `/` at the end is
/// let pass, as a URL is often written; a path, or anything that is not an origin, stops the
/// relay at start rather than refuse every login. So does an origin that devices refuse to
/// connect to, though a browser may know it, such as one with `_` in its host.
fn relay_origin(text: &str) -> Result<String, String> {
    let trimmed = text.trim();
    let bare = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let origin = normalize(bare).ok_or(format!(
        "CAIRNDB_RELAY_ORIGIN: not an origin such as https://relay.example.org: {text}"
    ))?;
    // The device's own check, so that the two never differ.
    if Connection::new(&origin, SyncOptions::default()).is_err() {
        return Err(format!(
            "CAIRNDB_RELAY_ORIGIN: devices cannot connect to {text}: the host may have only \
             letters, digits, `.` and `-` (or be an IPv6 address in brackets), and the port \
             must be from 1 to 65535"
        ));
    }
    Ok(origin)
}

/// Sets the field `field` of `settings`.
fn set(settings: &mut Settings, field: &str, value: u64) -> Result<(), ()> {
    let small = |value: u64| u32::try_from(value).map_err(|_| ());
    let size = |value: u64| usize::try_from(value).map_err(|_| ());
    match field {
        "quota_bytes" => settings.quota_bytes = Some(value),
        "account_bytes" => settings.account_bytes = Some(value),
        "max_blob_bytes" => settings.max_blob_bytes = value,
        "entries_per_device_per_day" => settings.entries_per_device_per_day = value,
        "entries_per_database" => settings.entries_per_database = value,
        "logins_per_minute" => settings.logins_per_minute = small(value)?,
        "mailbox_requests_per_minute" => settings.mailbox_requests_per_minute = small(value)?,
        "batches_per_second" => settings.batches_per_second = small(value)?,
        "batch_burst" => settings.batch_burst = small(value)?,
        "device_list_cache_bytes" => settings.device_list_cache_bytes = size(value)?,
        "silence_check" => settings.silence_check = value.checked_mul(MINUTE).ok_or(())?,
        "snapshot_grace" => settings.snapshot_grace = value.checked_mul(DAY).ok_or(())?,
        "attachment_grace" => settings.attachment_grace = value.checked_mul(DAY).ok_or(())?,
        "unfinished_blob_lifetime" => {
            settings.unfinished_blob_lifetime = value.checked_mul(DAY).ok_or(())?;
        }
        _ => unreachable!("every field of VARIABLES is set here"),
    }
    Ok(())
}

/// The whole number in the variable `name`, at least `least`; `default` when it is not set.
///
/// # Errors
///
/// A message naming the variable: it holds something else.
pub fn number(
    variable: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: usize,
    least: usize,
) -> Result<usize, String> {
    let Some(text) = variable(name) else {
        return Ok(default);
    };
    match text.parse::<usize>() {
        Ok(value) if value >= least => Ok(value),
        _ => Err(format!(
            "{name}: a whole number of at least {least}, not {text}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn config(pairs: &[(&str, &str)]) -> Result<Operator, String> {
        let vars: HashMap<_, _> = pairs.iter().copied().collect();
        let variable = |name: &str| vars.get(name).map(|value| (*value).to_owned());
        Operator::from_variables(&variable, |name| {
            variable(name)
                .map(|text| crate::parse_keys(name, &text))
                .transpose()
        })
    }

    const ORIGIN: (&str, &str) = ("CAIRNDB_RELAY_ORIGIN", "https://relay.example.org");
    const OPEN: (&str, &str) = ("CAIRNDB_RELAY_ADMISSION", "open");

    #[test]
    fn admission_must_be_chosen() {
        assert!(
            config(&[ORIGIN])
                .unwrap_err()
                .contains("CAIRNDB_RELAY_ADMISSION")
        );
        assert!(config(&[ORIGIN, ("CAIRNDB_RELAY_ADMISSION", "maybe")]).is_err());
        let closed = config(&[ORIGIN, ("CAIRNDB_RELAY_ADMISSION", "closed")]).unwrap();
        assert!(matches!(closed.admission, Admission::Closed));
        assert_eq!(closed.settings.databases_per_address, None);
    }

    #[test]
    fn allowed_origins_are_exact_origins() {
        assert_eq!(
            config(&[ORIGIN, OPEN]).unwrap().allowed_origins,
            Vec::<String>::new()
        );
        let two = (
            "CAIRNDB_RELAY_ALLOWED_ORIGINS",
            "https://App.example.org:443, http://localhost:5173,",
        );
        assert_eq!(
            config(&[ORIGIN, OPEN, two]).unwrap().allowed_origins,
            ["https://app.example.org", "http://localhost:5173"]
        );
        for bad in ["*", "https://app.example.org/", "app.example.org", "null"] {
            let given = ("CAIRNDB_RELAY_ALLOWED_ORIGINS", bad);
            assert!(config(&[ORIGIN, OPEN, given]).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_open_relay_limits_databases_per_address() {
        let open = config(&[ORIGIN, OPEN]).unwrap();
        assert_eq!(open.settings.databases_per_address, Some(10));
        let per = ("CAIRNDB_RELAY_DATABASES_PER_ADDRESS", "100");
        assert_eq!(
            config(&[ORIGIN, OPEN, per])
                .unwrap()
                .settings
                .databases_per_address,
            Some(100)
        );
        let none = ("CAIRNDB_RELAY_DATABASES_PER_ADDRESS", "0");
        assert!(config(&[ORIGIN, OPEN, none]).is_err());
    }

    /// The relay's origin is kept as devices sign it, whatever case or trailing `/` it is
    /// written with; anything that is not an origin stops the relay at start.
    #[test]
    fn the_origin_is_kept_as_devices_sign_it() {
        for given in [
            "https://relay.example.org",
            "https://relay.example.org/",
            "HTTPS://Relay.Example.org:443/",
            " https://relay.example.org ",
        ] {
            let origin = ("CAIRNDB_RELAY_ORIGIN", given);
            assert_eq!(
                config(&[origin, OPEN]).unwrap().settings.origin,
                "https://relay.example.org",
                "{given}"
            );
        }
        for bad in [
            "relay.example.org",
            "https://relay.example.org/sync",
            "https://relay.example.org//",
            "ftp://relay.example.org",
        ] {
            let origin = ("CAIRNDB_RELAY_ORIGIN", bad);
            assert!(config(&[origin, OPEN]).is_err(), "{bad}");
        }
        // Origins that devices refuse, which would leave a relay no device can use.
        for bad in [
            "https://relay_x.example.org",
            "https://relay.example.org,https://other.example.org",
            "https://relay,x.example.org",
            "https://relay\\x.example.org",
            "https://relay.example.org:0",
            "https://a:b:8080",
            "https://[::1]x",
        ] {
            let origin = ("CAIRNDB_RELAY_ORIGIN", bad);
            let error = config(&[origin, OPEN]).unwrap_err();
            assert!(error.starts_with("CAIRNDB_RELAY_ORIGIN: "), "{error}");
        }
        let local = ("CAIRNDB_RELAY_ORIGIN", "http://[::1]:8080");
        assert!(config(&[local, OPEN]).is_ok());
    }

    /// The attachment grace period is 30 days by default, and a whole number of days of at
    /// least 7 (`spec/sync.md` section 4.1).
    #[test]
    fn the_attachment_grace_period_is_days_of_at_least_seven() {
        let grace = |days| config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS", days)]);
        assert_eq!(
            config(&[ORIGIN, OPEN]).unwrap().settings.attachment_grace,
            30 * DAY
        );
        assert_eq!(grace("7").unwrap().settings.attachment_grace, 7 * DAY);
        assert_eq!(grace("365").unwrap().settings.attachment_grace, 365 * DAY);
        assert_eq!(
            grace("6").unwrap_err(),
            "CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS: a number of days, at least 7"
        );
        let huge = u64::MAX.to_string();
        for refused in ["0", "-7", "7.5", "a week", "", huge.as_str()] {
            assert!(grace(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn silence_is_checked_at_least_every_ten_minutes() {
        let check = |minutes| {
            let set = ("CAIRNDB_RELAY_SILENCE_CHECK_MINUTES", minutes);
            config(&[ORIGIN, OPEN, set]).map(|operator| operator.settings.silence_check)
        };
        assert_eq!(config(&[ORIGIN, OPEN]).unwrap().settings.silence_check, 0);
        assert_eq!(check("10").unwrap(), 10 * MINUTE);
        assert_eq!(
            check("11").unwrap_err(),
            "CAIRNDB_RELAY_SILENCE_CHECK_MINUTES: a number of minutes, at most 10"
        );
    }
}
