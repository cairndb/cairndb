//! `CairnDB`'s relay on Cloudflare: the relay's logic (`cairndb-relay`) with its `SQLite` store
//! (`cairndb-relay-sqlite`) as an object that JavaScript drives, one in each Durable Object. The
//! Worker (`worker/`) moves the bytes, keeps the time, runs each event in a transaction and carries
//! out what comes back. No rule of sync is in it.
//!
//! What comes back of an event is a list of `[connection, bytes]` to send and `[connection, code]`
//! to close. A refused request throws the number of its error (`spec/sync.md` section 13), which
//! [`refusal`] turns into the answer.
//!
//! On targets other than `wasm32-unknown-unknown` the crate is empty.

#![cfg(all(target_family = "wasm", target_os = "unknown"))]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "times, sizes and ids cross as JavaScript numbers, whole and below 2^53"
)]

use std::net::{IpAddr, Ipv4Addr};

use cairndb_crypto::RandomSource;
use cairndb_durable_sqlite::{Connection, SqlStorage};
use cairndb_relay::{
    AccountKeys, Admission, BlobBytes, BlobMove, BlobUpload, Deleted, Operator, Output, Relay,
    address_key, hexadecimal_key, normalize_origin, parse_keys,
};
use cairndb_relay_sqlite::SqliteStore;
use cairndb_sync::protocol::{Body, ErrorCode, Message, Value};
use js_sys::{Array, Uint8Array};
use sha2::{Digest, Sha256};
use wasm_bindgen::prelude::*;

/// How often a connection's silence is checked: each check is an alarm, which is billed.
const SILENCE_CHECK: u64 = 10 * 60_000;
/// The device lists kept in memory: an object has 128 MB for everything.
const DEVICE_LIST_CACHE: usize = 16 << 20;
/// How long an object does nothing before the platform drops its memory.
const QUIET: u64 = 10_000;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = crypto, js_name = getRandomValues, catch)]
    fn get_random_values(bytes: &Uint8Array) -> Result<JsValue, JsValue>;
}

/// The platform's random numbers.
struct PlatformRandom;

impl RandomSource for PlatformRandom {
    type Error = ();

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), ()> {
        let array = Uint8Array::new_with_length(bytes.len() as u32);
        get_random_values(&array).map_err(|_| ())?;
        array.copy_to(bytes);
        Ok(())
    }
}

/// The operator's choices, from the variables of the Worker as JSON.
fn operator(variables: &str) -> Result<Operator, String> {
    let variables: serde_json::Value =
        serde_json::from_str(variables).map_err(|e| format!("the variables: {e}"))?;
    let variable = |name: &str| variables[name].as_str().map(str::to_owned);
    let mut operator = Operator::from_variables(&variable, |name| {
        variable(name)
            .map(|text| parse_keys(name, &text))
            .transpose()
    })?;
    // An open relay counts the databases an address creates in a day, and only in memory, which
    // it loses when it sleeps. So it is for a relay on one's own computer.
    let origin = &operator.settings.origin;
    let host = origin.split_once("://").map_or("", |(_, host)| host);
    let local = ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|local| host == *local || host.starts_with(&format!("{local}:")));
    if matches!(operator.admission, Admission::Open) && !local {
        return Err(
            "CAIRNDB_RELAY_ADMISSION=open: only for trying the relay on your own \
                    computer; use `token`, or `closed` once your databases are created"
                .to_owned(),
        );
    }
    operator.settings.silence_check = SILENCE_CHECK;
    if variable("CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES").is_none() {
        operator.settings.device_list_cache_bytes = DEVICE_LIST_CACHE;
    }
    Ok(operator)
}

/// What goes to the connections, for the Worker.
fn outputs(out: Vec<Output>) -> Array {
    out.into_iter()
        .map(|output| match output {
            Output::Send { to, message } => Array::of2(
                &JsValue::from_f64(to as f64),
                &Uint8Array::from(&message[..]),
            ),
            Output::Close { connection, code } => {
                Array::of2(&JsValue::from_f64(connection as f64), &JsValue::from(code))
            }
        })
        .collect()
}

