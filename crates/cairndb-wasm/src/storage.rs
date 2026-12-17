//! The SQLite file systems: OPFS in a browser Worker, `node:fs` in Node. Each is installed as
//! SQLite's default, so the core opens its files through it by path.

use std::cell::RefCell;

use sqlite_wasm_rs::WasmOsCallback;
use sqlite_wasm_vfs::sahpool::{OpfsSAHPoolCfgBuilder, OpfsSAHPoolUtil, install};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::convert::error_object;

/// A Worker that closed a moment ago still holds the pool's access handles for a few seconds,
/// and installing fails with `NoModificationAllowedError` meanwhile. Eight attempts one second
/// apart leave a margin over the two to four seen in tests. The app may give others
/// (`opfsRetry`).
const INSTALL_ATTEMPTS: u32 = 8;
const RETRY_DELAY_MS: u32 = 1_000;

/// Files the pool starts with: the database and its write-ahead log, the write-number record
/// and its log, and spare slots for SQLite's journals and temporary files.
const INITIAL_CAPACITY: usize = 12;

/// Files the pool holds at least: the initial ones, and an encrypted database's key file, its
/// lock, a key file being written, and a change of its files (`spec/encryption.md` section
/// 5.8: the copy, its key file and journal, the marker, the old files, and a rename's import).
const CAPACITY: usize = 20;

thread_local! {
    static POOL: RefCell<Option<OpfsSAHPoolUtil>> = const { RefCell::new(None) };
}

fn storage_error(message: &str) -> JsValue {
    error_object("storage", message)
}

/// Waits `milliseconds` with the global `setTimeout`.
async fn sleep(milliseconds: i32) -> Result<(), JsValue> {
    let global = js_sys::global();
    let set_timeout: js_sys::Function = js_sys::Reflect::get(&global, &"setTimeout".into())?
        .dyn_into()
        .map_err(|_| storage_error("setTimeout is missing"))?;
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        // The only failure is a wrong argument type, which these are not.
        let _ = set_timeout.call2(&global, &resolve, &milliseconds.into());
    });
    JsFuture::from(promise).await.map(|_| ())
}

/// Installs the OPFS file system for the databases in OPFS directory `directory`, as SQLite's
/// default. Only one Worker at a time can hold a directory: while another holds it, this tries
/// again `delay_ms` later, `attempts` times in all (default 8 attempts, 1,000 ms apart), then
/// fails with `storage`. Gives the number of attempts it took.
///
/// # Errors
///
/// `{ code: "storage", message }` if OPFS sync access handles are not available here (not a
/// dedicated Worker, not a secure context, or a browser without them), or the directory stays
/// held; `{ code: "invalidValue", message }` for 0 attempts.
#[wasm_bindgen(js_name = installOpfs)]
pub async fn install_opfs(
    directory: String,
    attempts: Option<u32>,
    delay_ms: Option<u32>,
) -> Result<u32, JsValue> {
    let attempts = attempts.unwrap_or(INSTALL_ATTEMPTS);
    if attempts == 0 {
        return Err(error_object(
            "invalidValue",
            "`opfsRetry.tries` must be at least 1",
        ));
    }
    // `setTimeout` takes at most 2^31 - 1 milliseconds.
    let delay = i32::try_from(delay_ms.unwrap_or(RETRY_DELAY_MS)).unwrap_or(i32::MAX);
    let config = OpfsSAHPoolCfgBuilder::new()
        .vfs_name("cairndb-opfs")
        .directory(&directory)
        .initial_capacity(INITIAL_CAPACITY)
        .build();
    let mut attempt = 1;
    let util = loop {
        match install::<WasmOsCallback>(&config, true).await {
            Ok(util) => break util,
            Err(error)
                if attempt < attempts
                    && error.to_string().contains("NoModificationAllowedError") =>
            {
                attempt += 1;
                sleep(delay).await?;
            }
            Err(error) => {
                return Err(storage_error(&format!(
                    "cannot open the OPFS directory `{directory}`: {error}"
                )));
            }
        }
    };
    util.ensure_capacity(CAPACITY)
        .await
        .map_err(|e| storage_error(&format!("cannot grow the OPFS pool: {e}")))?;
    POOL.with(|pool| pool.replace(Some(util)));
    Ok(attempt)
}

/// Runs `f` on the OPFS pool, or gives `None` if none is installed.
pub(crate) fn with_pool<T>(f: impl FnOnce(&OpfsSAHPoolUtil) -> T) -> Option<T> {
    POOL.with(|pool| pool.borrow().as_ref().map(f))
}

/// How many files the OPFS pool can hold; 0 if it is not installed.
#[wasm_bindgen(js_name = opfsCapacity)]
#[must_use]
pub fn opfs_capacity() -> u32 {
    POOL.with(|pool| {
        pool.borrow()
            .as_ref()
            .map_or(0, |u| u32::try_from(u.capacity()).unwrap_or(u32::MAX))
    })
}

/// Releases the OPFS pool's file handles, so another tab's Worker can open the database at once.
/// Call it after closing every database that uses the pool.
///
/// # Errors
///
/// `{ code: "storage", message }` if a file of the pool is still open.
#[wasm_bindgen(js_name = releaseOpfs)]
pub fn release_opfs() -> Result<(), JsValue> {
    POOL.with(|pool| match pool.borrow().as_ref() {
        Some(util) => util
            .pause()
            .map_err(|e| error_object("storage", &format!("releasing OPFS: {e}"))),
        None => Ok(()),
    })
}

/// Installs the `node:fs` file system as SQLite's default. The host must first set
/// `globalThis.__cairndbNodeFs` (see `bindings/js/src/node`).
///
/// # Errors
///
/// `{ code: "storage", message }` if SQLite refuses the registration.
#[wasm_bindgen(js_name = installNodefs)]
pub fn install_nodefs() -> Result<(), JsValue> {
    crate::nodefs::install().map_err(|e| storage_error(&e))
}
