//! `CairnDB`'s relay on Cloudflare: the relay's logic (`cairndb-relay`) with its `SQLite` store
//! (`cairndb-relay-sqlite`) as an object that JavaScript drives, one in each Durable Object. The
//! Worker (`worker/`) moves the bytes, keeps the time and carries out what comes back. No rule of sync is in it.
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

mod accounts;
mod blobs;
mod kept;
mod operator;

use std::net::{IpAddr, Ipv4Addr};

use cairndb_crypto::RandomSource;
use cairndb_durable_sqlite::{Connection, DurableStorage};
use cairndb_relay::web::{self, http_status};
use cairndb_relay::{
    AccountKeys, Admission, BlobMove, Output, Relay, address_key, normalize_origin,
};
use cairndb_relay_sqlite::SqliteStore;
use cairndb_sync::protocol::{Body, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use js_sys::{Array, Uint8Array};
use sha2::{Digest, Sha256};
use wasm_bindgen::prelude::*;

use crate::operator::{is_local, operator};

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

/// What goes to the connections, for the Worker.
pub(crate) fn outputs(out: Vec<Output>) -> Array {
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
pub(crate) fn refuse(code: ErrorCode) -> JsValue {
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
        "blobNotFound" => ErrorCode::BlobNotFound,
        _ => ErrorCode::Internal,
    };
    code.code() as f64
}

/// `[HTTP status, body]` for a request refused with the error `code` and its value (4.1).
#[wasm_bindgen]
#[must_use]
pub fn refusal(code: f64, value: Option<f64>) -> Array {
    let status = ErrorCode::from_code(code as _).map_or(500, http_status);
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

/// `[read, written]`: the rows billed since the last call.
#[wasm_bindgen]
#[must_use]
pub fn take_rows() -> Vec<f64> {
    let (read, written) = cairndb_durable_sqlite::take_rows();
    vec![read, written]
}

/// The limits that the Worker keeps itself, and the headers of CORS, from the relay's rules, as
/// JSON.
#[wasm_bindgen]
#[must_use]
pub fn rules() -> String {
    serde_json::json!({
        "requestsPerSecond": web::REQUESTS_PER_SECOND,
        "requestBurst": web::REQUEST_BURST,
        "transfersPerToken": web::TRANSFERS_PER_TOKEN,
        "maxBeforeLogin": web::MAX_BEFORE_LOGIN,
        "maxMessage": MAX_MESSAGE_BYTES,
        "maxAccountBody": web::MAX_ACCOUNT_BODY,
        "accountsPath": web::ACCOUNTS_PATH,
        "corsMethods": web::CORS_METHODS,
        "corsRequestHeaders": web::CORS_REQUEST_HEADERS,
        "corsExposedHeaders": web::CORS_EXPOSED_HEADERS,
        "corsMaxAge": web::CORS_MAX_AGE,
    })
    .to_string()
}

/// A `ping` of the relay's own with the id `id`, which a device echoes once it has read everything
/// sent before it (4.2).
#[wasm_bindgen]
#[must_use]
pub fn ping(id: u32) -> Vec<u8> {
    Message::new(id, Body::Ping).encode()
}

/// The id of the relay's `ping` that `message` answers, if it is a `pong`.
#[wasm_bindgen]
#[must_use]
pub fn pong(message: &[u8]) -> Option<u32> {
    // A pong is a few bytes: nothing else is read twice.
    let message = (message.len() <= 16).then(|| Message::decode(message).ok())??;
    (message.body == Body::Pong).then_some(message.request_id)
}

/// `reply`, a message to a device, refused for now with `rateLimited` and the wait `wait`: the same
/// request id. Nothing for a message that answers no request.
#[wasm_bindgen]
#[must_use]
pub fn refuse_reply(reply: &[u8], wait: f64) -> Option<Vec<u8>> {
    let id = web::request_id(reply);
    (id != 0).then(|| {
        let body = Body::Error {
            code: ErrorCode::RateLimited.code(),
            value: Value::Uint(wait as u64),
        };
        Message::new(id, body).encode()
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
    db: Connection,
    /// Whether the operator accepted the clock and no deletion pass has used that yet.
    accepts_clock: bool,
    max_connections: usize,
    connections_per_address: usize,
    transfers_per_address: usize,
    /// The move to R2 under way, and the last one that was.
    moving: Option<BlobMove>,
    tried: Option<BlobMove>,
}

#[wasm_bindgen]
impl RelayObject {
    /// The relay on `ctx.storage`, with the Worker's variables as JSON, each a text. `has_bucket`:
    /// whether there is an R2 bucket for attachments.
    ///
    /// # Errors
    ///
    /// What is wrong with a variable or the store.
    #[wasm_bindgen(constructor)]
    pub fn new(
        storage: DurableStorage,
        variables: &str,
        has_bucket: bool,
    ) -> Result<RelayObject, JsError> {
        let mut operator = operator(variables).map_err(|e| JsError::new(&e))?;
        let failed = |e: cairndb_durable_sqlite::Error| JsError::new(&format!("the store: {e}"));
        let db = Connection::of_object(storage);
        let store = SqliteStore::of_object(db.clone()).map_err(failed)?;
        if !has_bucket && store.any_moved().map_err(failed)? {
            return Err(JsError::new(
                "attachments of this relay are in an R2 bucket: bind it as CONTENT again",
            ));
        }
        let mut fresh = [0; 32];
        PlatformRandom
            .fill_random(&mut fresh)
            .map_err(|()| JsError::new("no random numbers"))?;
        let label_key = kept::label_key(&db, fresh).map_err(failed)?;
        let accepts_clock =
            kept::accepts_clock(&db, operator.settings.accept_clock).map_err(failed)?;
        operator.settings.accept_clock = accepts_clock;
        Ok(Self {
            relay: Relay::with_access(operator.settings, store, operator.admission),
            account_keys: operator.account_keys,
            allowed_origins: operator.allowed_origins,
            label_key,
            db,
            accepts_clock,
            max_connections: operator.max_connections,
            connections_per_address: operator.connections_per_address,
            transfers_per_address: operator.transfers_per_address,
            moving: None,
            tried: None,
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

    /// The most connections open at once.
    #[must_use]
    pub fn max_connections(&self) -> f64 {
        self.max_connections as f64
    }

    /// The most connections an address may hold open.
    #[must_use]
    pub fn connections_per_address(&self) -> f64 {
        self.connections_per_address as f64
    }

    /// The most blob transfers an address may have in flight.
    #[must_use]
    pub fn transfers_per_address(&self) -> f64 {
        self.transfers_per_address as f64
    }

    /// Whether the relay runs on one's own computer.
    #[must_use]
    pub fn is_local(&self) -> bool {
        is_local(&self.relay.settings().origin)
    }

    /// Opens the connection `id` from the address with this label.
    ///
    /// # Errors
    ///
    /// The number of the error it is refused with.
    pub fn connect(&mut self, id: f64, label: u16, now: f64) -> Result<Array, JsValue> {
        let [high, low] = label.to_be_bytes();
        let address = IpAddr::V4(Ipv4Addr::new(0, 0, high, low));
        self.relay
            .connect(
                id as u64,
                address,
                // The app's own sign-in token: nothing here asks for it, so it is not kept.
                None,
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
        let out = self.relay.tick(now as u64);
        if self.accepts_clock && !self.relay.settings().accept_clock {
            self.accepts_clock = kept::clock_accepted(&self.db).is_err();
        }
        outputs(out)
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
}
