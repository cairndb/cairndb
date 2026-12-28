//! What the operator sets, from the Worker's variables, and what this platform cannot keep of it.

use cairndb_relay::{Admission, Operator, parse_keys};

/// The most connections by default: each may hold a little memory that no limit counts.
const MAX_CONNECTIONS: usize = 4_000;
/// How often a connection's silence is checked unless the operator sets another time: each check
/// is an alarm, which is billed.
const SILENCE_CHECK: u64 = 10 * 60_000;
/// The device lists kept in memory unless the operator sets another size: an object has 128 MB for
/// everything.
const DEVICE_LIST_CACHE: usize = 16 << 20;

/// The operator's choices, from the variables of the Worker as JSON, each a text.
pub fn operator(variables: &str) -> Result<Operator, String> {
    let variables: serde_json::Value =
        serde_json::from_str(variables).map_err(|e| format!("the variables: {e}"))?;
    let variable = |name: &str| variables[name].as_str().map(str::to_owned);
    for name in ["CAIRNDB_RELAY_ADMISSION_KEYS", "CAIRNDB_RELAY_ACCOUNT_KEYS"] {
        if variable(&format!("{name}_FILE")).is_some() {
            return Err(format!(
                "{name}_FILE: there are no files here; put the keys in the secret {name}"
            ));
        }
    }
    let mut operator = Operator::from_variables(&variable, |name| {
        variable(name)
            .map(|text| parse_keys(name, &text))
            .transpose()
    })?;
    // The databases an address creates in a day are counted in memory, which is lost when the
    // object sleeps. So that limit, and open admission, which needs it, are for trying the relay.
    if !is_local(&operator.settings.origin) {
        if matches!(operator.admission, Admission::Open) {
            return Err(
                "CAIRNDB_RELAY_ADMISSION=open: only for trying the relay on your own computer; \
                 use `token`, or `closed` once your databases are created"
                    .to_owned(),
            );
        }
        if operator.settings.databases_per_address.is_some() {
            return Err(
                "CAIRNDB_RELAY_DATABASES_PER_ADDRESS: cannot be kept here, where the relay \
                 forgets addresses when it sleeps; use CAIRNDB_RELAY_DATABASES_PER_SUBJECT"
                    .to_owned(),
            );
        }
    }
    if variable("CAIRNDB_RELAY_MAX_CONNECTIONS").is_none() {
        operator.max_connections = MAX_CONNECTIONS;
    }
    if variable("CAIRNDB_RELAY_SILENCE_CHECK_MINUTES").is_none() {
        operator.settings.silence_check = SILENCE_CHECK;
    }
    if variable("CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES").is_none() {
        operator.settings.device_list_cache_bytes = DEVICE_LIST_CACHE;
    }
    Ok(operator)
}

/// Whether `origin` is this computer's own.
pub fn is_local(origin: &str) -> bool {
    let host = origin.split_once("://").map_or("", |(_, host)| host);
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|local| {
        host.strip_prefix(local)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
    })
}