/// The error a refused request throws.
fn refuse(code: ErrorCode) -> JsValue {
    JsValue::from_f64(code.code() as f64)
}

/// The number of an error that the Worker itself refuses with, by its name in the spec.
#[wasm_bindgen]
#[must_use]
pub fn code(name: &str) -> f64 {
    let code = match name {
        "malformed" => ErrorCode::Malformed,
        "tooLarge" => ErrorCode::TooLarge,
        "rateLimited" => ErrorCode::RateLimited,
        "unauthenticated" => ErrorCode::Unauthenticated,
        _ => ErrorCode::Internal,
    };
    code.code() as f64
}

/// `[HTTP status, body]` for a request refused with the error `code` and its value (4.1).
#[wasm_bindgen]
#[must_use]
pub fn refusal(code: f64, value: Option<f64>) -> Array {
    let status = match ErrorCode::from_code(code as _) {
        Some(ErrorCode::Malformed) => 400,
        Some(ErrorCode::Unauthenticated) => 401,
        Some(ErrorCode::DeviceRemoved | ErrorCode::NotDevice) => 403,
        Some(ErrorCode::BlobNotFound | ErrorCode::UnknownDatabase) => 404,
        Some(ErrorCode::Conflict) => 409,
        Some(ErrorCode::TooLarge) => 413,
        Some(ErrorCode::AddressMismatch) => 422,
        Some(ErrorCode::RateLimited) => 429,
        Some(ErrorCode::QuotaExceeded) => 507,
        _ => 500,
    };
    let value = value.map_or(Value::Null, |v| Value::Uint(v as u64));
    let body = Message::new(
        0,
        Body::Error {
            code: code as _,
            value,
        },
    );
    Array::of2(
        &JsValue::from(status),
        &Uint8Array::from(&body.encode()[..]),
    )
}

/// Whether the store asked to undo the event since the last call.
#[wasm_bindgen]
#[must_use]
pub fn take_rolled_back() -> bool {
    cairndb_durable_sqlite::take_rolled_back()
}

/// `[read, written]`: the rows billed since the last call.
#[wasm_bindgen]
#[must_use]
pub fn take_rows() -> Vec<f64> {
    let (read, written) = cairndb_durable_sqlite::take_rows();
    vec![read, written]
}

/// Which blob a request is about, and who asks.
struct BlobKey {
    token: [u8; 32],
    sync_id: [u8; 16],
    address: [u8; 32],
}

fn blob_key(token: &[u8], sync_id: &str, address: &str) -> Result<BlobKey, JsValue> {
    let malformed = || refuse(ErrorCode::Malformed);
    let sync_id = sync_id
        .len()
        .eq(&32)
        .then(|| hexadecimal_key(&format!("{sync_id}{sync_id}")))
        .flatten()
        .ok_or_else(malformed)?;
    Ok(BlobKey {
        token: token
            .try_into()
            .map_err(|_| refuse(ErrorCode::Unauthenticated))?,
        sync_id: sync_id[..16].try_into().map_err(|_| malformed())?,
        address: *hexadecimal_key(address).ok_or_else(malformed)?,
    })
}

/// The relay of one Durable Object.
#[wasm_bindgen]
pub struct RelayObject {
    relay: Relay<SqliteStore, Admission>,
    account_keys: AccountKeys,
    allowed_origins: Vec<String>,
    /// Makes the labels of addresses ([`RelayObject::label`]).
    label_key: [u8; 32],
    moving: Option<BlobMove>,
}

