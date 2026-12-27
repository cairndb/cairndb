//! The program's configuration, read from environment variables: where to listen, where the
//! store is, the relay's public origin, and the operator's settings (`spec/sync.md` section 16,
//! "Relay operator settings"). The origin and the admission policy are required; every other
//! value has a default. The limits of section 14 may be lowered, never raised
//! ([`Settings::check`]). The program's own limits on connections and memory, the proxies it
//! trusts, and the web origins it lets in (CORS) are read here too.

use std::net::SocketAddr;
use std::path::PathBuf;

use cairndb_crypto::Key;
use cairndb_relay::{MAX_BLOB_READ, Settings, TokenAdmission};
use cairndb_sync::protocol::{Connection, MAX_MESSAGE_BYTES, SyncOptions};

use crate::keys::{AccountKeys, read_keys, read_secret};
use crate::network::{LOOPBACK, Network};
use crate::object_storage::{ObjectStorageConfig, Secret};

/// Everything the program reads at start.
#[derive(Clone, Debug)]
pub struct Config {
    /// The address and port to listen on. `CAIRNDB_RELAY_LISTEN`, `127.0.0.1:8080` by default.
    pub listen: SocketAddr,
    /// The store's file. `CAIRNDB_RELAY_STORE`, `cairndb-relay.sqlite3` by default.
    pub store: PathBuf,
    /// The relay's settings, its public origin from `CAIRNDB_RELAY_ORIGIN`.
    pub settings: Settings,
    /// Who may create a database (`CAIRNDB_RELAY_ADMISSION`).
    pub admission: Admission,
    /// The cookie that carries the app's token to the app's access hook
    /// ([`run_with`](crate::run_with)) when a request has no `cairndb-app-token` header, as a
    /// browser's WebSocket cannot send one: `cairndb-app-token` by default.
    pub app_token_cookie: String,
    /// The keys with which the app's server asks about accounts, limits them and deletes them
    /// (`spec/sync.md` section 10.4), from `CAIRNDB_RELAY_ACCOUNT_KEYS_FILE` or
    /// `CAIRNDB_RELAY_ACCOUNT_KEYS`: any of them is accepted. With none, the relay serves no
    /// such request.
    pub account_keys: AccountKeys,
    /// The S3-compatible object storage that keeps attachment content, from
    /// `CAIRNDB_RELAY_S3_ENDPOINT`, `_BUCKET`, `_KEY_ID`, `_SECRET` or `_SECRET_FILE`, `_REGION`
    /// and `_PREFIX`: none by default, and the store keeps everything.
    pub(crate) object_storage: Option<ObjectStorageConfig>,
    /// Warnings about the key files, such as other users being able to read one.
    pub(crate) key_file_warnings: Vec<String>,
    /// The request header that a proxy in front of the relay sets to the client's address
    /// (`CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`, for example `X-Forwarded-For`): the limits per
    /// address count by that address, its last value, the one the proxy added. It is read only
    /// on connections from [`Config::trusted_proxies`]; others count by the address they come
    /// from.
    pub client_address_header: Option<String>,
    /// The proxies whose client address header is read (`CAIRNDB_RELAY_TRUSTED_PROXIES`,
    /// addresses or networks such as `10.0.0.0/8`, separated by commas): this host's own
    /// (loopback) by default.
    pub(crate) trusted_proxies: Vec<Network>,
    /// The most connections open at once (`CAIRNDB_RELAY_MAX_CONNECTIONS`, 10,000 by
    /// default): past it, the relay accepts no more until one closes. Keep it well under the
    /// process's limit of open files. Each WebSocket may hold about 0.5 MiB outside
    /// [`Config::buffer_bytes`] before a login, and about 12 MiB after one, 25 MiB at worst.
    pub max_connections: usize,
    /// The most connections one client address may hold open
    /// (`CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS`, 32 by default), an IPv6 address counting by
    /// its /64; through a trusted proxy, its WebSocket connections. Raise it for many clients
    /// behind one address, such as an office or a carrier's network.
    pub connections_per_address: usize,
    /// The most blob uploads and downloads one client address may have in flight
    /// (`CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS`, 8 by default), an IPv6 address counting by its
    /// /56; each may hold 4 MiB of the memory for bytes in flight. Fewer when that would let
    /// one address hold more than a quarter of [`Config::transfer_bytes`], though always one
    /// ([`Config::transfers_at_once`]). One session token has at most 2.
    pub transfers_per_address: usize,
    /// The memory for request bytes in flight (`CAIRNDB_RELAY_BUFFER_BYTES`, 256 MiB by
    /// default, at least 20 MiB): upload parts, WebSocket messages, download answers and
    /// WebSocket replies over 8 KiB, from when they are read or made until the relay has
    /// handled them or they are written. It is shared in three: blob transfers have
    /// [`Config::transfer_bytes`], large replies [`Config::reply_bytes`], WebSocket messages
    /// the rest ([`Config::message_bytes`]), so that on the relay no
    /// message waits for a slow transfer or for a client that reads its replies slowly. Past their share, transfers and
    /// messages wait, and a large reply is refused for a second.
    pub buffer_bytes: usize,
    /// The share of [`Config::buffer_bytes`] for blob transfers in flight, upload parts and
    /// download answers (`CAIRNDB_RELAY_TRANSFER_BYTES`, half of it by default, less
    /// if that would not leave 12 MiB): at least 4 MiB, and at most what leaves 6 MiB each for
    /// large replies and WebSocket messages.
    pub transfer_bytes: usize,
    /// The share of [`Config::buffer_bytes`] for WebSocket replies over 8 KiB not yet written
    /// (`CAIRNDB_RELAY_REPLY_BYTES`, by default half of what [`Config::transfer_bytes`]
    /// leaves): at least 6 MiB, and at most what leaves 6 MiB for WebSocket messages. One
    /// client address, an IPv6 address counting by its /56, may hold a quarter of it, or 6 MiB
    /// if that is more; with 24 MiB or more, the last 6 MiB are for addresses that hold none.
    /// Past these, a reply is refused with `rateLimited` and a wait of a second. So at least
    /// four slow addresses are needed to use it up with 24 MiB or more, two with 12 MiB, and
    /// one with 6 MiB: give a relay on the internet at least 24 MiB.
    pub reply_bytes: usize,
    /// The origins of the web pages that may make requests (`CAIRNDB_RELAY_ALLOWED_ORIGINS`,
    /// exact origins such as `https://app.example.org`, separated by commas): each gets CORS
    /// headers for the blob requests, and a WebSocket or request from a page on any other
    /// origin but the relay's own (`CAIRNDB_RELAY_ORIGIN`), always let in, is refused. None by
    /// default: no CORS headers, and only pages on the relay's own origin are let in; a request
    /// with no `Origin`, not from a page, is not checked.
    pub allowed_origins: Vec<String>,
}

