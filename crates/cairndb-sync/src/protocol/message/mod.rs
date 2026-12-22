//! The protocol's messages (`spec/sync.md` section 5): every type of 5.2, written and read in
//! sync's deterministic CBOR.
//!
//! A message is the array `[type, requestId, field, …]`, with a fixed number of fields of fixed
//! kinds for each type. [`Message::decode`] refuses anything else with `malformed`, and a message
//! over a limit of section 14 with `tooLarge`, checking the whole message's size before it reads
//! a byte of it; `read` holds the reader.

mod read;
#[cfg(test)]
mod vectors;

pub use read::{
    MAX_APPEND_ENTRIES, MAX_APPEND_GRANTS, MAX_FETCH_BYTES, MAX_FETCH_HASHES, MAX_GRANT_HASHES,
    MAX_LOGIN_SYNC_IDS, MAX_MAILBOX_BYTES, MAX_PUT_BATCHES,
};

use std::collections::BTreeMap;

use crate::cbor::Item;
use crate::device_list::{DeviceId, Fingerprint, Hash, SyncId};

/// The largest message: 6 MiB (`spec/sync.md` section 14).
pub const MAX_MESSAGE_BYTES: usize = 6 << 20;

/// One message: its request id and what it says. Requests carry an id from 1 to 2³² − 1;
/// replies carry their request's id; pushes from the relay (`challenge` on opening, `heads`,
/// `goodbye`) carry 0, and so may an `error` the relay sends before it closes a connection
/// whose message it could not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The request id.
    pub request_id: u32,
    /// The message's type and fields.
    pub body: Body,
}