#[wasm_bindgen]
impl RelayObject {
    /// The relay on `ctx.storage.sql`, with the Worker's variables as JSON.
    ///
    /// # Errors
    ///
    /// What is wrong with a variable or the store.
    #[wasm_bindgen(constructor)]
    pub fn new(sql: SqlStorage, variables: &str) -> Result<RelayObject, JsError> {
        let operator = operator(variables).map_err(|e| JsError::new(&e))?;
        let failed = |e: cairndb_durable_sqlite::Error| JsError::new(&format!("the store: {e}"));
        let db = Connection::of_object(sql);
        let store = SqliteStore::of_object(db.clone()).map_err(failed)?;
        let mut fresh = [0; 32];
        PlatformRandom
            .fill_random(&mut fresh)
            .map_err(|()| JsError::new("no random numbers"))?;
        let label_key = db.kept_key(&fresh).map_err(failed)?;
        Ok(Self {
            relay: Relay::with_access(operator.settings, store, operator.admission),
            account_keys: operator.account_keys,
            allowed_origins: operator.allowed_origins,
            label_key,
            moving: None,
        })
    }

    /// What stands for a client's address in the limits and in what is stored of an open
    /// connection: 16 bits made with this object's own key. A relay must not store addresses
    /// (10.1), and tens of thousands share a label. Nothing for text that is no address.
    #[must_use]
    pub fn label(&self, address: &str) -> Option<u16> {
        let address: IpAddr = address.trim().parse().ok()?;
        let hash = Sha256::new()
            .chain_update(self.label_key)
            .chain_update(address_key(address).to_string())
            .finalize();
        Some(u16::from_be_bytes([hash[0], hash[1]]))
    }

    /// Whether pages of the web origin `origin` may make requests: 0 for no, 1 for the relay's own
    /// origin, 2 for one of the operator's list, which gets CORS headers.
    #[must_use]
    pub fn origin(&self, origin: &str) -> u8 {
        let Some(origin) = normalize_origin(origin) else {
            return 0;
        };
        if self.allowed_origins.contains(&origin) {
            2
        } else {
            u8::from(origin == self.relay.settings().origin)
        }
    }

    /// The largest blob, to say in a refusal.
    #[must_use]
    pub fn max_blob(&self) -> f64 {
        self.relay.settings().max_blob_bytes as f64
    }

    /// Whether requests about accounts are served.
    #[must_use]
    pub fn serves_accounts(&self) -> bool {
        !self.account_keys.is_empty()
    }