/// Who may create a database (`spec/sync.md` section 10.3).
#[derive(Clone, Debug)]
#[non_exhaustive]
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

/// Connections open at once unless the operator sets another number.
const DEFAULT_MAX_CONNECTIONS: usize = 10_000;
/// Connections per client address unless the operator sets another number.
const DEFAULT_CONNECTIONS_PER_ADDRESS: usize = 32;
const DEFAULT_TRANSFERS_PER_ADDRESS: usize = 8;
/// Memory for bytes in flight unless the operator sets another amount: 256 MiB.
const DEFAULT_BUFFER_BYTES: usize = 256 << 20;
/// The least memory for bytes in flight: twice an upload part or a download answer, and a largest
/// message each for replies and for messages, so that every share holds the largest it takes.
const LEAST_BUFFER_BYTES: usize = 2 * (MAX_BLOB_READ + MAX_MESSAGE_BYTES);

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
    ("CAIRNDB_RELAY_SNAPSHOT_GRACE_DAYS", "snapshot_grace"),
    ("CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS", "attachment_grace"),
    (
        "CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS",
        "unfinished_blob_lifetime",
    ),
];

/// The settings of the object storage. With any of them set, all but the region and the prefix
/// must be. No message shows the secret.
fn object_storage(
    variable: &impl Fn(&str) -> Option<String>,
    warnings: &mut Vec<String>,
) -> Result<Option<ObjectStorageConfig>, String> {
    const ENDPOINT: &str = "CAIRNDB_RELAY_S3_ENDPOINT";
    const BUCKET: &str = "CAIRNDB_RELAY_S3_BUCKET";
    const KEY_ID: &str = "CAIRNDB_RELAY_S3_KEY_ID";
    const SECRET: &str = "CAIRNDB_RELAY_S3_SECRET";
    const REGION: &str = "CAIRNDB_RELAY_S3_REGION";
    const PREFIX: &str = "CAIRNDB_RELAY_S3_PREFIX";
    let secret = read_secret(variable, SECRET, warnings)?;
    let [endpoint, bucket, key_id, region, prefix] =
        [ENDPOINT, BUCKET, KEY_ID, REGION, PREFIX].map(variable);
    if secret.is_none()
        && [&endpoint, &bucket, &key_id, &region, &prefix]
            .iter()
            .all(|value| value.is_none())
    {
        return Ok(None);
    }
    let (Some(endpoint), Some(bucket), Some(key_id), Some((secret_name, secret))) =
        (endpoint, bucket, key_id, secret)
    else {
        return Err(format!(
            "an object storage needs {ENDPOINT}, {BUCKET}, {KEY_ID}, and {SECRET} or {SECRET}_FILE"
        ));
    };
    // The object's address is built from these, and signed: no character in them needs an escape.
    let plain = |text: &str, others: &[u8]| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || others.contains(&b))
    };
    let dots = |text: &str| text.split('/').any(|part| matches!(part, "" | "." | ".."));
    let text = endpoint.trim();
    let endpoint = crate::http::cors::normalize(text.strip_suffix('/').unwrap_or(text))
        .filter(|origin| origin.starts_with("https://") || is_this_host(origin))
        .ok_or(format!(
            "{ENDPOINT}: https:// and a host, without a path or a bucket, such as \
             https://s3.eu-central-1.amazonaws.com (http:// only for this host itself), not {endpoint}"
        ))?;
    if !plain(&bucket, b"-._") || dots(&bucket) {
        return Err(format!("{BUCKET}: not a bucket's name: {bucket}"));
    }
    if !plain(&key_id, b"-._") {
        return Err(format!("{KEY_ID}: not an access key id"));
    }
    let region = region.unwrap_or_else(|| "us-east-1".to_owned());
    if !plain(&region, b"-") {
        return Err(format!("{REGION}: not a region's name: {region}"));
    }
    let prefix = match prefix.as_deref().map(|text| text.trim_matches('/')) {
        None | Some("") => String::new(),
        Some(text) if plain(text, b"-._/") && !dots(text) => format!("{text}/"),
        Some(text) => {
            return Err(format!(
                "{PREFIX}: letters, digits and `-._/` only, not {text}"
            ));
        }
    };
    let secret = secret.trim();
    if secret.is_empty() || !secret.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!("{secret_name}: not a secret access key"));
    }
    Ok(Some(ObjectStorageConfig {
        endpoint,
        region,
        bucket,
        prefix,
        key_id,
        secret: Secret::new(secret),
    }))
}

