//! Reading a message (`spec/sync.md` sections 2, 5.1 and 14): the whole message's size first,
//! then its CBOR, its type, field count and field kinds, then the limits on what it carries.

use std::collections::BTreeMap;

use super::{Body, DatabaseHeads, MAX_MESSAGE_BYTES, Message, Outcome, Value};
use crate::batch::MAX_SEALED_BATCH_BYTES;
use crate::cbor::Item;
use crate::device_list::MAX_ENTRY_BYTES;
use crate::error::Error;
use crate::protocol::codes::{ErrorCode, ValueKind};
use crate::report::MAX_REPORT_BYTES;

/// The most sync ids in one `login`: 256, for the identity (section 14).
pub const MAX_LOGIN_SYNC_IDS: usize = 256;
/// The most entries in one `appendEntries` (section 14).
pub const MAX_APPEND_ENTRIES: usize = 64;
/// The most grants in one `appendEntries` or `createDatabase` (section 14).
pub const MAX_APPEND_GRANTS: usize = 256;
/// The most heads, and the most hashes in `want`, in one `fetchEntries` (section 14).
pub const MAX_FETCH_HASHES: usize = 64;
/// The most batches in one `putBatches` (section 14).
pub const MAX_PUT_BATCHES: usize = 256;
/// The largest `maxBytes` of `fetchBatches`: 4 MiB (section 14).
pub const MAX_FETCH_BYTES: u64 = 4 << 20;
/// The largest mailbox body: 16 KiB (section 14).
pub const MAX_MAILBOX_BYTES: usize = 16 << 10;

impl Message {
    /// Reads a message, refusing any other form.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] when the message is over 6 MiB (checked before it is read) or
    /// carries more, or larger, items than section 14 allows; [`Error::Malformed`] when it is
    /// not one item of sync's deterministic CBOR, its type is unknown, it has another number of
    /// fields than its type, a field is of the wrong kind or length, a list the spec calls
    /// sorted is not, its request id is 0 where a request id is needed or above 2³² − 1, or an
    /// error's value is not of the kind its code carries.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(Error::TooLarge);
        }
        let Ok(Item::Array(items)) = Item::decode(bytes) else {
            return Err(Error::Malformed);
        };
        let mut items = items.into_iter();
        let type_number = uint(items.next())?;
        let request_id = u32::try_from(uint(items.next())?).map_err(|_| Error::Malformed)?;
        let fields: Vec<Item> = items.collect();
        let body = body(type_number, fields)?;
        // Requests and their replies carry an id from 1; only pushes, and an error the relay
        // sends about a message it could not read, carry 0.
        let may_be_zero = matches!(
            body,
            Body::Challenge { .. } | Body::Heads { .. } | Body::Goodbye { .. } | Body::Error { .. }
        );
        if request_id == 0 && !may_be_zero {
            return Err(Error::Malformed);
        }
        check_limits(&body)?;
        Ok(Self { request_id, body })
    }
}

