//! The wasm build of CairnDB for the npm package `cairndb`: the core and SQLite in one wasm
//! file, with a bridge to JavaScript made with `wasm-bindgen`.
//!
//! The same file runs in a browser's dedicated Worker, where databases are stored in OPFS
//! through a pool of sync access handles ([`install_opfs`]), and in Node, where they are stored
//! as files through `node:fs` ([`install_nodefs`]). The JavaScript package (`bindings/js`) wraps
//! this API; apps never call it directly.
//!
//! Values cross into JavaScript in their exact form: 64-bit integers and dates as `bigint`,
//! scaled counters as decimal strings, bytes as `Uint8Array` (the `convert` module).
//!
//! Panics: the wasm build aborts on a panic (`panic = "abort"`), so the core's `catch_unwind`,
//! which keeps a panicking live-query callback to its own subscription, does not apply here,
//! and a panic ends the whole wasm instance. The bridge is written so that none can cross into
//! the core: live results go through the core's channel delivery (`subscribe_channel`), not a
//! callback, and the JavaScript functions the core calls (custom merge rules, migration
//! functions, the logger) report a thrown exception as an error value, never as a panic.
//!
//! Built with the cargo feature `encryption`, it also holds encryption at rest (the `encryption`
//! module), sync (`sync`) and attachments (`attachments`): the package's second build, loaded
//! only by apps that import `cairndb/encryption`, `cairndb/sync` or `cairndb/attachments`.
//!
//! On targets other than `wasm32-unknown-unknown` the crate is empty.

#![cfg(all(target_family = "wasm", target_os = "unknown"))]

#[cfg_attr(not(feature = "encryption"), path = "no_attachments.rs")]
mod attachments;
mod callbacks;
mod convert;
mod database;
#[cfg(feature = "encryption")]
mod encryption;
mod errors;
mod events;
mod files;
mod nodefs;
mod ops;
mod platform;
mod raw_entries;
mod storage;
mod stream;
#[cfg(feature = "encryption")]
mod sync;

pub use database::WasmDatabase;
pub use storage::{install_nodefs, install_opfs, opfs_capacity};

use wasm_bindgen::prelude::wasm_bindgen;

/// Whether this build holds encryption at rest: the package's encryption build does, its default
/// build does not.
#[wasm_bindgen(js_name = hasEncryption)]
#[must_use]
pub fn has_encryption() -> bool {
    cfg!(feature = "encryption")
}

/// The version of this crate, shared by every CairnDB crate and package.
#[wasm_bindgen]
#[must_use]
pub fn version() -> String {
    cairndb::VERSION.to_owned()
}
