//! The sync host (`cairndb::sync`) on real database files, through the relay's own logic
//! (`cairndb-relay`) over a store in memory: two and three devices create a database, join by
//! pairing, edit, remove a device, leave, reset with the recovery words, and join from a snapshot.
//! Devices restart in the middle of each flow: the database file is closed and opened again,
//! and the host resumes from what it kept in the file and the key store.

#![cfg(not(target_family = "wasm"))]
#![allow(
    clippy::cast_possible_truncation,
    reason = "a handful of devices and steps"
)]

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cairndb::encryption::{Key, KeyStore};
use cairndb::sync::{
    Blob, BlobAnswer, BlobRequest, ChangeKind, ChangeWait, CodeInput, CodeKind, HostUpdate,
    NewSync, Notice, PairingCode, PairingId, PairingUpdate, PendingChange, State, SyncHost,
    SyncMeta, SyncOptions, Transport,
};
use cairndb::{
    Database, Durability, ErrorKind, Location, OpenOptions, Platform, Schema, SystemPlatform, Value,
};
use cairndb_crypto::{OsRandom, PrivateKeys, Seeds};
use cairndb_relay::{
    AccountRecord, BlobInfo, BlobMark, BlobUpload, DatabaseRecord, Deleted, LowCutoff, MemoryStore,
    Output, Relay, RelayStore, Reports, Reserve, SessionRecord, Settings, StoredEntry,
    StoredSnapshot,
};
use cairndb_sync::Compression;
use cairndb_sync::device_list::{DeviceId, DeviceList, Entry, Fingerprint, Hash, Kind, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, Message};
use cairndb_sync::report::ReportHeader;
use cairndb_sync::snapshot::SnapshotHeader;
use serde_json::json;
use std::convert::Infallible;

/// Calls `$call` on device `$at`'s host with its database, and takes the host's updates.
macro_rules! host {
    ($world:expr, $at:expr, |$host:ident, $db:ident| $call:expr) => {{
        let device = &mut $world.devices[$at];
        let $host = device.host.as_mut().unwrap();
        let $db = device.db.as_mut().unwrap();
        let result = $call;
        device.updates.extend($host.take_updates());
        result
    }};
}

mod account_limit;
mod admission;
mod after_theft;
mod attachment_options;
mod attachments;
mod beyond_limits;
mod compression;
mod copied_files;
mod copied_machines;
mod copies;
mod crash;
mod damaged_content;
mod deleting;
mod download_order;
mod downloading;
mod flows;
mod leaving_with_files;
mod lost_answers;
mod memory;
mod old_images;
mod own_batch_cutoff;
mod random_copies;
mod random_cutoffs;
mod random_devices;
mod random_downloads;
mod random_machine_copies;
mod random_recoveries;
mod random_thieves;
mod recovery;
mod relay_restored;
mod removals;
mod removed_fields;
mod removed_work;
mod sizes;
mod snapshot_waits;
mod start_over;
mod start_over_choices;
mod start_over_interrupted;
mod support;
mod traffic;
mod unreadable_batches;
mod upload_limits;
mod void_epochs;
mod world;

use support::*;
use traffic::*;
use world::*;