/// Reads the fields of a message of type `type_number`.
#[allow(clippy::too_many_lines)] // one arm per message type of 5.2
fn body(type_number: u64, fields: Vec<Item>) -> Result<Body, Error> {
    let count = match type_number {
        2 | 5 | 60 | 61 | 98 => 0,
        6 | 12 | 24 | 25 | 31 | 41 | 52 => 1,
        1 | 15 | 20 | 30 | 32 | 40 | 42 | 51 | 70 | 99 => 2,
        4 | 11 | 13 | 14 | 16 | 22 | 23 | 50 => 3,
        10 => 4,
        3 => 5,
        _ => return Err(Error::Malformed),
    };
    if fields.len() != count {
        return Err(Error::Malformed);
    }
    let mut f = fields.into_iter();
    let mut next = move || f.next();
    Ok(match type_number {
        1 => Body::Challenge {
            version: uint(next())?,
            nonce: fixed(next())?,
        },
        2 => Body::GetChallenge,
        3 => {
            let client_nonce = fixed(next())?;
            let signer = fixed(next())?;
            let sync_ids: Vec<[u8; 16]> = fixed_list(next())?;
            if !sync_ids.is_sorted_by(|a, b| a < b) {
                return Err(Error::Malformed);
            }
            Body::Login {
                client_nonce,
                signer,
                sync_ids,
                suite: uint(next())?,
                signature: bytes(next())?,
            }
        }
        4 => Body::LoginResult {
            token: fixed(next())?,
            expires: uint(next())?,
            results: vector(next())?,
        },
        5 => Body::FindDatabases,
        6 => Body::Databases {
            sync_ids: fixed_list(next())?,
        },
        10 => Body::CreateDatabase {
            sync_id: fixed(next())?,
            entry: bytes(next())?,
            grants: bytes_list(next())?,
            admission: nullable(next(), bytes)?,
        },
        11 => Body::AppendEntries {
            sync_id: fixed(next())?,
            entries: bytes_list(next())?,
            grants: bytes_list(next())?,
        },
        12 => Body::Results {
            results: array(next())?
                .into_iter()
                .map(outcome)
                .collect::<Result<_, _>>()?,
        },
        13 => Body::FetchEntries {
            sync_id: fixed(next())?,
            heads: fixed_list(next())?,
            want: fixed_list(next())?,
        },
        14 => Body::Entries {
            sync_id: fixed(next())?,
            entries: bytes_list(next())?,
            more: boolean(next())?,
        },
        15 => Body::FetchGrants {
            sync_id: fixed(next())?,
            have: fixed_list(next())?,
        },
        16 => Body::Grants {
            sync_id: fixed(next())?,
            grants: bytes_list(next())?,
            more: boolean(next())?,
        },
        20 => Body::PutBatches {
            sync_id: fixed(next())?,
            batches: bytes_list(next())?,
        },
        22 => Body::FetchBatches {
            sync_id: fixed(next())?,
            since: vector(next())?,
            max_bytes: uint(next())?,
        },
        23 => Body::Batches {
            sync_id: fixed(next())?,
            batches: bytes_list(next())?,
            more: boolean(next())?,
        },
        24 => Body::GetHeads {
            sync_ids: fixed_list(next())?,
        },
        25 => Body::Heads {
            databases: array(next())?
                .into_iter()
                .map(database_heads)
                .collect::<Result<_, _>>()?,
        },
        30 => Body::PutReport {
            sync_id: fixed(next())?,
            report: bytes(next())?,
        },
        31 => Body::FetchReports {
            sync_id: fixed(next())?,
        },
        32 => Body::Reports {
            sync_id: fixed(next())?,
            reports: bytes_list(next())?,
        },
        40 => Body::PutSnapshot {
            sync_id: fixed(next())?,
            header: bytes(next())?,
        },
        41 => Body::FetchSnapshot {
            sync_id: fixed(next())?,
        },
        42 => Body::Snapshot {
            sync_id: fixed(next())?,
            header: nullable(next(), bytes)?,
        },
        50 => Body::MailboxPut {
            mailbox: fixed(next())?,
            slot: uint(next())?,
            body: bytes(next())?,
        },
        51 => Body::MailboxGet {
            mailbox: fixed(next())?,
            slot: uint(next())?,
        },
        52 => Body::MailboxBody {
            body: nullable(next(), bytes)?,
        },
        60 => Body::Ping,
        61 => Body::Pong,
        70 => Body::Goodbye {
            code: uint(next())?,
            retry_after: uint(next())?,
        },
        98 => Body::Ok,
        99 => {
            let code = uint(next())?;
            Body::Error {
                code,
                value: value(code, next())?,
            }
        }
        _ => unreachable!("every type with a field count is read"),
    })
}

/// Refuses a message that carries more, or larger, items than section 14 allows.
fn check_limits(body: &Body) -> Result<(), Error> {
    let too_many = |items: usize, most: usize| items > most;
    let too_large = |objects: &[Vec<u8>], most: usize| objects.iter().any(|o| o.len() > most);
    let over = match body {
        Body::Login { sync_ids, .. } => too_many(sync_ids.len(), MAX_LOGIN_SYNC_IDS),
        Body::CreateDatabase { entry, grants, .. } => {
            entry.len() > MAX_ENTRY_BYTES || too_many(grants.len(), MAX_APPEND_GRANTS)
        }
        Body::AppendEntries {
            entries, grants, ..
        } => {
            too_many(entries.len(), MAX_APPEND_ENTRIES)
                || too_large(entries, MAX_ENTRY_BYTES)
                || too_many(grants.len(), MAX_APPEND_GRANTS)
        }
        Body::FetchEntries { heads, want, .. } => {
            too_many(heads.len(), MAX_FETCH_HASHES) || too_many(want.len(), MAX_FETCH_HASHES)
        }
        Body::Entries { entries, .. } => too_large(entries, MAX_ENTRY_BYTES),
        Body::PutBatches { batches, .. } => {
            too_many(batches.len(), MAX_PUT_BATCHES) || too_large(batches, MAX_SEALED_BATCH_BYTES)
        }
        Body::Batches { batches, .. } => too_large(batches, MAX_SEALED_BATCH_BYTES),
        Body::FetchBatches { max_bytes, .. } => *max_bytes > MAX_FETCH_BYTES,
        Body::PutReport { report, .. } => report.len() > MAX_REPORT_BYTES,
        Body::Reports { reports, .. } => too_large(reports, MAX_REPORT_BYTES),
        Body::MailboxPut { body, .. } | Body::MailboxBody { body: Some(body) } => {
            body.len() > MAX_MAILBOX_BYTES
        }
        _ => false,
    };
    if over { Err(Error::TooLarge) } else { Ok(()) }
}

