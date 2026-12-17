//! The program's configuration, read from environment variables: where to listen, where the
//! store is, the relay's public origin, and the operator's settings (`spec/sync.md` section 16,
//! "Relay operator settings"). Only the origin is required; every other value has a default.
//! The limits of section 14 may be lowered, never raised ([`Settings::check`]). Not read yet:
//! admission by a token the operator checks (10.3), the access hook, browser origins (CORS) and
//! the snapshot grace period.

use std::net::SocketAddr;
use std::path::PathBuf;

use cairndb_relay::Settings;

/// Everything the program reads at start.
#[derive(Clone, Debug)]
pub struct Config {
    /// The address and port to listen on. `CAIRNDB_RELAY_LISTEN`, `127.0.0.1:8080` by default.
    pub listen: SocketAddr,
    /// The store's file. `CAIRNDB_RELAY_STORE`, `cairndb-relay.sqlite3` by default.
    pub store: PathBuf,
    /// The relay's settings, its public origin from `CAIRNDB_RELAY_ORIGIN`.
    pub settings: Settings,
    /// Whether new databases may be created (`CAIRNDB_RELAY_ADMISSION`, `open` or `closed`).
    pub admission_open: bool,
    /// The request header that a proxy in front of the relay sets to the client's address
    /// (`CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`, for example `X-Forwarded-For`): the rate
    /// limits count by that address, its last value, the one the proxy added. Without it,
    /// they count by the address the connection comes from. Set it only when every request
    /// comes through such a proxy: a client could otherwise give any address.
    pub client_address_header: Option<String>,
}

/// Each database's quota unless the operator sets one: 1 GiB.
const DEFAULT_QUOTA: u64 = 1 << 30;

/// The variables that hold settings, each with the field of [`Settings`] it sets.
const VARIABLES: &[(&str, &str)] = &[
    ("CAIRNDB_RELAY_QUOTA_BYTES", "quota_bytes"),
    ("CAIRNDB_RELAY_MAX_BLOB_BYTES", "max_blob_bytes"),
    ("CAIRNDB_RELAY_RACE_WINDOW_MS", "race_window"),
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
];

impl Config {
    /// The configuration that `variable` gives, for example `std::env::var`.
    ///
    /// # Errors
    ///
    /// A message naming the variable that is missing or not valid.
    pub fn from_variables(variable: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let origin = variable("CAIRNDB_RELAY_ORIGIN")
            .ok_or("CAIRNDB_RELAY_ORIGIN is required: the relay's public origin, such as https://relay.example.org")?;
        let listen = match variable("CAIRNDB_RELAY_LISTEN") {
            Some(text) => text
                .parse()
                .map_err(|_| format!("CAIRNDB_RELAY_LISTEN: not an address and port: {text}"))?,
            None => SocketAddr::from(([127, 0, 0, 1], 8080)),
        };
        let store = variable("CAIRNDB_RELAY_STORE")
            .map_or_else(|| PathBuf::from("cairndb-relay.sqlite3"), PathBuf::from);
        // No default: whether anyone may create databases is the operator's choice to make.
        let admission_open = match variable("CAIRNDB_RELAY_ADMISSION").as_deref() {
            Some("open") => true,
            Some("closed") => false,
            other => {
                return Err(format!(
                    "CAIRNDB_RELAY_ADMISSION is required: `open` (anyone may create databases) or `closed`, not {}",
                    other.unwrap_or("unset")
                ));
            }
        };
        let mut settings = Settings::new(&origin);
        settings.quota_bytes = Some(DEFAULT_QUOTA);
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
            format!("{name}: from {} to {}", invalid.least, invalid.most)
        })?;
        let client_address_header =
            variable("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER").filter(|h| !h.is_empty());
        Ok(Self {
            listen,
            store,
            settings,
            admission_open,
            client_address_header,
        })
    }
}

/// Sets the field `field` of `settings`.
fn set(settings: &mut Settings, field: &str, value: u64) -> Result<(), ()> {
    let small = |value: u64| u32::try_from(value).map_err(|_| ());
    let size = |value: u64| usize::try_from(value).map_err(|_| ());
    match field {
        "quota_bytes" => settings.quota_bytes = Some(value),
        "max_blob_bytes" => settings.max_blob_bytes = value,
        "race_window" => settings.race_window = value,
        "entries_per_device_per_day" => settings.entries_per_device_per_day = value,
        "entries_per_database" => settings.entries_per_database = value,
        "logins_per_minute" => settings.logins_per_minute = small(value)?,
        "mailbox_requests_per_minute" => settings.mailbox_requests_per_minute = small(value)?,
        "batches_per_second" => settings.batches_per_second = small(value)?,
        "batch_burst" => settings.batch_burst = small(value)?,
        "device_list_cache_bytes" => settings.device_list_cache_bytes = size(value)?,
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
        assert!(!closed.admission_open);
    }

    #[test]
    fn the_origin_and_admission_are_required() {
        assert!(config(&[OPEN]).is_err());
        let config = config(&[ORIGIN, OPEN]).unwrap();
        let mut settings = Settings::new("https://relay.example.org");
        settings.quota_bytes = Some(1 << 30);
        assert_eq!(config.settings, settings);
        assert!(config.admission_open);
        assert_eq!(config.client_address_header, None);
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
    }
}
