//! Reading a message (`spec/sync.md` sections 2, 5.1 and 14): the whole message's size first,
//! then its CBOR, its type, field count and field kinds, then the limits on what it carries.

use std::collections::BTreeMap;

use super::{Body, DatabaseHeads, MAX_MESSAGE_BYTES, Message, Outcome, Value};
use crate::batch::MAX_SEALED_BATCH_BYTES;
use crate::cbor::Reader;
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
/// The most hashes in `have` of one `fetchGrants`, and the most grants a relay keeps for one
/// recipient in a database (section 14): a device can name every grant to it.
pub const MAX_GRANT_HASHES: usize = 16_384;
/// The most batches in one `putBatches` (section 14).
pub const MAX_PUT_BATCHES: usize = 256;
/// The largest `maxBytes` of `fetchBatches`: 4 MiB (section 14).
pub const MAX_FETCH_BYTES: u64 = 4 << 20;
/// The largest mailbox body: 16 KiB (section 14), as the pairing slots define it.
pub use crate::pairing::MAX_MAILBOX_BYTES;

impl Message {
    /// Reads a message, refusing any other form.
    ///
    /// The message is read field by field into its [`Body`], with no tree of its items in
    /// between, and what the body takes in memory is counted as it is read: a message never
    /// takes more than 4 bytes for each of its own, plus 256 KiB, however its items are made
    /// up. Each piece of memory set aside is counted with what the allocator adds to it: its
    /// size rounded up to 16 bytes, and 16 more.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] when the message is over 6 MiB (checked before it is read), carries
    /// more, or larger, items than section 14 allows, or would take more memory than that;
    /// [`Error::Malformed`] when it is not one item of sync's deterministic CBOR, its type is
    /// unknown, it has another number of fields than its type, a field is of the wrong kind or
    /// length, a list the spec calls sorted is not, its request id is 0 where a request id is
    /// needed or above 2³² − 1, or an error's value is not of the kind its code carries.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(Error::TooLarge);
        }
        let mut f = Fields {
            reader: Reader::new(bytes),
            memory: MEMORY_PER_BYTE
                .saturating_mul(bytes.len())
                .saturating_add(MEMORY_SLACK),
        };
        let items = f.reader.array()?;
        let type_number = f.uint()?;
        let request_id = u32::try_from(f.uint()?).map_err(|_| Error::Malformed)?;
        let body = body(
            type_number,
            items.checked_sub(2).ok_or(Error::Malformed)?,
            &mut f,
        )?;
        f.reader.finish()?;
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

/// The memory a message read may take for each of its bytes, beyond [`MEMORY_SLACK`]: the
/// values of its body, counted as their sizes in memory and the bytes they hold. A message of
/// many tiny items (empty byte strings in a list, say) is refused with `tooLarge` instead of
/// taking many times its size. Real messages take less: at most about 3.4 bytes for each of
/// theirs, for a vector of small numbers.
const MEMORY_PER_BYTE: usize = 4;

/// The memory a message read may take whatever its size: room for the small fixed parts of
/// real replies (a `heads` for 256 databases, the results of 256 batches).
const MEMORY_SLACK: usize = 256 << 10;

/// What the allocator adds to each piece of memory set aside, beyond its size rounded up to
/// [`HEAP_ROUNDING`]: about what common allocators keep beside a small block.
const HEAP_OVERHEAD: usize = 16;

/// What the allocator rounds each piece of memory up to.
const HEAP_ROUNDING: usize = 16;

/// What a piece of `size` bytes set aside takes, with what the allocator adds (none for an
/// empty one, which sets nothing aside).
fn heap_block(size: usize) -> usize {
    if size == 0 {
        0
    } else {
        size.next_multiple_of(HEAP_ROUNDING)
            .saturating_add(HEAP_OVERHEAD)
    }
}

/// What a pair of a vector takes in its tree: 24 bytes, and the nodes' room left empty (a tree
/// built in order takes about 49 bytes a pair).
const VECTOR_PAIR_MEMORY: usize = 64;

/// What the first node of a vector's tree takes: room for 11 pairs, whatever it holds.
const VECTOR_NODE_MEMORY: usize = 280;

/// The fields of a message as they are read, and the memory still allowed for their values.
struct Fields<'a> {
    reader: Reader<'a>,
    memory: usize,
}

