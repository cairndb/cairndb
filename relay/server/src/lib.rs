//! CairnDB's relay (`spec/sync.md` sections 4 to 14), as a state machine with no input or
//! output of its own: the server that moves the bytes tells [`Relay`] of each connection,
//! message and tick of time, and carries out the [`Output`]s it returns. The relay sees only
//! the device list, the clear headers and sealed bytes, never a key.
//!
//! - `relay`: [`Relay`], connections (12.2), each request run in one transaction of the store,
//!   `heads` pushes at most once a second, `goodbye` and closing.
//! - `login`: challenges, logins of devices and of the identity (7.1), `findDatabases`.
//! - `database`: creating a database (7.2), the device list's entries and grants with the
//!   checks of 6.2 and 6.7 (devices removed since, removals made on an older list, the entry limits),
//!   `fetchEntries` and `fetchGrants`.
//! - `batches`: `putBatches` with the results of 10.2, `fetchBatches`, `heads`.
//! - `reports`, `snapshots`: `putReport` and `fetchReports` (8.1), `putSnapshot` and
//!   `fetchSnapshot` (8.4).
//! - `blobs`: blob uploads, downloads and `DELETE` (4.1).
//! - `objects`: attachment content moved to an object storage of the operator's, and the deletion
//!   of its objects (10.1).
//! - `mailbox`: the pairing mailbox (9.4).
//! - `deletion`: the deletion pass: covered batches, old snapshots, removed devices' batches
//!   above their cut-offs, and unfinished blobs (6.7, 8.4, 10.3).
//! - `quota`: the room a database has under its quota and its account's limit, what makes more
//!   when it is used up, and the reserve beyond it (10.3, 10.4).
//! - `accounts`: how much an app's account stores, its limit, and its deletion (10.4).
//! - `limits`: rate limits per address and per device (14).
//! - `access`: the app's access hook and admission policy, open by default; `admission`:
//!   admission by a token the app's server signs (10.3).
//! - `settings`: the operator's settings; `operator`: those and the operator's other choices, read
//!   from variables; `keys` and `origin`: how keys and web origins are written.
//! - `web`: how HTTP requests are read, and the status of each error (4.1, 10.4).
//! - `sleep`: a connection's state as bytes, for a host that drops the relay's memory while its
//!   sockets stay open.
//! - `transaction`: the relay's transactions of the store.
//! - `store` and `memory`: [`RelayStore`], what the relay keeps (10.1), and [`MemoryStore`].

mod access;
mod accounts;
mod admission;
mod batches;
mod blobs;
mod database;
mod deletion;
mod keys;
mod limits;
mod login;
mod mailbox;
mod memory;
mod objects;
mod operator;
mod origin;
mod quota;
mod relay;
mod reports;
mod settings;
mod sleep;
mod snapshots;
mod store;
mod transaction;
pub mod web;

pub use access::{Access, AdmissionRequest, Admit, Closed, Open};
pub use accounts::{Account, MAX_ACCOUNT_BYTES};
pub use admission::{
    ADMISSION_TOKEN_LONGEST_LIFE, ADMISSION_TOKEN_VERSION, MAX_ADMISSION_SUBJECT, TokenAdmission,
    admission_token,
};
pub use blobs::{BlobBytes, BlobUpload, Deleted, MAX_BLOB_READ};
pub use keys::{AccountKeys, hexadecimal_key, parse_keys};
pub use limits::address_key;
pub use memory::MemoryStore;
pub use objects::BlobMove;
pub use operator::{Admission, Operator, number};
pub use origin::normalize as normalize_origin;
pub use relay::{ConnectionId, Output, Relay};
pub use settings::{InvalidSetting, Settings};
pub use store::{
    AccountRecord, BlobInfo, BlobMark, DatabaseRecord, LowCutoff, RelayStore, Reports, Reserve,
    SessionRecord, StoredEntry, StoredSnapshot, Writes,
};