    /// Whether `key` is one of the account keys, in hexadecimal.
    #[must_use]
    pub fn accepts_account_key(&self, key: &str) -> bool {
        hexadecimal_key(key).is_some_and(|key| self.account_keys.accept(&key))
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "bytes cross from JavaScript owned"
    )]
    /// Opens the connection `id` from the address with this label.
    ///
    /// # Errors
    ///
    /// The number of the error it is refused with.
    pub fn connect(
        &mut self,
        id: f64,
        label: u16,
        app_token: Option<Vec<u8>>,
        now: f64,
    ) -> Result<Array, JsValue> {
        let [high, low] = label.to_be_bytes();
        let address = IpAddr::V4(Ipv4Addr::new(0, 0, high, low));
        self.relay
            .connect(
                id as u64,
                address,
                app_token.as_deref(),
                now as u64,
                &PlatformRandom,
            )
            .map(outputs)
            .map_err(refuse)
    }

    /// One binary message.
    pub fn receive(&mut self, id: f64, bytes: &[u8], now: f64) -> Array {
        outputs(
            self.relay
                .receive(id as u64, bytes, now as u64, &PlatformRandom),
        )
    }

    /// The connection closed.
    pub fn close(&mut self, id: f64, now: f64) {
        self.relay.close(id as u64, now as u64);
    }

    /// Moves time on.
    pub fn tick(&mut self, now: f64) -> Array {
        outputs(self.relay.tick(now as u64))
    }

    /// When [`RelayObject::tick`] next has something to do.
    #[must_use]
    pub fn wakes_at(&self) -> Option<f64> {
        self.relay.wakes_at().map(|at| at as f64)
    }

    /// Until when the object must not sleep, if at all.
    #[must_use]
    pub fn awake_until(&self, now: f64) -> Option<f64> {
        self.relay
            .awake_until(QUIET, now as u64)
            .map(|until| until as f64)
    }

    /// By how much the clock was past the last deletion pass, when one was held back.
    pub fn held(&mut self) -> Option<f64> {
        self.relay.take_held_deletions().map(|by| by as f64)
    }

    /// Whether the connection has logged in.
    #[must_use]
    pub fn logged_in(&self, id: f64) -> bool {
        self.relay.logged_in(id as u64)
    }

    /// The connection's state, to keep with its socket.
    #[must_use]
    pub fn save(&self, id: f64) -> Option<Vec<u8>> {
        self.relay.save_connection(id as u64)
    }

    /// Takes a connection's state back; false when the socket must be closed.
    pub fn restore(&mut self, id: f64, saved: &[u8]) -> bool {
        self.relay.restore_connection(id as u64, saved)
    }

    /// Every open connection is restored.
    ///
    /// # Errors
    ///
    /// The store's error.
    pub fn woke(&mut self, now: f64) -> Result<(), JsError> {
        self.relay
            .woke(now as u64)
            .map_err(|e| JsError::new(&format!("the store: {e}")))
    }

    /// Checks an upload's part before its bytes: the blob's size when it is already whole.
    ///
    /// # Errors
    ///
    /// The number of the error it is refused with, as for all that follow.
    pub fn start_upload(
        &mut self,
        token: &[u8],
        sync_id: &str,
        address: &str,
        offset: f64,
        size: f64,
        now: f64,
    ) -> Result<Option<f64>, JsValue> {
        let k = blob_key(token, sync_id, address)?;
        let part = (offset as u64, size as u64);
        self.relay
            .start_blob_upload(&k.token, None, &k.sync_id, &k.address, part, now as u64)
            .map(|whole| whole.map(|size| size as f64))
            .map_err(refuse)
    }

    /// Stores bytes of a blob: how many are stored now.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    #[allow(
        clippy::too_many_arguments,
        reason = "each crosses from JavaScript by itself"
    )]
    pub fn put_blob(
        &mut self,
        token: &[u8],
        sync_id: &str,
        address: &str,
        offset: f64,
        size: f64,
        bytes: &[u8],
        snapshot: bool,
        now: f64,
    ) -> Result<f64, JsValue> {
        let k = blob_key(token, sync_id, address)?;
        let upload = BlobUpload {
            offset: offset as u64,
            size: size as u64,
            bytes,
            snapshot,
        };
        self.relay
            .put_blob(&k.token, None, &k.sync_id, &k.address, upload, now as u64)
            .map(|stored| stored as f64)
            .map_err(refuse)
    }

    /// `[stored, size]` of a blob, or nothing.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn blob_length(
        &mut self,
        token: &[u8],
        sync_id: &str,
        address: &str,
        now: f64,
    ) -> Result<Option<Vec<f64>>, JsValue> {
        let k = blob_key(token, sync_id, address)?;
        self.relay
            .blob_length(&k.token, None, &k.sync_id, &k.address, now as u64)
            .map(|found| found.map(|(stored, size)| vec![stored as f64, size as f64]))
            .map_err(refuse)
    }

    /// `[size, bytes]`, or `[size, object, start, length]` for bytes in R2.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn get_blob(
        &mut self,
        token: &[u8],
        sync_id: &str,
        address: &str,
        start: f64,
        end: Option<f64>,
        now: f64,
    ) -> Result<Array, JsValue> {
        let k = blob_key(token, sync_id, address)?;
        let range = (start as u64, end.map(|end| end as u64));
        let (found, size) = self
            .relay
            .find_blob_bytes(&k.token, None, &k.sync_id, &k.address, range, now as u64)
            .map_err(refuse)?;
        let size = JsValue::from_f64(size as f64);
        Ok(match found {
            BlobBytes::Stored(bytes) => Array::of2(&size, &Uint8Array::from(&bytes[..])),
            BlobBytes::InObject {
                object,
                start,
                length,
            } => Array::of4(
                &size,
                &JsValue::from_str(&object),
                &JsValue::from_f64(start as f64),
                &JsValue::from_f64(length as f64),
            ),
        })
    }

    /// Whether the blob is gone at once, not only marked.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_upload`].
    pub fn delete_blob(
        &mut self,
        token: &[u8],
        sync_id: &str,
        address: &str,
        now: f64,
    ) -> Result<bool, JsValue> {
        let k = blob_key(token, sync_id, address)?;
        self.relay
            .delete_blob(&k.token, None, &k.sync_id, &k.address, now as u64)
            .map(|deleted| deleted == Deleted::Gone)
            .map_err(refuse)
    }

    /// `[object, size]` of the next attachment to move to R2, or nothing.
    ///
    /// # Errors
    ///
    /// The number of the store's error, as for all about moves.
    pub fn start_move(&mut self) -> Result<Option<Array>, JsValue> {
        let mut id = [0; 8];
        PlatformRandom
            .fill_random(&mut id)
            .map_err(|()| refuse(ErrorCode::Internal))?;
        self.moving = self.relay.start_blob_move(None, id).map_err(refuse)?;
        Ok(self.moving.as_ref().map(|blob| {
            Array::of2(
                &JsValue::from_str(&blob.object),
                &JsValue::from_f64(blob.size as f64),
            )
        }))
    }

    /// Bytes of the attachment being moved, from `start`.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn read_move(&self, start: f64) -> Result<Vec<u8>, JsValue> {
        let blob = self
            .moving
            .as_ref()
            .ok_or_else(|| refuse(ErrorCode::Internal))?;
        self.relay
            .read_blob_move(blob, start as u64)
            .map_err(refuse)
    }

    /// R2 holds the attachment being moved.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn finish_move(&mut self) -> Result<bool, JsValue> {
        let blob = self
            .moving
            .take()
            .ok_or_else(|| refuse(ErrorCode::Internal))?;
        self.relay.finish_blob_move(&blob).map_err(refuse)
    }

    /// Removes some of the bytes that R2 holds now: whether more are left.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn remove_moved_bytes(&mut self) -> Result<bool, JsValue> {
        self.relay.remove_moved_bytes().map_err(refuse)
    }

    /// The next object to delete from R2 after `after`.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn object_to_delete(&self, after: &str) -> Result<Option<String>, JsValue> {
        self.relay.object_to_delete(after).map_err(refuse)
    }

    /// R2 deleted `object`.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::start_move`].
    pub fn object_deleted(&mut self, object: &str) -> Result<(), JsValue> {
        self.relay.object_deleted(object).map_err(refuse)
    }

    /// `[used, limit or null, databases]` of an account.
    ///
    /// # Errors
    ///
    /// The number of the store's error, as for all about accounts.
    pub fn account(&self, account: &[u8]) -> Result<Array, JsValue> {
        self.relay.account(account).map(shown).map_err(refuse)
    }

    /// Sets an account's limit, or takes it away.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::account`].
    pub fn limit_account(&mut self, account: &[u8], limit: Option<f64>) -> Result<Array, JsValue> {
        self.relay
            .set_account_limit(account, limit.map(|limit| limit as u64))
            .map(shown)
            .map_err(refuse)
    }

    /// Deletes an account with its databases.
    ///
    /// # Errors
    ///
    /// As [`RelayObject::account`].
    pub fn delete_account(&mut self, account: &[u8], now: f64) -> Result<Array, JsValue> {
        self.relay
            .delete_account(account, now as u64)
            .map(outputs)
            .map_err(refuse)
    }
}

fn shown(account: cairndb_relay::Account) -> Array {
    Array::of3(
        &JsValue::from_f64(account.used as f64),
        &account
            .limit
            .map_or(JsValue::NULL, |limit| JsValue::from_f64(limit as f64)),
        &JsValue::from_f64(account.databases as f64),
    )
}