/// A message's type and fields (`spec/sync.md` section 5.2), named as the spec names them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Body {
    /// 1, from the relay: a fresh nonce to log in with.
    Challenge {
        /// The protocol version, 1.
        version: u64,
        /// The nonce, valid for 60 seconds and one login.
        nonce: [u8; 32],
    },
    /// 2: asks for a `challenge`.
    GetChallenge,
    /// 3: logs in to the databases `sync_ids` (section 7.1).
    Login {
        /// A fresh random nonce of the device's.
        client_nonce: [u8; 32],
        /// The fingerprint of the signer: the device's, or the identity's.
        signer: Fingerprint,
        /// The databases to open, sorted.
        sync_ids: Vec<SyncId>,
        /// The suite of the signature.
        suite: u64,
        /// The hybrid signature over the login message.
        signature: Vec<u8>,
    },
    /// 4, from the relay: the session's token and the result for each database.
    LoginResult {
        /// The session token.
        token: [u8; 32],
        /// When the token expires (milliseconds since 1970).
        expires: u64,
        /// An error code per sync id; 0 when it opened.
        results: BTreeMap<SyncId, u64>,
    },
    /// 5: asks for the databases whose `create` names the identity.
    FindDatabases,
    /// 6, from the relay: the databases found.
    Databases {
        /// Their sync ids.
        sync_ids: Vec<SyncId>,
    },
    /// 10: creates a database (section 7.2).
    CreateDatabase {
        /// The new database's sync id.
        sync_id: SyncId,
        /// Its `create` entry.
        entry: Vec<u8>,
        /// The grants made with it.
        grants: Vec<Vec<u8>>,
        /// The app's admission value for the relay's policy.
        admission: Option<Vec<u8>>,
    },
    /// 11: device list entries and grants for the relay to store.
    AppendEntries {
        /// The database.
        sync_id: SyncId,
        /// The entries, parents first.
        entries: Vec<Vec<u8>>,
        /// The grants.
        grants: Vec<Vec<u8>>,
    },
    /// 12, from the relay: the result of each item of `appendEntries` or `putBatches`.
    Results {
        /// One result per item, in order.
        results: Vec<Outcome>,
    },
    /// 13: asks for the entries the device lacks.
    FetchEntries {
        /// The database.
        sync_id: SyncId,
        /// The heads of the device's list.
        heads: Vec<Hash>,
        /// Entries asked for by hash.
        want: Vec<Hash>,
    },
    /// 14, from the relay: entries, parents first.
    Entries {
        /// The database.
        sync_id: SyncId,
        /// The entries.
        entries: Vec<Vec<u8>>,
        /// Whether any were left out.
        more: bool,
    },
    /// 15: asks for the grants to the session's signer.
    FetchGrants {
        /// The database.
        sync_id: SyncId,
        /// The SHA-256 of the grants the device has.
        have: Vec<Hash>,
    },
    /// 16, from the relay: grants.
    Grants {
        /// The database.
        sync_id: SyncId,
        /// The grants.
        grants: Vec<Vec<u8>>,
        /// Whether any were left out.
        more: bool,
    },
    /// 20: sealed batches for the relay to store.
    PutBatches {
        /// The database.
        sync_id: SyncId,
        /// The sealed batches, each device id in increasing number.
        batches: Vec<Vec<u8>>,
    },
    /// 22: asks for the batches above the device's fetched vector.
    FetchBatches {
        /// The database.
        sync_id: SyncId,
        /// The fetched vector.
        since: BTreeMap<DeviceId, u64>,
        /// The most bytes of batches to return (at most 4 MiB).
        max_bytes: u64,
    },
    /// 23, from the relay: sealed batches.
    Batches {
        /// The database.
        sync_id: SyncId,
        /// The batches, the lowest number first for each device id.
        batches: Vec<Vec<u8>>,
        /// Whether any were left out.
        more: bool,
    },
    /// 24: asks for the heads of databases.
    GetHeads {
        /// The databases.
        sync_ids: Vec<SyncId>,
    },
    /// 25, from the relay, as a reply or a push: what it holds of each database.
    Heads {
        /// One item per database.
        databases: Vec<DatabaseHeads>,
    },
    /// 30: the device's sealed report.
    PutReport {
        /// The database.
        sync_id: SyncId,
        /// The sealed report.
        report: Vec<u8>,
    },
    /// 31: asks for the reports.
    FetchReports {
        /// The database.
        sync_id: SyncId,
    },
    /// 32, from the relay: the latest report of each device.
    Reports {
        /// The database.
        sync_id: SyncId,
        /// The sealed reports.
        reports: Vec<Vec<u8>>,
    },
    /// 40: a snapshot header to make current.
    PutSnapshot {
        /// The database.
        sync_id: SyncId,
        /// The signed header.
        header: Vec<u8>,
    },
    /// 41: asks for the current snapshot header.
    FetchSnapshot {
        /// The database.
        sync_id: SyncId,
    },
    /// 42, from the relay: the current snapshot header, if any.
    Snapshot {
        /// The database.
        sync_id: SyncId,
        /// The header.
        header: Option<Vec<u8>>,
    },
    /// 50: puts a pairing message in a mailbox slot.
    MailboxPut {
        /// The mailbox id.
        mailbox: [u8; 16],
        /// The slot, 1 to 4.
        slot: u64,
        /// The body.
        body: Vec<u8>,
    },
    /// 51: reads a mailbox slot.
    MailboxGet {
        /// The mailbox id.
        mailbox: [u8; 16],
        /// The slot.
        slot: u64,
    },
    /// 52, from the relay: a mailbox slot's body, if any.
    MailboxBody {
        /// The body.
        body: Option<Vec<u8>>,
    },
    /// 60, either way: are you there?
    Ping,
    /// 61, either way: the reply to `ping`.
    Pong,
    /// 70, from the relay, which then closes the connection.
    Goodbye {
        /// Why: an error code.
        code: u64,
        /// The least time to wait before connecting again, in milliseconds.
        retry_after: u64,
    },
    /// 98, from the relay: done.
    Ok,
    /// 99, from the relay: the request failed.
    Error {
        /// The error code.
        code: u64,
        /// The value the code carries.
        value: Value,
    },
}