/// Reads the `count` fields of a message of type `type_number`.
#[allow(clippy::too_many_lines)] // one arm per message type of 5.2
fn body(type_number: u64, count: usize, f: &mut Fields<'_>) -> Result<Body, Error> {
    let expected = match type_number {
        2 | 5 | 60 | 61 | 98 => 0,
        6 | 12 | 24 | 25 | 31 | 41 | 52 => 1,
        1 | 15 | 20 | 30 | 32 | 40 | 42 | 51 | 70 | 99 => 2,
        4 | 11 | 13 | 14 | 16 | 22 | 23 | 50 => 3,
        10 => 4,
        3 => 5,
        _ => return Err(Error::Malformed),
    };
    if count != expected {
        return Err(Error::Malformed);
    }
    Ok(match type_number {
        1 => Body::Challenge {
            version: f.uint()?,
            nonce: f.fixed()?,
        },
        2 => Body::GetChallenge,
        3 => {
            let client_nonce = f.fixed()?;
            let signer = f.fixed()?;
            let sync_ids: Vec<[u8; 16]> = f.list(Fields::fixed)?;
            if !sync_ids.is_sorted_by(|a, b| a < b) {
                return Err(Error::Malformed);
            }
            Body::Login {
                client_nonce,
                signer,
                sync_ids,
                suite: f.uint()?,
                signature: f.bytes()?,
            }
        }
        4 => Body::LoginResult {
            token: f.fixed()?,
            expires: f.uint()?,
            results: f.vector()?,
        },
        5 => Body::FindDatabases,
        6 => Body::Databases {
            sync_ids: f.list(Fields::fixed)?,
        },
        10 => Body::CreateDatabase {
            sync_id: f.fixed()?,
            entry: f.bytes()?,
            grants: f.list(Fields::bytes)?,
            admission: f.nullable(Fields::bytes)?,
        },
        11 => Body::AppendEntries {
            sync_id: f.fixed()?,
            entries: f.list(Fields::bytes)?,
            grants: f.list(Fields::bytes)?,
        },
        12 => Body::Results {
            results: f.list(Fields::outcome)?,
        },
        13 => Body::FetchEntries {
            sync_id: f.fixed()?,
            heads: f.list(Fields::fixed)?,
            want: f.list(Fields::fixed)?,
        },
        14 => Body::Entries {
            sync_id: f.fixed()?,
            entries: f.list(Fields::bytes)?,
            more: f.boolean()?,
        },
        15 => Body::FetchGrants {
            sync_id: f.fixed()?,
            have: f.list(Fields::fixed)?,
        },
        16 => Body::Grants {
            sync_id: f.fixed()?,
            grants: f.list(Fields::bytes)?,
            more: f.boolean()?,
        },
        20 => Body::PutBatches {
            sync_id: f.fixed()?,
            batches: f.list(Fields::bytes)?,
        },
        22 => Body::FetchBatches {
            sync_id: f.fixed()?,
            since: f.vector()?,
            max_bytes: f.uint()?,
        },
        23 => Body::Batches {
            sync_id: f.fixed()?,
            batches: f.list(Fields::bytes)?,
            more: f.boolean()?,
        },
        24 => Body::GetHeads {
            sync_ids: f.list(Fields::fixed)?,
        },
        25 => Body::Heads {
            databases: f.list(Fields::database_heads)?,
        },
        30 => Body::PutReport {
            sync_id: f.fixed()?,
            report: f.bytes()?,
        },
        31 => Body::FetchReports {
            sync_id: f.fixed()?,
        },
        32 => Body::Reports {
            sync_id: f.fixed()?,
            reports: f.list(Fields::bytes)?,
        },
        40 => Body::PutSnapshot {
            sync_id: f.fixed()?,
            header: f.bytes()?,
        },
        41 => Body::FetchSnapshot {
            sync_id: f.fixed()?,
        },
        42 => Body::Snapshot {
            sync_id: f.fixed()?,
            header: f.nullable(Fields::bytes)?,
        },
        50 => Body::MailboxPut {
            mailbox: f.fixed()?,
            slot: f.uint()?,
            body: f.bytes()?,
        },
        51 => Body::MailboxGet {
            mailbox: f.fixed()?,
            slot: f.uint()?,
        },
        52 => Body::MailboxBody {
            body: f.nullable(Fields::bytes)?,
        },
        60 => Body::Ping,
        61 => Body::Pong,
        70 => Body::Goodbye {
            code: f.uint()?,
            retry_after: f.uint()?,
        },
        98 => Body::Ok,
        99 => {
            let code = f.uint()?;
            Body::Error {
                code,
                value: f.value(code)?,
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
        Body::Login { sync_ids, .. } | Body::GetHeads { sync_ids } => {
            too_many(sync_ids.len(), MAX_LOGIN_SYNC_IDS)
        }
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
        Body::FetchGrants { have, .. } => too_many(have.len(), MAX_GRANT_HASHES),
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

impl Fields<'_> {
    /// Counts `bytes` of memory against what the message may take.
    fn spend(&mut self, bytes: usize) -> Result<(), Error> {
        self.memory = self.memory.checked_sub(bytes).ok_or(Error::TooLarge)?;
        Ok(())
    }

    fn uint(&mut self) -> Result<u64, Error> {
        Ok(self.reader.unsigned()?)
    }

    fn boolean(&mut self) -> Result<bool, Error> {
        Ok(self.reader.boolean()?)
    }

    fn bytes(&mut self) -> Result<Vec<u8>, Error> {
        let bytes = self.reader.bytes()?;
        self.spend(heap_block(bytes.len()))?;
        Ok(bytes.to_vec())
    }

    /// A byte string of exactly `N` bytes.
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.reader
            .bytes()?
            .try_into()
            .map_err(|_| Error::Malformed)
    }

    /// An array whose items `read` reads. The memory of the items themselves is counted
    /// before any is read, so the list is set aside at its exact size.
    fn list<T>(&mut self, read: impl Fn(&mut Self) -> Result<T, Error>) -> Result<Vec<T>, Error> {
        let n = self.reader.array()?;
        self.spend(heap_block(n.saturating_mul(size_of::<T>())))?;
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            items.push(read(self)?);
        }
        Ok(items)
    }

    /// A map from 16-byte ids to unsigned integers, its keys in increasing order with no
    /// repeat (the order of their encodings, as they all have one length).
    fn vector(&mut self) -> Result<BTreeMap<[u8; 16], u64>, Error> {
        let n = self.reader.map()?;
        // A tree of one pair already sets aside a whole node.
        let first_node = if n == 0 {
            0
        } else {
            heap_block(VECTOR_NODE_MEMORY)
        };
        self.spend(
            n.saturating_mul(VECTOR_PAIR_MEMORY)
                .saturating_add(first_node),
        )?;
        let mut vector = BTreeMap::new();
        let mut previous: Option<[u8; 16]> = None;
        for _ in 0..n {
            let key: [u8; 16] = self.fixed()?;
            if previous.is_some_and(|previous| previous >= key) {
                return Err(Error::Malformed);
            }
            previous = Some(key);
            vector.insert(key, self.uint()?);
        }
        Ok(vector)
    }

    fn nullable<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        if self.reader.null() {
            Ok(None)
        } else {
            read(self).map(Some)
        }
    }

    /// An item of `results`: `[code, value]`.
    fn outcome(&mut self) -> Result<Outcome, Error> {
        if self.reader.array()? != 2 {
            return Err(Error::Malformed);
        }
        let code = self.uint()?;
        let value = if code == 0 {
            Value::Uint(self.uint()?)
        } else {
            self.value(code)?
        };
        Ok(Outcome { code, value })
    }

    /// The value of an error code: of the kind its row in section 13 gives, or, for a code
    /// this version does not know, any of the three kinds.
    fn value(&mut self, code: u64) -> Result<Value, Error> {
        let kind = ErrorCode::from_code(code).map(ErrorCode::value_kind);
        if self.reader.null() {
            return match kind {
                Some(ValueKind::Null | ValueKind::Bytes16OrNull) | None => Ok(Value::Null),
                _ => Err(Error::Malformed),
            };
        }
        match (kind, self.reader.peek_major()) {
            (Some(ValueKind::Uint) | None, Some(0)) => Ok(Value::Uint(self.uint()?)),
            (None, Some(2)) => Ok(Value::Bytes(self.bytes()?)),
            (Some(ValueKind::Bytes32), Some(2)) => {
                let bytes: [u8; 32] = self.fixed()?;
                self.spend(heap_block(bytes.len()))?;
                Ok(Value::Bytes(bytes.to_vec()))
            }
            (Some(ValueKind::Bytes16OrNull), Some(2)) => {
                let bytes: [u8; 16] = self.fixed()?;
                self.spend(heap_block(bytes.len()))?;
                Ok(Value::Bytes(bytes.to_vec()))
            }
            _ => Err(Error::Malformed),
        }
    }

    /// One database in `heads`: `[syncId, batchHeads, entryHeads, reports, snapshot]`.
    fn database_heads(&mut self) -> Result<DatabaseHeads, Error> {
        if self.reader.array()? != 5 {
            return Err(Error::Malformed);
        }
        Ok(DatabaseHeads {
            sync_id: self.fixed()?,
            batch_heads: self.vector()?,
            entry_heads: self.list(Fields::fixed)?,
            reports: self.uint()?,
            snapshot: self.nullable(Fields::fixed)?,
        })
    }
}
