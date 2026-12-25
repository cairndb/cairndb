//! The sync options (`spec/sync.md` section 16) from the package's object.

use cairndb::Error;
use cairndb::sync::{AttachmentDownload, AttachmentStore, SyncOptions};
use cairndb_sync::protocol::{Backoff, When};
use wasm_bindgen::prelude::*;

use crate::convert::{get, whole};
use crate::errors::invalid;

/// The largest `maxSnapshotBytes` in WebAssembly, the default: opening a snapshot holds it
/// sealed and opened at once, and the memory of a module ends at 4 GiB, past which an allocation
/// ends the module. A larger value counts as this one, so that the content is refused instead.
const MAX_SNAPSHOT_BYTES: u64 = 1 << 30;

/// What `maxSnapshotBytes` counts as here.
const fn max_snapshot_bytes(asked: u64) -> u64 {
    if asked < MAX_SNAPSHOT_BYTES {
        asked
    } else {
        MAX_SNAPSHOT_BYTES
    }
}

// The crate is built for WebAssembly only and has no test runner, so its build checks this.
const _: () = {
    assert!(max_snapshot_bytes(1 << 20) == 1 << 20);
    assert!(max_snapshot_bytes(1 << 30) == 1 << 30);
    assert!(max_snapshot_bytes((1 << 30) + 1) == 1 << 30);
    assert!(max_snapshot_bytes(u64::MAX) == 1 << 30);
};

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
        let given = (!given.is_undefined()).then_some(given);
        given.map(|n| whole(&n, &format!("`{name}`"))).transpose()
    };
    let size = |name: &str| -> Result<Option<usize>, Error> {
        Ok(number(name)?.map(|n| usize::try_from(n).unwrap_or(usize::MAX)))
    };
    options.when = when(&get(value, "when"), options.when)?;
    if let Some(n) = number("interval")? {
        options.interval = n;
    }
    if let Some(n) = number("batchWindow")? {
        options.batch_window = n;
    }
    if let Some(n) = number("steadyBatchWindow")? {
        options.steady_batch_window = n;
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
        options.max_snapshot_bytes = max_snapshot_bytes(n);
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
    if let Some(n) = number("transferTimeout")? {
        options.transfer_timeout = n;
    }
    if let Some(n) = number("attachmentRetryMax")? {
        options.attachment_retry_max = n;
    }
    if let Some(n) = number("paddingMinimum")? {
        options.padding_minimum = n;
    }
    options.ask_admission = get(value, "askAdmission").as_bool() == Some(true);
    let compress = get(value, "compressBeforeEncryption");
    if !compress.is_undefined() {
        options.compress_before_encryption = compress
            .as_bool()
            .ok_or_else(|| invalid("`compressBeforeEncryption` must be a boolean"))?;
    }
    options.attachment_store = store(&get(value, "attachmentStore"))?;
    options.attachment_download = download(&get(value, "attachmentDownload"))?;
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

/// `when`; left out, or not a string, it is `default`.
fn when(given: &JsValue, default: When) -> Result<When, Error> {
    match given.as_string().as_deref() {
        None => Ok(default),
        Some("live") => Ok(When::Live),
        Some("interval") => Ok(When::Interval),
        Some("manual") => Ok(When::Manual),
        Some(_) => Err(invalid(
            "`when` must be \"live\", \"interval\" or \"manual\"",
        )),
    }
}

/// `attachmentStore`: `"sync"` (also when left out) or `"none"`.
fn store(given: &JsValue) -> Result<AttachmentStore, Error> {
    match given.as_string().as_deref() {
        Some("sync") => Ok(AttachmentStore::Sync),
        Some("none") => Ok(AttachmentStore::None),
        _ if given.is_undefined() => Ok(AttachmentStore::Sync),
        _ => Err(invalid("`attachmentStore` must be \"sync\" or \"none\"")),
    }
}

/// `attachmentDownload`: `"onDemand"` (also when left out), `"all"` or `{ upTo: bytes }`.
fn download(given: &JsValue) -> Result<AttachmentDownload, Error> {
    match given.as_string().as_deref() {
        Some("onDemand") => return Ok(AttachmentDownload::OnDemand),
        Some("all") => return Ok(AttachmentDownload::All),
        _ if given.is_undefined() => return Ok(AttachmentDownload::OnDemand),
        _ => {}
    }
    let up_to = get(given, "upTo");
    if up_to.is_undefined() {
        return Err(invalid(
            "`attachmentDownload` must be \"onDemand\", \"all\" or { upTo: bytes }",
        ));
    }
    whole(&up_to, "`attachmentDownload.upTo`").map(AttachmentDownload::UpTo)
}