/// The `value` of an `error` message or a `results` item: what the code's row in section 13
/// says it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// `null`.
    Null,
    /// An unsigned integer.
    Uint(u64),
    /// A byte string.
    Bytes(Vec<u8>),
}

/// One item of `results`: code 0 (stored, with value 0 if new and 1 if held already) or an
/// error code of section 13, with its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The code.
    pub code: u64,
    /// Its value.
    pub value: Value,
}

/// What the relay holds of one database, in `heads`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseHeads {
    /// The database.
    pub sync_id: SyncId,
    /// The highest batch number stored or deleted per device id.
    pub batch_heads: BTreeMap<DeviceId, u64>,
    /// The heads of the device list.
    pub entry_heads: Vec<Hash>,
    /// A counter that grows when a report is stored.
    pub reports: u64,
    /// The current snapshot's id, if any.
    pub snapshot: Option<[u8; 16]>,
}

impl Message {
    /// A message.
    #[must_use]
    pub fn new(request_id: u32, body: Body) -> Self {
        Self { request_id, body }
    }

    /// The message's encoding in sync's deterministic CBOR.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut items = vec![
            Item::Unsigned(self.body.type_number()),
            Item::Unsigned(u64::from(self.request_id)),
        ];
        items.extend(self.body.fields());
        Item::Array(items).encode()
    }
}

impl Body {
    /// The message type's number (section 5.2).
    #[must_use]
    pub fn type_number(&self) -> u64 {
        match self {
            Self::Challenge { .. } => 1,
            Self::GetChallenge => 2,
            Self::Login { .. } => 3,
            Self::LoginResult { .. } => 4,
            Self::FindDatabases => 5,
            Self::Databases { .. } => 6,
            Self::CreateDatabase { .. } => 10,
            Self::AppendEntries { .. } => 11,
            Self::Results { .. } => 12,
            Self::FetchEntries { .. } => 13,
            Self::Entries { .. } => 14,
            Self::FetchGrants { .. } => 15,
            Self::Grants { .. } => 16,
            Self::PutBatches { .. } => 20,
            Self::FetchBatches { .. } => 22,
            Self::Batches { .. } => 23,
            Self::GetHeads { .. } => 24,
            Self::Heads { .. } => 25,
            Self::PutReport { .. } => 30,
            Self::FetchReports { .. } => 31,
            Self::Reports { .. } => 32,
            Self::PutSnapshot { .. } => 40,
            Self::FetchSnapshot { .. } => 41,
            Self::Snapshot { .. } => 42,
            Self::MailboxPut { .. } => 50,
            Self::MailboxGet { .. } => 51,
            Self::MailboxBody { .. } => 52,
            Self::Ping => 60,
            Self::Pong => 61,
            Self::Goodbye { .. } => 70,
            Self::Ok => 98,
            Self::Error { .. } => 99,
        }
    }

