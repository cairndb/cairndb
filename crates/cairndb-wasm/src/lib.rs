//! The wasm build of CairnDB for the npm package `cairndb`: the core and SQLite in one wasm
//! file, with a bridge to JavaScript made with `wasm-bindgen`.
//!
//! The same file runs in a browser's dedicated Worker, where databases are stored in OPFS
//! through a pool of sync access handles ([`install_opfs`]), and in Node, where they are stored
//! as files through `node:fs` ([`install_nodefs`]). The JavaScript package (`bindings/js`) wraps
//! this API; apps never call it directly.
//!
//! Values cross into JavaScript in their exact form: 64-bit integers and dates as `bigint`,
//! scaled counters as decimal strings, bytes as `Uint8Array` (see [`convert`]).
//!
//! On targets other than `wasm32-unknown-unknown` the crate is empty.

#![cfg(all(target_family = "wasm", target_os = "unknown"))]

pub mod convert;
mod database;
mod nodefs;
mod platform;
mod storage;

pub use database::Db;
pub use storage::{install_nodefs, install_opfs, opfs_capacity};

use wasm_bindgen::prelude::wasm_bindgen;

/// The version of this crate, shared by every CairnDB crate and package.
#[wasm_bindgen]
#[must_use]
pub fn version() -> String {
    cairndb::VERSION.to_owned()
}