/// Whether `origin`, as `normalize` writes it, is `http` on this host.
fn is_this_host(origin: &str) -> bool {
    let host = origin.strip_prefix("http://").unwrap_or_default();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

/// What the operator agreed with the app's server: the admission policy and the account keys, with
/// the warnings about their files.
fn app_server(
    variable: &impl Fn(&str) -> Option<String>,
) -> Result<(Admission, AccountKeys, Vec<String>), String> {
    let mut warnings = Vec::new();
    let keys = read_keys(variable, ADMISSION_KEYS, &mut warnings)?;
    let admission_keys = AccountKeys::new(keys.as_deref().unwrap_or_default());
    let admission = admission(variable, keys)?;
    let account_keys = account_keys(variable, &admission, &admission_keys, &mut warnings)?;
    Ok((admission, account_keys, warnings))
}

/// `CAIRNDB_RELAY_ACCOUNT_KEYS` or its file, none of them one of the `admission_keys`. What is
/// about accounts is set only with `token`: an account is a token's subject.
fn account_keys(
    variable: &impl Fn(&str) -> Option<String>,
    admission: &Admission,
    admission_keys: &AccountKeys,
    warnings: &mut Vec<String>,
) -> Result<AccountKeys, String> {
    const KEYS: &str = "CAIRNDB_RELAY_ACCOUNT_KEYS";
    let keys = read_keys(variable, KEYS, warnings)?;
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
            crate::http::cors::normalize(part).ok_or(format!(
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
    let origin = crate::http::cors::normalize(bare).ok_or(format!(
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

/// The settings given in days, kept in milliseconds.
const IN_DAYS: &[&str] = &[
    "snapshot_grace",
    "attachment_grace",
    "unfinished_blob_lifetime",
];
/// A day, in milliseconds.
const DAY: u64 = 24 * 60 * 60_000;

impl Config {
    /// The configuration that `variable` gives, for example `std::env::var`.
    ///
    /// # Errors
    ///
    /// A message naming the variable that is missing or not valid.
    pub fn from_variables(variable: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let origin = variable("CAIRNDB_RELAY_ORIGIN")
            .ok_or("CAIRNDB_RELAY_ORIGIN is required: the relay's public origin, such as https://relay.example.org")?;
        let origin = relay_origin(&origin)?;
        let listen = match variable("CAIRNDB_RELAY_LISTEN") {
            Some(text) => text
                .parse()
                .map_err(|_| format!("CAIRNDB_RELAY_LISTEN: not an address and port: {text}"))?,
            None => SocketAddr::from(([127, 0, 0, 1], 8080)),
        };
        let store = variable("CAIRNDB_RELAY_STORE")
            .map_or_else(|| PathBuf::from("cairndb-relay.sqlite3"), PathBuf::from);
        let (admission, account_keys, mut key_file_warnings) = app_server(&variable)?;
        let object_storage = object_storage(&variable, &mut key_file_warnings)?;
        let mut settings = Settings::new(&origin);
        settings.quota_bytes = Some(DEFAULT_QUOTA);
        database_limits(&variable, &admission, &mut settings)?;
        settings.accept_clock = accept_clock(&variable)?;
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
            } else {
                format!("{name}: from {} to {}", invalid.least, invalid.most)
            }
        })?;
        let client_address_header = header_name(&variable)?;
        let trusted_proxies = match variable("CAIRNDB_RELAY_TRUSTED_PROXIES") {
            Some(text) => text
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| {
                    Network::parse(part).ok_or(format!(
                        "CAIRNDB_RELAY_TRUSTED_PROXIES: not an address or network: {part}"
                    ))
                })
                .collect::<Result<_, _>>()?,
            None => LOOPBACK.to_vec(),
        };
        let max_connections = number(
            &variable,
            "CAIRNDB_RELAY_MAX_CONNECTIONS",
            DEFAULT_MAX_CONNECTIONS,
            1,
        )?;
        let most = tokio::sync::Semaphore::MAX_PERMITS;
        let connections_per_address = number(
            &variable,
            "CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS",
            DEFAULT_CONNECTIONS_PER_ADDRESS,
            1,
        )?;
        let transfers_per_address = number(
            &variable,
            "CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS",
            DEFAULT_TRANSFERS_PER_ADDRESS,
            1,
        )?;
        let (buffer_bytes, transfer_bytes, reply_bytes) = buffer(&variable)?;
        let allowed_origins = allowed_origins(&variable)?;
        if max_connections > most || buffer_bytes > most {
            return Err(format!(
                "CAIRNDB_RELAY_MAX_CONNECTIONS and CAIRNDB_RELAY_BUFFER_BYTES: at most {most}"
            ));
        }
        Ok(Self {
            listen,
            store,
            settings,
            admission,
            account_keys,
            object_storage,
            key_file_warnings,
            app_token_cookie: "cairndb-app-token".to_owned(),
            client_address_header,
            trusted_proxies,
            max_connections,
            connections_per_address,
            transfers_per_address,
            buffer_bytes,
            transfer_bytes,
            reply_bytes,
            allowed_origins,
        })
    }

    /// The share of [`Config::buffer_bytes`] for WebSocket messages read and not yet handled:
    /// what [`Config::transfer_bytes`] and [`Config::reply_bytes`] leave, 0 if they leave
    /// nothing.
    #[must_use]
    pub fn message_bytes(&self) -> usize {
        self.buffer_bytes
            .saturating_sub(self.transfer_bytes)
            .saturating_sub(self.reply_bytes)
    }

    /// The transfers one client address may have in flight: [`Config::transfers_per_address`],
    /// or as many as hold a quarter of [`Config::transfer_bytes`] if that is fewer, at least 1.
    #[must_use]
    pub fn transfers_at_once(&self) -> usize {
        let quarter = self.transfer_bytes / 4 / MAX_BLOB_READ;
        self.transfers_per_address.min(quarter.max(1))
    }

    /// Checks the three shares of the buffer again, as a program that embeds the relay may set
    /// them itself.
    pub(crate) fn check_buffer(&self) -> Result<(), String> {
        check_shares(self.buffer_bytes, self.transfer_bytes, self.reply_bytes)
    }

    /// What looks wrong in how the client's address is found, for the program to print at
    /// start.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = self.key_file_warnings.clone();
        if self.settings.accept_clock {
            warnings.push(
                "CAIRNDB_RELAY_ACCEPT_CLOCK=1: the first deletion pass takes the clock as right \
                 however far it is past the last one; unset it once the relay has started"
                    .to_owned(),
            );
        }
        let is_limited = !self.account_keys.is_empty() || self.settings.account_bytes.is_some();
        if is_limited && self.settings.databases_per_admission.is_none() {
            warnings.push(
                "accounts have a limit in bytes but not in databases, whose lists of devices are \
                 not counted: set CAIRNDB_RELAY_DATABASES_PER_SUBJECT too"
                    .to_owned(),
            );
        }
        if self.settings.account_bytes == Some(0) && self.account_keys.is_empty() {
            warnings.push(format!(
                "{ACCOUNT_BYTES}=0 and no account key: no account can store anything"
            ));
        }
        let named = self.trusted_proxies != LOOPBACK;
        match &self.client_address_header {
            None if named => warnings.push(
                "CAIRNDB_RELAY_TRUSTED_PROXIES is set but CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER is not: \
                 no header is read, and every client counts by the address it comes from"
                    .to_owned(),
            ),
            Some(header) => {
                if self.trusted_proxies.iter().any(Network::is_everything) {
                    warnings.push(format!(
                        "CAIRNDB_RELAY_TRUSTED_PROXIES trusts every address: any client can set \
                         {header} to an address of its choice"
                    ));
                }
                let only_loopback = self.trusted_proxies.iter().all(Network::is_loopback);
                if only_loopback && !self.listen.ip().is_loopback() {
                    warnings.push(format!(
                        "{header} is read only from a proxy on this host, but the relay listens \
                         on {}: if the proxy is elsewhere, name it in CAIRNDB_RELAY_TRUSTED_PROXIES",
                        self.listen
                    ));
                }
            }
            None => {}
        }
        warnings
    }
}

/// The whole number in `name`, at least `least`; `default` when it is not set.
/// `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`, if set: it must be a header name.
fn header_name(variable: &impl Fn(&str) -> Option<String>) -> Result<Option<String>, String> {
    let name = variable("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER").filter(|h| !h.is_empty());
    match name {
        Some(name) if axum::http::HeaderName::try_from(name.as_str()).is_err() => Err(format!(
            "CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER: not a header name: {name}"
        )),
        name => Ok(name),
    }
}

fn number(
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

/// `CAIRNDB_RELAY_BUFFER_BYTES` and the shares of it for blob transfers,
/// `CAIRNDB_RELAY_TRANSFER_BYTES` (half by default), and for large replies,
/// `CAIRNDB_RELAY_REPLY_BYTES` (half of the rest by default), checked with [`check_shares`].
fn buffer(variable: &impl Fn(&str) -> Option<String>) -> Result<(usize, usize, usize), String> {
    let buffer_bytes = number(
        variable,
        "CAIRNDB_RELAY_BUFFER_BYTES",
        DEFAULT_BUFFER_BYTES,
        LEAST_BUFFER_BYTES,
    )?;
    let transfer_bytes = number(
        variable,
        "CAIRNDB_RELAY_TRANSFER_BYTES",
        (buffer_bytes / 2).min(buffer_bytes - 2 * MAX_MESSAGE_BYTES),
        MAX_BLOB_READ,
    )?;
    let reply_bytes = number(
        variable,
        "CAIRNDB_RELAY_REPLY_BYTES",
        buffer_bytes.saturating_sub(transfer_bytes) / 2,
        0,
    )?;
    check_shares(buffer_bytes, transfer_bytes, reply_bytes)?;
    Ok((buffer_bytes, transfer_bytes, reply_bytes))
}

/// Whether each share of the buffer holds the largest item it takes: with less, a download or
/// a message of that size would wait for ever, and a reply be refused each time.
fn check_shares(
    buffer_bytes: usize,
    transfer_bytes: usize,
    reply_bytes: usize,
) -> Result<(), String> {
    if transfer_bytes < MAX_BLOB_READ {
        return Err(format!(
            "CAIRNDB_RELAY_TRANSFER_BYTES (`transfer_bytes`): at least {MAX_BLOB_READ}, for a \
             part of a download, not {transfer_bytes}"
        ));
    }
    let left = buffer_bytes.saturating_sub(transfer_bytes);
    if left < 2 * MAX_MESSAGE_BYTES {
        return Err(format!(
            "CAIRNDB_RELAY_TRANSFER_BYTES (`transfer_bytes`): at most \
             CAIRNDB_RELAY_BUFFER_BYTES (`buffer_bytes`) less {}, for the largest WebSocket \
             message and the largest reply",
            2 * MAX_MESSAGE_BYTES
        ));
    }
    let most = left - MAX_MESSAGE_BYTES;
    if !(MAX_MESSAGE_BYTES..=most).contains(&reply_bytes) {
        return Err(format!(
            "CAIRNDB_RELAY_REPLY_BYTES (`reply_bytes`): at least {MAX_MESSAGE_BYTES}, for the \
             largest reply, and at most {most}, which leaves as much for the largest WebSocket \
             message, not {reply_bytes}"
        ));
    }
    Ok(())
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
        "snapshot_grace" => settings.snapshot_grace = value.checked_mul(DAY).ok_or(())?,
        "attachment_grace" => settings.attachment_grace = value.checked_mul(DAY).ok_or(())?,
        "unfinished_blob_lifetime" => {
            settings.unfinished_blob_lifetime = value.checked_mul(DAY).ok_or(())?;
        }
        _ => unreachable!("every field of VARIABLES is set here"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn config(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let vars: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Config::from_variables(|name| vars.get(name).cloned())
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

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn account_keys_come_with_token_admission_and_are_never_shown() {
        let token = ("CAIRNDB_RELAY_ADMISSION", "token");
        let admission = ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY);
        let none = config(&[ORIGIN, token, admission]).unwrap();
        assert!(none.account_keys.is_empty());
        assert_eq!(none.settings.account_bytes, None);

        let other = "5a".repeat(32);
        let two = format!("{other},{}", "5b".repeat(32));
        let keys = ("CAIRNDB_RELAY_ACCOUNT_KEYS", two.as_str());
        let bytes = ("CAIRNDB_RELAY_ACCOUNT_BYTES", "0");
        let set = config(&[ORIGIN, token, admission, keys, bytes]).unwrap();
        assert_eq!(set.settings.account_bytes, Some(0));
        assert!(set.account_keys.accept(&[0x5a; 32]) && set.account_keys.accept(&[0x5b; 32]));
        assert!(!set.account_keys.accept(&[0x5c; 32]));
        let admission_key = crate::keys::hexadecimal_key(KEY).unwrap();
        assert!(!set.account_keys.accept(&admission_key), "another key");
        assert_eq!(format!("{:?}", set.account_keys), "AccountKeys(2 keys)");

        // Two warnings without a limit on databases and without a key, none with both.
        let count = |set: &[(&str, &str)]| config(set).unwrap().warnings().len();
        assert_eq!(count(&[ORIGIN, token, admission, bytes]), 2);
        let per_subject = ("CAIRNDB_RELAY_DATABASES_PER_SUBJECT", "3");
        assert_eq!(
            count(&[ORIGIN, token, admission, keys, bytes, per_subject]),
            0
        );

        let same = ("CAIRNDB_RELAY_ACCOUNT_KEYS", KEY);
        let error = config(&[ORIGIN, token, admission, same]).unwrap_err();
        assert!(error.contains("admission key too") && !error.contains(KEY));
        let too_much = ("CAIRNDB_RELAY_ACCOUNT_BYTES", "9007199254740992");
        assert!(config(&[ORIGIN, token, admission, too_much]).is_err());
        for wrong in [keys, bytes] {
            let error = config(&[ORIGIN, OPEN, wrong]).unwrap_err();
            assert!(error.contains("only with CAIRNDB_RELAY_ADMISSION=token"));
        }
        for bad in [&other[..62], " , "] {
            let bad = ("CAIRNDB_RELAY_ACCOUNT_KEYS", bad);
            let error = config(&[ORIGIN, token, admission, bad]).unwrap_err();
            assert!(error.starts_with("CAIRNDB_RELAY_ACCOUNT_KEYS"), "{error}");
            assert!(!error.contains("5a5a"), "the key is not shown");
        }
    }

    #[test]
    fn token_admission_needs_keys_and_never_shows_them() {
        let token = ("CAIRNDB_RELAY_ADMISSION", "token");
        assert!(
            config(&[ORIGIN, token])
                .unwrap_err()
                .contains("CAIRNDB_RELAY_ADMISSION_KEYS")
        );
        let keys = format!("{KEY},\n {}", KEY.to_uppercase());
        let two = config(&[ORIGIN, token, ("CAIRNDB_RELAY_ADMISSION_KEYS", &keys)]).unwrap();
        assert!(
            matches!(&two.admission, Admission::Token(t) if format!("{t:?}") == "TokenAdmission(2 keys)")
        );
        assert_eq!(
            two.settings.databases_per_address, None,
            "the app's server decides"
        );
        assert_eq!(two.settings.databases_per_admission, None);
        for bad in [
            &KEY[..62],
            &format!("{}g", &KEY[..63]),
            &format!("{KEY}00"),
            "é".repeat(32).as_str(),
            " , ",
        ] {
            let error =
                config(&[ORIGIN, token, ("CAIRNDB_RELAY_ADMISSION_KEYS", bad)]).unwrap_err();
            assert!(error.starts_with("CAIRNDB_RELAY_ADMISSION_KEYS"), "{error}");
            assert!(
                bad.trim().is_empty() || !error.contains(bad),
                "the key is not shown"
            );
        }
        let file = std::env::temp_dir().join(format!("cairndb-admission-{}", std::process::id()));
        std::fs::write(&file, format!("{KEY}\n")).unwrap();
        let path = file.to_str().unwrap();
        let from_file = config(&[ORIGIN, token, ("CAIRNDB_RELAY_ADMISSION_KEYS_FILE", path)]);
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(from_file.unwrap().admission, Admission::Token(_)));
        let both = [
            ORIGIN,
            token,
            ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY),
            ("CAIRNDB_RELAY_ADMISSION_KEYS_FILE", path),
        ];
        assert!(config(&both).is_err());
        assert!(config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY)]).is_err());
        let subject = ("CAIRNDB_RELAY_DATABASES_PER_SUBJECT", "3");
        let counted = config(&[
            ORIGIN,
            token,
            ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY),
            subject,
        ]);
        assert_eq!(counted.unwrap().settings.databases_per_admission, Some(3));
        assert!(config(&[ORIGIN, OPEN, subject]).is_err());
        let minutes = ("CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES", "5");
        assert!(
            config(&[
                ORIGIN,
                token,
                ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY),
                minutes
            ])
            .is_ok()
        );
        assert!(config(&[ORIGIN, OPEN, minutes]).is_err());
        let zero = ("CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES", "0");
        assert!(config(&[ORIGIN, token, ("CAIRNDB_RELAY_ADMISSION_KEYS", KEY), zero]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_others_can_read_is_warned_of() {
        use std::os::unix::fs::PermissionsExt;
        let file = std::env::temp_dir().join(format!("cairndb-keys-{}", std::process::id()));
        std::fs::write(&file, KEY).unwrap();
        let path = file.to_str().unwrap();
        let token = ("CAIRNDB_RELAY_ADMISSION", "token");
        let keys = ("CAIRNDB_RELAY_ADMISSION_KEYS_FILE", path);
        let mode = |bits| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(bits));
        mode(0o644).unwrap();
        let shared = config(&[ORIGIN, token, keys]).unwrap().warnings();
        mode(0o600).unwrap();
        let private = config(&[ORIGIN, token, keys]).unwrap().warnings();
        std::fs::remove_file(&file).unwrap();
        assert!(shared[0].contains("chmod 600"), "{shared:?}");
        assert!(private.is_empty(), "{private:?}");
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

    #[test]
    fn the_origin_and_admission_are_required() {
        assert!(config(&[OPEN]).is_err());
        let config = config(&[ORIGIN, OPEN]).unwrap();
        let mut settings = Settings::new("https://relay.example.org");
        settings.quota_bytes = Some(1 << 30);
        settings.databases_per_address = Some(10);
        assert_eq!(config.settings, settings);
        assert!(matches!(config.admission, Admission::Open));
        assert_eq!(config.app_token_cookie, "cairndb-app-token");
        assert_eq!(config.client_address_header, None);
        assert_eq!(config.trusted_proxies, LOOPBACK);
        assert_eq!(config.max_connections, 10_000);
        assert_eq!(config.connections_per_address, 32);
        assert_eq!(config.transfers_per_address, 8);
        assert_eq!(config.transfers_at_once(), 8);
        assert_eq!(config.buffer_bytes, 256 << 20);
        assert_eq!(config.transfer_bytes, 128 << 20);
        assert_eq!(config.reply_bytes, 64 << 20);
        assert_eq!(config.message_bytes(), 64 << 20);
        assert_eq!(config.warnings(), Vec::<String>::new());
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

    /// Blob transfers have half the buffer unless set, large replies half of the rest,
    /// WebSocket messages what is left; each share holds at least its largest item.
    #[test]
    fn the_buffer_is_shared_in_three() {
        let least = config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_BUFFER_BYTES", "20971520")]).unwrap();
        assert_eq!(least.transfer_bytes, 8 << 20);
        assert_eq!(least.transfers_at_once(), 1, "a quarter is under 4 MiB");
        let many = ("CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS", "100");
        assert_eq!(
            config(&[ORIGIN, OPEN, many]).unwrap().transfers_at_once(),
            8
        );
        let few = ("CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS", "3");
        assert_eq!(config(&[ORIGIN, OPEN, few]).unwrap().transfers_at_once(), 3);
        assert_eq!(least.reply_bytes, 6 << 20);
        assert_eq!(least.message_bytes(), 6 << 20);
        let odd = ("CAIRNDB_RELAY_BUFFER_BYTES", "20971521");
        let shared = config(&[ORIGIN, OPEN, odd]).unwrap();
        assert_eq!(
            shared.transfer_bytes + shared.reply_bytes + shared.message_bytes(),
            20_971_521
        );
        let set = ("CAIRNDB_RELAY_TRANSFER_BYTES", "4194304");
        let least = config(&[ORIGIN, OPEN, odd, set]).unwrap();
        assert_eq!(least.transfer_bytes, 4 << 20);
        assert_eq!(least.reply_bytes, 8 << 20);
        assert_eq!(least.message_bytes(), (8 << 20) + 1);
        let most = ("CAIRNDB_RELAY_TRANSFER_BYTES", "8388609");
        assert_eq!(
            config(&[ORIGIN, OPEN, odd, most]).unwrap().message_bytes(),
            6 << 20
        );
        for bad in ["4194303", "8388610", "20971521"] {
            let set = ("CAIRNDB_RELAY_TRANSFER_BYTES", bad);
            assert!(config(&[ORIGIN, OPEN, odd, set]).is_err(), "{bad}");
        }
        let replies = |bytes| {
            let set = ("CAIRNDB_RELAY_REPLY_BYTES", bytes);
            config(&[
                ORIGIN,
                OPEN,
                ("CAIRNDB_RELAY_BUFFER_BYTES", "33554432"),
                set,
            ])
        };
        assert_eq!(replies("10485760").unwrap().message_bytes(), 6 << 20);
        assert_eq!(replies("6291456").unwrap().message_bytes(), 10 << 20);
        for bad in ["6291455", "10485761", "0", "much"] {
            let error = replies(bad).unwrap_err();
            assert!(error.starts_with("CAIRNDB_RELAY_REPLY_BYTES"), "{error}");
        }
    }

    #[test]
    fn proxies_are_networks_and_odd_ones_are_warned_of() {
        let proxies = |text| {
            config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_TRUSTED_PROXIES", text)])
                .map(|c| c.trusted_proxies)
        };
        let networks = proxies("10.0.0.0/8, 2001:db8::/32,192.0.2.7").unwrap();
        let has = |ip: &str| networks.iter().any(|n| n.contains(ip.parse().unwrap()));
        assert!(has("10.200.3.4"));
        assert!(has("::ffff:10.1.1.1"), "IPv4 written as IPv6");
        assert!(has("2001:db8:ffff::1"));
        assert!(has("192.0.2.7"));
        assert!(!has("192.0.2.8"));
        assert!(!has("11.0.0.1"));
        assert!(proxies("10.0.0.0/33").is_err());
        assert!(proxies("proxy.example.org").is_err());

        let header = ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X-Forwarded-For");
        let everyone = ("CAIRNDB_RELAY_TRUSTED_PROXIES", "0.0.0.0/0");
        let wide = config(&[ORIGIN, OPEN, header, everyone]).unwrap();
        assert!(wide.trusted_proxies[0].contains("203.0.113.9".parse().unwrap()));
        assert!(wide.warnings()[0].contains("every address"));
        let open_port = ("CAIRNDB_RELAY_LISTEN", "0.0.0.0:8080");
        let elsewhere = config(&[ORIGIN, OPEN, header, open_port]).unwrap();
        assert!(elsewhere.warnings()[0].contains("only from a proxy on this host"));
        let unused =
            config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_TRUSTED_PROXIES", "10.0.0.1")]).unwrap();
        assert!(unused.warnings()[0].contains("no header is read"));
        let bad = ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X Forwarded");
        assert!(config(&[ORIGIN, OPEN, bad]).is_err());
        let fine = config(&[ORIGIN, OPEN, header]).unwrap();
        assert_eq!(fine.warnings(), Vec::<String>::new());
    }

    #[test]
    fn connection_and_memory_limits_have_floors() {
        let set = |name, value| config(&[ORIGIN, OPEN, (name, value)]);
        assert_eq!(
            set("CAIRNDB_RELAY_MAX_CONNECTIONS", "50")
                .unwrap()
                .max_connections,
            50
        );
        assert!(set("CAIRNDB_RELAY_MAX_CONNECTIONS", "0").is_err());
        let per = set("CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS", "500").unwrap();
        assert_eq!(per.connections_per_address, 500);
        assert!(set("CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS", "0").is_err());
        assert!(set("CAIRNDB_RELAY_BUFFER_BYTES", "1000").is_err());
        let huge = usize::MAX.to_string();
        assert!(set("CAIRNDB_RELAY_BUFFER_BYTES", &huge).is_err());
        let memory = set("CAIRNDB_RELAY_BUFFER_BYTES", "33554432").unwrap();
        assert_eq!(memory.buffer_bytes, 32 << 20);
    }

    #[test]
    fn limits_may_be_lowered_not_raised() {
        let lowered = config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_LOGINS_PER_MINUTE", "5")]).unwrap();
        assert_eq!(lowered.settings.logins_per_minute, 5);
        assert!(config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_LOGINS_PER_MINUTE", "11")]).is_err());
        assert!(config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_BATCH_BURST", "0")]).is_err());
        assert!(config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_QUOTA_BYTES", "lots")]).is_err());
        let quota = config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_QUOTA_BYTES", "1000")]).unwrap();
        assert_eq!(quota.settings.quota_bytes, Some(1000));
        let accept = config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_ACCEPT_CLOCK", "1")]).unwrap();
        assert!(accept.settings.accept_clock);
        assert!(accept.warnings()[0].contains("CAIRNDB_RELAY_ACCEPT_CLOCK"));
        assert!(config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_ACCEPT_CLOCK", "yes")]).is_err());
        let grace = config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_SNAPSHOT_GRACE_DAYS", "60")]).unwrap();
        assert_eq!(grace.settings.snapshot_grace, 60 * DAY);
        let short = config(&[ORIGIN, OPEN, ("CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS", "0")]);
        assert_eq!(
            short.unwrap_err(),
            "CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS: a number of days, at least 1"
        );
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

    const S3: [(&str, &str); 4] = [
        ("CAIRNDB_RELAY_S3_ENDPOINT", "https://s3.example.org/"),
        ("CAIRNDB_RELAY_S3_BUCKET", "attachments"),
        ("CAIRNDB_RELAY_S3_KEY_ID", "key-id"),
        ("CAIRNDB_RELAY_S3_SECRET", "not/shown+anywhere="),
    ];

    /// [`S3`] with `changes`: another value, or one more.
    fn s3(changes: &[(&'static str, &'static str)]) -> Result<Config, String> {
        let mut pairs = vec![ORIGIN, OPEN];
        pairs.extend(S3);
        pairs.extend(changes);
        config(&pairs)
    }

    #[test]
    fn an_object_storage_is_off_or_given_in_full() {
        assert!(config(&[ORIGIN, OPEN]).unwrap().object_storage.is_none());
        let storage = s3(&[]).unwrap().object_storage.unwrap();
        assert_eq!(storage.endpoint, "https://s3.example.org");
        assert_eq!((&*storage.region, &*storage.prefix), ("us-east-1", ""));
        for (missing, (name, _)) in S3.iter().enumerate() {
            let mut pairs = vec![ORIGIN, OPEN];
            pairs.extend(S3);
            pairs.remove(2 + missing);
            let error = config(&pairs).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
        let prefixed = s3(&[
            ("CAIRNDB_RELAY_S3_PREFIX", "/a/b/"),
            ("CAIRNDB_RELAY_S3_REGION", "eu-central-1"),
        ]);
        let storage = prefixed.unwrap().object_storage.unwrap();
        assert_eq!(
            (&*storage.region, &*storage.prefix),
            ("eu-central-1", "a/b/")
        );
    }

    #[test]
    fn an_object_storage_is_reached_over_https_or_on_this_host() {
        for (endpoint, good) in [
            ("http://127.0.0.1:9000", true),
            ("http://localhost:9000", true),
            ("http://[::1]:9000", true),
            ("https://storage.internal:9000", true),
            ("http://storage.internal:9000", false),
            ("http://127.0.0.1.example.org", false),
            ("https://s3.example.org/bucket", false),
            ("https://user@s3.example.org", false),
            ("s3.example.org", false),
            ("", false),
        ] {
            let read = s3(&[("CAIRNDB_RELAY_S3_ENDPOINT", endpoint)]);
            assert_eq!(read.is_ok(), good, "{endpoint}");
        }
    }

    #[test]
    fn what_an_object_storage_could_not_be_asked_with_is_refused_and_the_secret_not_shown() {
        for (name, value) in [
            ("CAIRNDB_RELAY_S3_BUCKET", "a/b"),
            ("CAIRNDB_RELAY_S3_BUCKET", ".."),
            ("CAIRNDB_RELAY_S3_PREFIX", "a//b"),
            ("CAIRNDB_RELAY_S3_PREFIX", "../b"),
            ("CAIRNDB_RELAY_S3_PREFIX", "a b"),
            ("CAIRNDB_RELAY_S3_REGION", "eu/central"),
            ("CAIRNDB_RELAY_S3_KEY_ID", "a\nb"),
            ("CAIRNDB_RELAY_S3_SECRET", "hidden words"),
            ("CAIRNDB_RELAY_S3_SECRET", ""),
            ("CAIRNDB_RELAY_S3_SECRET_FILE", "both"),
        ] {
            let error = s3(&[(name, value)]).unwrap_err();
            assert!(error.contains("CAIRNDB_RELAY_S3_"), "{error}");
            assert!(
                !error.contains("hidden") && !error.contains("shown"),
                "{error}"
            );
        }
        assert!(!format!("{:?}", s3(&[]).unwrap()).contains("shown"));
    }

    #[test]
    fn an_object_storages_secret_is_read_from_a_file() {
        let name = format!("cairndb-s3-secret-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, "from-the-file\n").unwrap();
        let mut pairs = vec![ORIGIN, OPEN];
        pairs.extend(&S3[..3]);
        let file = path.display().to_string();
        pairs.push(("CAIRNDB_RELAY_S3_SECRET_FILE", &file));
        assert!(config(&pairs).unwrap().object_storage.is_some());
        std::fs::remove_file(&path).unwrap();
        assert!(config(&pairs).is_err());
    }
}