/// An item of `results`: `[code, value]`.
fn outcome(item: Item) -> Result<Outcome, Error> {
    let mut pair = array(Some(item))?.into_iter();
    let (Some(code), Some(value_item), None) = (pair.next(), pair.next(), pair.next()) else {
        return Err(Error::Malformed);
    };
    let code = uint(Some(code))?;
    let value = if code == 0 {
        Value::Uint(uint(Some(value_item))?)
    } else {
        value(code, Some(value_item))?
    };
    Ok(Outcome { code, value })
}

/// The value of an error code: of the kind its row in section 13 gives, or, for a code this
/// version does not know, any of the three kinds.
fn value(code: u64, item: Option<Item>) -> Result<Value, Error> {
    let item = item.ok_or(Error::Malformed)?;
    let kind = ErrorCode::from_code(code).map(ErrorCode::value_kind);
    match (kind, item) {
        (Some(ValueKind::Null | ValueKind::Bytes16OrNull) | None, Item::Null) => Ok(Value::Null),
        (Some(ValueKind::Uint) | None, Item::Unsigned(n)) => Ok(Value::Uint(n)),
        (None, Item::Bytes(b)) => Ok(Value::Bytes(b)),
        (Some(ValueKind::Bytes32), Item::Bytes(b)) if b.len() == 32 => Ok(Value::Bytes(b)),
        (Some(ValueKind::Bytes16OrNull), Item::Bytes(b)) if b.len() == 16 => Ok(Value::Bytes(b)),
        _ => Err(Error::Malformed),
    }
}

/// One database in `heads`: `[syncId, batchHeads, entryHeads, reports, snapshot]`.
fn database_heads(item: Item) -> Result<DatabaseHeads, Error> {
    let items = array(Some(item))?;
    if items.len() != 5 {
        return Err(Error::Malformed);
    }
    let mut f = items.into_iter();
    Ok(DatabaseHeads {
        sync_id: fixed(f.next())?,
        batch_heads: vector(f.next())?,
        entry_heads: fixed_list(f.next())?,
        reports: uint(f.next())?,
        snapshot: nullable(f.next(), fixed)?,
    })
}

#[allow(clippy::needless_pass_by_value)] // read like the other fields, from `next()`
fn uint(item: Option<Item>) -> Result<u64, Error> {
    match item {
        Some(Item::Unsigned(n)) => Ok(n),
        _ => Err(Error::Malformed),
    }
}

#[allow(clippy::needless_pass_by_value)] // read like the other fields, from `next()`
fn boolean(item: Option<Item>) -> Result<bool, Error> {
    match item {
        Some(Item::Bool(b)) => Ok(b),
        _ => Err(Error::Malformed),
    }
}

fn bytes(item: Option<Item>) -> Result<Vec<u8>, Error> {
    match item {
        Some(Item::Bytes(b)) => Ok(b),
        _ => Err(Error::Malformed),
    }
}

/// A byte string of exactly `N` bytes.
fn fixed<const N: usize>(item: Option<Item>) -> Result<[u8; N], Error> {
    bytes(item)?.try_into().map_err(|_| Error::Malformed)
}

fn array(item: Option<Item>) -> Result<Vec<Item>, Error> {
    match item {
        Some(Item::Array(items)) => Ok(items),
        _ => Err(Error::Malformed),
    }
}

fn bytes_list(item: Option<Item>) -> Result<Vec<Vec<u8>>, Error> {
    array(item)?.into_iter().map(|i| bytes(Some(i))).collect()
}

fn fixed_list<const N: usize>(item: Option<Item>) -> Result<Vec<[u8; N]>, Error> {
    array(item)?.into_iter().map(|i| fixed(Some(i))).collect()
}

/// A map from 16-byte ids to unsigned integers (keys in order, as the reader checked).
fn vector(item: Option<Item>) -> Result<BTreeMap<[u8; 16], u64>, Error> {
    let Some(Item::Map(pairs)) = item else {
        return Err(Error::Malformed);
    };
    pairs
        .into_iter()
        .map(|(key, value)| Ok((fixed(Some(key))?, uint(Some(value))?)))
        .collect()
}

fn nullable<T>(
    item: Option<Item>,
    read: impl FnOnce(Option<Item>) -> Result<T, Error>,
) -> Result<Option<T>, Error> {
    match item {
        Some(Item::Null) => Ok(None),
        other => read(other).map(Some),
    }
}