    /// The fields after the request id, in their order.
    #[allow(clippy::too_many_lines)] // one arm per message type of 5.2
    fn fields(&self) -> Vec<Item> {
        match self {
            Self::GetChallenge | Self::FindDatabases | Self::Ping | Self::Pong | Self::Ok => {
                Vec::new()
            }
            Self::Challenge { version, nonce } => vec![uint(*version), bytes(nonce)],
            Self::Login {
                client_nonce,
                signer,
                sync_ids,
                suite,
                signature,
            } => vec![
                bytes(client_nonce),
                bytes(signer),
                list(sync_ids),
                uint(*suite),
                bytes(signature),
            ],
            Self::LoginResult {
                token,
                expires,
                results,
            } => vec![
                bytes(token),
                uint(*expires),
                Item::Map(
                    results
                        .iter()
                        .map(|(id, code)| (bytes(id), uint(*code)))
                        .collect(),
                ),
            ],
            Self::Databases { sync_ids } | Self::GetHeads { sync_ids } => vec![list(sync_ids)],
            Self::CreateDatabase {
                sync_id,
                entry,
                grants,
                admission,
            } => vec![
                bytes(sync_id),
                bytes(entry),
                list(grants),
                admission.as_ref().map_or(Item::Null, |a| bytes(a)),
            ],
            Self::AppendEntries {
                sync_id,
                entries,
                grants,
            } => vec![bytes(sync_id), list(entries), list(grants)],
            Self::Results { results } => vec![Item::Array(
                results
                    .iter()
                    .map(|outcome| Item::Array(vec![uint(outcome.code), outcome.value.to_item()]))
                    .collect(),
            )],
            Self::FetchEntries {
                sync_id,
                heads,
                want,
            } => vec![bytes(sync_id), list(heads), list(want)],
            Self::Entries {
                sync_id,
                entries: objects,
                more,
            }
            | Self::Grants {
                sync_id,
                grants: objects,
                more,
            }
            | Self::Batches {
                sync_id,
                batches: objects,
                more,
            } => vec![bytes(sync_id), list(objects), Item::Bool(*more)],
            Self::FetchGrants { sync_id, have } => vec![bytes(sync_id), list(have)],
            Self::PutBatches {
                sync_id,
                batches: objects,
            }
            | Self::Reports {
                sync_id,
                reports: objects,
            } => vec![bytes(sync_id), list(objects)],
            Self::FetchBatches {
                sync_id,
                since,
                max_bytes,
            } => vec![bytes(sync_id), vector(since), uint(*max_bytes)],
            Self::Heads { databases } => vec![Item::Array(
                databases.iter().map(DatabaseHeads::to_item).collect(),
            )],
            Self::PutReport {
                sync_id,
                report: object,
            }
            | Self::PutSnapshot {
                sync_id,
                header: object,
            } => vec![bytes(sync_id), bytes(object)],
            Self::FetchReports { sync_id } | Self::FetchSnapshot { sync_id } => {
                vec![bytes(sync_id)]
            }
            Self::Snapshot { sync_id, header } => vec![
                bytes(sync_id),
                header.as_ref().map_or(Item::Null, |h| bytes(h)),
            ],
            Self::MailboxPut {
                mailbox,
                slot,
                body,
            } => vec![bytes(mailbox), uint(*slot), bytes(body)],
            Self::MailboxGet { mailbox, slot } => vec![bytes(mailbox), uint(*slot)],
            Self::MailboxBody { body } => {
                vec![body.as_ref().map_or(Item::Null, |b| bytes(b))]
            }
            Self::Goodbye { code, retry_after } => vec![uint(*code), uint(*retry_after)],
            Self::Error { code, value } => vec![uint(*code), value.to_item()],
        }
    }
}

impl Value {
    fn to_item(&self) -> Item {
        match self {
            Self::Null => Item::Null,
            Self::Uint(n) => Item::Unsigned(*n),
            Self::Bytes(b) => bytes(b),
        }
    }
}

impl DatabaseHeads {
    fn to_item(&self) -> Item {
        Item::Array(vec![
            bytes(&self.sync_id),
            vector(&self.batch_heads),
            list(&self.entry_heads),
            uint(self.reports),
            self.snapshot.as_ref().map_or(Item::Null, |id| bytes(id)),
        ])
    }
}

fn uint(n: u64) -> Item {
    Item::Unsigned(n)
}

fn bytes(b: &[u8]) -> Item {
    Item::Bytes(b.to_vec())
}

fn list<T: AsRef<[u8]>>(items: &[T]) -> Item {
    Item::Array(items.iter().map(|item| bytes(item.as_ref())).collect())
}

/// A map from device id to number: a batch vector, or batch heads.
fn vector(map: &BTreeMap<DeviceId, u64>) -> Item {
    Item::Map(
        map.iter()
            .map(|(id, number)| (bytes(id), uint(*number)))
            .collect(),
    )
}
