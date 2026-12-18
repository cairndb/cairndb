//! The sync options (`spec/sync.md` section 16) from the package's object.

use cairndb::Error;
use cairndb::sync::SyncOptions;
use cairndb_sync::protocol::{Backoff, When};
use wasm_bindgen::prelude::*;

use crate::convert::{get, whole};
use crate::errors::invalid;

/// The sync options (`spec/sync.md` section 16) from the package's object, each left out
/// keeping its default. The host checks their ranges.
pub(super) fn options(value: &JsValue) -> Result<SyncOptions, Error> {
    let mut options = SyncOptions::default();
    if value.is_undefined() || value.is_null() {
        return Ok(options);
    }
    if !value.is_object() {
        return Err(invalid("`options` must be an object"));
    }
    let number = |name: &str| -> Result<Option<u64>, Error> {
        let given = get(value, name);
        if given.is_undefined() {
            Ok(None)
        } else {
            whole(&given, &format!("`{name}`")).map(Some)
        }
    };
    let size = |name: &str| -> Result<Option<usize>, Error> {
        Ok(number(name)?.map(|n| usize::try_from(n).unwrap_or(usize::MAX)))
    };
    match get(value, "when").as_string().as_deref() {
        None => {}
        Some("live") => options.when = When::Live,
        Some("interval") => options.when = When::Interval,
        Some("manual") => options.when = When::Manual,
        Some(_) => {
            return Err(invalid(
                "`when` must be \"live\", \"interval\" or \"manual\"",
            ));
        }
    }
    if let Some(n) = number("interval")? {
        options.interval = n;
    }
    if let Some(n) = number("batchWindow")? {
        options.batch_window = n;
    }
    if let Some(n) = size("maxBatchBytes")? {
        options.max_batch_bytes = n;
    }
    if let Some(n) = size("catchUpMemory")? {
        options.catch_up_memory = n;
    }
    if let Some(n) = number("reportInterval")? {
        options.report_interval = n;
    }
    if let Some(n) = number("waitingBatchAge")? {
        options.waiting_batch_age = n;
    }
    if let Some(n) = number("snapshotTransactions")? {
        options.snapshot_transactions = n;
    }
    if let Some(n) = number("snapshotBytes")? {
        options.snapshot_bytes = n;
    }
    if let Some(n) = number("maxSnapshotBytes")? {
        options.max_snapshot_bytes = n;
    }
    if let Some(n) = number("keepAlive")? {
        options.keep_alive = n;
    }
    if let Some(n) = number("deadAfter")? {
        options.dead_after = n;
    }
    if let Some(n) = number("replyTimeout")? {
        options.reply_timeout = n;
    }
    if let Some(n) = number("retryLater")? {
        options.retry_later = n;
    }
    if let Some(n) = number("pairingLifetime")? {
        options.pairing_lifetime = n;
    }
    for (name, backoff) in [
        ("reconnect", &mut options.reconnect),
        ("joinRetry", &mut options.join_retry),
    ] {
        let given = get(value, name);
        if given.is_undefined() {
            continue;
        }
        let first = whole(&get(&given, "first"), &format!("`{name}.first`"))?;
        let max = whole(&get(&given, "max"), &format!("`{name}.max`"))?;
        *backoff = Backoff { first, max };
    }
    options.check().map_err(|_| {
        invalid(format!(
            "the sync option `{}` is outside its allowed values",
            options.invalid_option().unwrap_or("options")
        ))
    })?;
    Ok(options)
}
