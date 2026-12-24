//! The device list of a synced database (`spec/sync.md` section 6): a set of signed entries
//! that says which devices may write and which key epoch is current. Its state is a function of
//! the set, so devices that hold the same entries agree, whatever order they arrived in.
//!
//! - `entry`: the entries, their encoding, signed message, hash and device ids (6.1).
//! - `checks`: the checks of a received entry that need keys, shared by a device and the relay.
//! - `list`: a device's copy, taking entries in with the checks of 6.2.
//! - `graph`: authorisation (6.3) and the state of a set (6.4, 6.5), over the facts of entries.
//! - `state`: the state as the rest of sync and the app read it.

mod checks;
mod entry;
#[cfg(test)]
mod exhaustive;
mod graph;
mod list;
#[cfg(test)]
mod properties;
#[cfg(test)]
mod reference;
// Times the rules on long lists; it reads the clock, so not in WebAssembly.
#[cfg(all(test, not(target_family = "wasm")))]
mod scale;
mod state;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod vectors;

pub use entry::{
    Body, DeviceId, Entry, EpochStart, Fingerprint, Hash, KeyBytes, Kind, LastBatch,
    MAX_ENTRY_BYTES, MAX_FIRST_DEVICE_IDS, SyncId, device_id,
};
pub use list::{
    DeviceList, MAX_ASIDE_BYTES, MAX_ASIDE_ENTRIES, MAX_ASIDE_EXCHANGES, MAX_REFUSED_ENTRIES,
    Receipt, Waiting,
};
pub use state::{Cutoff, Epoch, State};
