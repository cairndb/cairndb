//! Sync in the encryption build (`spec/sync.md`): the class `Sync`, which runs one database's
//! [`SyncHost`] for the package's sync driver (`bindings/js/src/sync-driver.ts`).
//!
//! The host has no socket or clock of its own. The driver gives it a transport, an object of
//! four functions (`connect()`, `close()`, `send(bytes)`, `blob(request)`), and calls back with
//! what happened (`connected`, `closed`, `received`, `blobAnswer`) and when the time `wakesAt`
//! gave comes (`tick`). The transport's functions run inside the host's calls, so they only
//! start the work: they must not call this class back before they return.
//!
//! The device's keys stay in WebAssembly memory. Their seeds are kept in the database's
//! write-number record ([`key_store::RecordKeyStore`]), never in the database file: in Node, in the
//! per-user folder of the records; in a browser, sealed with a key the driver derives from a
//! non-extractable `WebCrypto` key (`keyWrap`). The recovery words are the one secret handed to
//! JavaScript, as data for the app to show (`create`), and taken back for a recovery or a reset.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use cairndb::encryption::{Key, KeyStore};
use cairndb::sync::{
    BlobAnswer, CodeInput, CodeKind, NewSync, PairingCode, StartOver, StartOverOptions, SyncHost,
};
use cairndb::{Database, Error, ErrorKind};
use cairndb_crypto::{OsRandom, PrivateKeys, RecoveryRoot, WordCount};
use js_sys::{Array, Object, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::convert::{get, hex};
use crate::database::WasmDatabase;
use crate::encryption::key32;
use crate::errors::{JsResult, invalid, js};

mod key_store;
mod options;
mod status;
mod transport;

use key_store::key_store;
use options::options;
use status::{start_over_json, status_json, to_js, update_json};
use transport::{JsTransport, blob_answer, fingerprint, hex_bytes};

/// One database's sync, as the class `Sync`. Made empty; `create`, `forPairing`, `recover` or
/// `resume` starts its host.
#[wasm_bindgen(js_name = Sync)]
pub struct WasmSync {
    host: Option<SyncHost>,
    /// The key store, made at the first call that gives a config and kept for the hosts made
    /// after it, so the driver gives `keyWrap` once and then drops its copy.
    store: Option<Arc<dyn KeyStore>>,
    /// The wrapping key `setKeyWrap` gave, used in place of `config.keyWrap`.
    wrap: Option<Key>,
    /// The wrapping key `setFormerKeyWrap` gave.
    former: Option<Key>,
    /// Blob requests the transport could not hand to the driver, to answer as failed.
    failed: Rc<RefCell<Vec<u64>>>,
}

/// A wrapping key for the device keys, held in wasm memory: JavaScript keeps only this
/// handle, so the bytes it was made from can be wiped at once.
#[wasm_bindgen(js_name = SyncKeyWrap)]
pub struct SyncKeyWrap {
    key: Key,
}

#[wasm_bindgen(js_class = SyncKeyWrap)]
impl SyncKeyWrap {
    /// Takes 32 bytes, copied straight from JavaScript into memory that is wiped; the caller
    /// wipes its copy.
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &Uint8Array) -> JsResult<SyncKeyWrap> {
        let key = key32(bytes, "the wrapping key").map_err(|e| js(&e))?;
        Ok(Self { key })
    }
}

impl Default for WasmSync {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmSync {
    /// The key store of `db`'s device keys: the one kept, or one made from `config`.
    fn store(&mut self, db: &WasmDatabase, config: &JsValue) -> JsResult<Arc<dyn KeyStore>> {
        if let Some(store) = &self.store {
            return Ok(Arc::clone(store));
        }
        let store =
            key_store(db, config, self.wrap.clone(), self.former.clone()).map_err(|e| js(&e))?;
        self.store = Some(Arc::clone(&store));
        Ok(store)
    }
}

/// A JavaScript time in milliseconds since the Unix epoch, as the host takes it.
fn millis(now: f64) -> u64 {
    if now.is_finite() && now > 0.0 {
        // Whole milliseconds, within 2^53.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = now as u64;
        n
    } else {
        0
    }
}

#[wasm_bindgen(js_class = Sync)]
impl WasmSync {
    /// An empty sync, with no host yet.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            host: None,
            store: None,
            wrap: None,
            former: None,
            failed: Rc::default(),
        }
    }

    /// Whether a host runs.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn running(&self) -> bool {
        self.host.is_some()
    }

    /// Whether a step failed part way: the driver then makes the host again (`dropHost`,
    /// `resume`).
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn broken(&self) -> bool {
        self.host.as_ref().is_some_and(SyncHost::is_broken)
    }

    /// Whether the key store is made: the driver then drops its copy of `keyWrap`.
    #[wasm_bindgen(getter, js_name = keysReady)]
    #[must_use]
    pub fn keys_ready(&self) -> bool {
        self.store.is_some()
    }

    /// Seals the device keys with `wrap`, in place of a `config.keyWrap`.
    #[wasm_bindgen(js_name = setKeyWrap)]
    pub fn set_key_wrap(&mut self, wrap: &SyncKeyWrap) {
        self.wrap = Some(wrap.key.clone());
    }

    /// Opens with `wrap` the device keys that `config.keyWrap` does not open, and seals them again
    /// under `config.keyWrap`: a browser's own key sealed them until the app gave one.
    #[wasm_bindgen(js_name = setFormerKeyWrap)]
    pub fn set_former_key_wrap(&mut self, wrap: &SyncKeyWrap) {
        self.former = Some(wrap.key.clone());
    }

    /// Starts syncing `db`, which has never synced, with the relay `config.origin`: makes the
    /// recovery root, the device's keys and the sync id, and returns the recovery words, for
    /// the app to show the person once. Nothing is sent before `start`.
    ///
    /// `config`: `{ origin, options?, transport, keyWrap?, admission?, words? }`, `words` 12 or
    /// 24 (default 24).
    pub fn create(&mut self, db: &mut WasmDatabase, config: &JsValue) -> JsResult<String> {
        let root = new_root(config)?;
        let identity = PrivateKeys::from_seeds(&root.identity_seeds());
        let admission =
            optional_bytes(&get(config, "admission"), "admission").map_err(|e| js(&e))?;
        let origin = string_field(config, "origin")?;
        let new = new_sync(
            self.store(db, config)?,
            self.failed.clone(),
            config,
            &origin,
        )?;
        let host = SyncHost::create(db.db_mut().map_err(|e| js(&e))?, new, &identity, admission)
            .map_err(|e| js(&e))?;
        self.host = Some(host);
        Ok(root.to_words().as_str().to_owned())
    }

    /// A host for a device that joins a database by pairing (`pairWithCode`); `db` must be
    /// empty. `config` as `create`'s, without `admission` and `words`.
    #[wasm_bindgen(js_name = forPairing)]
    pub fn for_pairing(&mut self, db: &mut WasmDatabase, config: &JsValue) -> JsResult<()> {
        let origin = string_field(config, "origin")?;
        let new = new_sync(
            self.store(db, config)?,
            self.failed.clone(),
            config,
            &origin,
        )?;
        let host =
            SyncHost::for_pairing(db.db_mut().map_err(|e| js(&e))?, new).map_err(|e| js(&e))?;
        self.host = Some(host);
        Ok(())
    }

    /// A host that recovers a database with the recovery `words` when no other device is at hand;
    /// `db` must be empty. `wanted` is the sync id of the database to recover, 32 hex digits, when
    /// the words made several. `config` as `forPairing`'s. Nothing is sent before `start`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn recover(
        &mut self,
        db: &mut WasmDatabase,
        config: &JsValue,
        words: &str,
        wanted: Option<String>,
    ) -> JsResult<()> {
        let identity = identity(words).map_err(|e| js(&e))?;
        let wanted = wanted
            .map(|id| hex_bytes(&id, "a database's sync id"))
            .transpose()
            .map_err(|e| js(&e))?;
        let origin = string_field(config, "origin")?;
        let new = new_sync(
            self.store(db, config)?,
            self.failed.clone(),
            config,
            &origin,
        )?;
        let host = SyncHost::for_recovery(db.db_mut().map_err(|e| js(&e))?, new, identity, wanted)
            .map_err(|e| js(&e))?;
        self.host = Some(host);
        Ok(())
    }

    /// The host of a database that synced before, from what it kept; `false` (and no host)
    /// when the database has never synced. The relay's origin is the one kept, so
    /// `config.origin` is not read.
    pub fn resume(&mut self, db: &mut WasmDatabase, config: &JsValue) -> JsResult<bool> {
        let store = self.store(db, config)?;
        let options = options(&get(config, "options")).map_err(|e| js(&e))?;
        let transport = Box::new(JsTransport::new(
            &get(config, "transport"),
            self.failed.clone(),
        )?);
        let plain = get(config, "plainOnDisk").as_bool() == Some(true);
        let resumed = SyncHost::resume(
            db.db_mut().map_err(|e| js(&e))?,
            options,
            Arc::clone(&store),
            transport,
            plain,
        )
        .map_err(|e| js(&e))?;
        let synced = resumed.is_some();
        if synced {
            // Seals them under the app's key too, if they were kept before it gave one.
            cairndb::sync::read_earlier_keys(db.db_mut().map_err(|e| js(&e))?, store.as_ref())
                .map_err(|e| js(&e))?;
        }
        self.host = resumed;
        Ok(synced)
    }

    /// Drops the host, as after an error that broke it (the app makes it again with
    /// `resume`), or when the database closes.
    #[wasm_bindgen(js_name = dropHost)]
    pub fn drop_host(&mut self) {
        self.host = None;
    }

    /// The database's sync id, as 32 hex digits, once it syncs.
    #[wasm_bindgen(js_name = syncId)]
    #[must_use]
    pub fn sync_id(&self) -> Option<String> {
        self.host.as_ref()?.sync_id().map(|id| hex(&id))
    }

    /// The fingerprint of this device's keys for the database, as 64 hex digits, once it syncs
    /// (decision 290): the app may show it, and keep it to know the device again.
    #[must_use]
    pub fn fingerprint(&self) -> Option<String> {
        let status = self.host.as_ref()?.status()?;
        status
            .devices
            .iter()
            .find(|device| device.this_device && device.current)
            .map(|device| hex(&device.fingerprint))
    }

    /// The status (`spec/sync.md` section 15), or `undefined` before the database syncs.
    pub fn status(&self) -> JsResult<JsValue> {
        match self.host.as_ref().and_then(SyncHost::status) {
            Some(status) => to_js(&status_json(&status)),
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// The session token now, in unpadded base64url, for a blob request that is long under way.
    #[wasm_bindgen(js_name = sessionToken)]
    #[must_use]
    pub fn session_token(&self) -> Option<String> {
        let token = self.host.as_ref()?.session_token()?;
        Some(transport::base64url(token.as_bytes()))
    }

    /// When to call `tick` next, in milliseconds since the Unix epoch, if ever.
    #[wasm_bindgen(js_name = wakesAt)]
    #[must_use]
    pub fn wakes_at(&self) -> Option<f64> {
        #[allow(clippy::cast_precision_loss)]
        self.host.as_ref()?.wakes_at().map(|t| t as f64)
    }

    /// The updates for the app since the last call: pairings, a recovery, a join that failed,
    /// and the identity's keys needed for a reset or a recovery.
    #[wasm_bindgen(js_name = takeUpdates)]
    pub fn take_updates(&mut self) -> JsResult<Array> {
        let Some(host) = self.host.as_mut() else {
            return Ok(Array::new());
        };
        host.take_updates()
            .iter()
            .map(|update| to_js(&update_json(update)))
            .collect()
    }

    pub fn start(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.start(db, millis(now)))
    }

    pub fn stop(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.stop(db, millis(now)))
    }

    pub fn connected(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.connected(db, millis(now)))
    }

    pub fn closed(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.closed(db, millis(now)))
    }

    pub fn received(&mut self, db: &mut WasmDatabase, message: &[u8], now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.received(db, message, millis(now)))
    }

    pub fn tick(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.tick(db, millis(now)))
    }

    #[wasm_bindgen(js_name = localWrites)]
    pub fn local_writes(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.local_writes(db, millis(now)))
    }

    pub fn flush(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.flush(db, millis(now)))
    }

    #[wasm_bindgen(js_name = syncNow)]
    pub fn sync_now(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.sync_now(db, millis(now)))
    }

    /// The app's answer to an `admissionNeeded` update for the database `sync_id` (32 hex digits):
    /// the relay's admission token, or `undefined` when it has none to give now.
    #[wasm_bindgen(js_name = giveAdmission)]
    pub fn give_admission(
        &mut self,
        db: &mut WasmDatabase,
        sync_id: &str,
        token: &JsValue,
        now: f64,
    ) -> JsResult<()> {
        let sync_id = hex_bytes(sync_id, "a database's sync id").map_err(|e| js(&e))?;
        let token = optional_bytes(token, "admissionToken").map_err(|e| js(&e))?;
        self.call(db, |host, db| {
            host.give_admission(db, sync_id, token, millis(now))
        })
    }

    #[wasm_bindgen(js_name = clearNotices)]
    pub fn clear_notices(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.clear_notices(db, millis(now)))
    }

    /// Starts the download a read of an attachment just asked for, without waiting for the
    /// next call (`SyncHost::transfer`).
    pub fn transfer(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.transfer(db, millis(now)))
    }

    /// The outcome of blob request `id`, as [`transport::blob_answer`] reads it.
    #[wasm_bindgen(js_name = blobAnswer)]
    pub fn blob_answer(
        &mut self,
        db: &mut WasmDatabase,
        id: f64,
        answer: &JsValue,
        now: f64,
    ) -> JsResult<()> {
        let answer = blob_answer(answer);
        let id = millis(id);
        self.call(db, |host, db| host.blob_answer(db, id, answer, millis(now)))
    }

    /// Makes a pairing code (`"scanned"` or `"typed"`): `{ pairing, code }`, `code` a
    /// `Uint8Array` for a scanned code and twelve characters for a typed one.
    #[wasm_bindgen(js_name = startPairing)]
    pub fn start_pairing(
        &mut self,
        db: &mut WasmDatabase,
        kind: &str,
        now: f64,
    ) -> JsResult<JsValue> {
        let kind = match kind {
            "scanned" => CodeKind::Scanned,
            "typed" => CodeKind::Typed,
            _ => return Err(js(&invalid("a pairing code is \"scanned\" or \"typed\""))),
        };
        let (pairing, code) =
            self.call(db, |host, db| host.start_pairing(db, kind, millis(now)))?;
        let result = Object::new();
        set(&result, "pairing", &JsValue::from_f64(id_number(pairing.0)));
        match code {
            PairingCode::Scanned(bytes) => {
                set(&result, "kind", &"scanned".into());
                set(&result, "code", &Uint8Array::from(bytes.as_slice()).into());
            }
            PairingCode::Typed(text) => {
                set(&result, "kind", &"typed".into());
                set(&result, "code", &text.into());
            }
        }
        Ok(result.into())
    }

    /// On the new device: reads a pairing code (a `Uint8Array` scanned, or text typed) and asks
    /// to join. `{ pairing, fingerprint }`.
    #[wasm_bindgen(js_name = pairWithCode)]
    pub fn pair_with_code(
        &mut self,
        db: &mut WasmDatabase,
        code: &JsValue,
        now: f64,
    ) -> JsResult<JsValue> {
        let scanned = code.dyn_ref::<Uint8Array>().map(Uint8Array::to_vec);
        let typed = code.as_string();
        let input = match (&scanned, &typed) {
            (Some(bytes), _) => CodeInput::Scanned(bytes),
            (None, Some(text)) => CodeInput::Typed(text),
            (None, None) => {
                return Err(js(&invalid(
                    "a pairing code is a Uint8Array (scanned) or a string (typed)",
                )));
            }
        };
        let (pairing, fingerprint) =
            self.call(db, |host, db| host.pair_with_code(db, input, millis(now)))?;
        let result = Object::new();
        set(&result, "pairing", &JsValue::from_f64(id_number(pairing.0)));
        set(&result, "fingerprint", &hex(&fingerprint).into());
        Ok(result.into())
    }

    #[wasm_bindgen(js_name = confirmPairing)]
    pub fn confirm_pairing(
        &mut self,
        db: &mut WasmDatabase,
        pairing: f64,
        now: f64,
    ) -> JsResult<()> {
        let pairing = cairndb::sync::PairingId(millis(pairing));
        self.call(db, |host, db| {
            host.confirm_pairing(db, pairing, millis(now))
        })
    }

    /// Ends a pairing; returns the fingerprint of a device already added by it, if any.
    #[wasm_bindgen(js_name = cancelPairing)]
    pub fn cancel_pairing(&mut self, pairing: f64) -> JsResult<Option<String>> {
        let host = self.host.as_mut().ok_or_else(|| js(&not_syncing()))?;
        host.cancel_pairing(cairndb::sync::PairingId(millis(pairing)))
            .map(|added| added.map(|f| hex(&f)))
            .map_err(|e| js(&e))
    }

    /// Removes the current devices of `fingerprints` (64 hex digits each); with `anyway`,
    /// without waiting for their last batches, nor until this device has loaded the database.
    #[wasm_bindgen(js_name = removeDevices)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn remove_devices(
        &mut self,
        db: &mut WasmDatabase,
        fingerprints: Vec<String>,
        anyway: bool,
        now: f64,
    ) -> JsResult<()> {
        let devices = fingerprints
            .iter()
            .map(|f| fingerprint(f))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| js(&e))?;
        self.call(db, |host, db| {
            host.remove_devices(db, &devices, anyway, millis(now))
        })
    }

    /// This device leaves; with `anyway`, without another device's report that it holds
    /// everything this one holds, and without its own writes that it cannot send.
    pub fn leave(&mut self, db: &mut WasmDatabase, anyway: bool, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.leave(db, anyway, millis(now)))
    }

    /// Gives up the removal, leave or reset that is pending.
    #[wasm_bindgen(js_name = cancelChange)]
    pub fn cancel_change(&mut self, db: &mut WasmDatabase, now: f64) -> JsResult<()> {
        self.call(db, |host, db| host.cancel_change(db, millis(now)))
    }

    /// A reset with the recovery words, keeping the devices of `keep`; with `anyway`, without
    /// waiting for the last batches of the others.
    #[allow(clippy::needless_pass_by_value)]
    pub fn reset(
        &mut self,
        db: &mut WasmDatabase,
        words: &str,
        keep: Vec<String>,
        anyway: bool,
        now: f64,
    ) -> JsResult<()> {
        let identity = identity(words).map_err(|e| js(&e))?;
        let keep = keep
            .iter()
            .map(|f| fingerprint(f))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| js(&e))?;
        self.call(db, |host, db| {
            host.reset(db, identity, &keep, anyway, millis(now))
        })
    }

    /// The recovery words again, for a reset (`words`) or a recovery (`needsWords`) that waits
    /// for them after a restart.
    #[wasm_bindgen(js_name = sendReset)]
    pub fn send_reset(&mut self, db: &mut WasmDatabase, words: &str, now: f64) -> JsResult<()> {
        let identity = identity(words).map_err(|e| js(&e))?;
        self.call(db, |host, db| host.send_reset(db, identity, millis(now)))
    }

    /// What `startOver` would do (`SyncHost::start_over_preview`), as JSON. `options`:
    /// `{ leaveOut?, anyway? }`, `leaveOut` a list of fingerprints of 64 hex digits.
    #[wasm_bindgen(js_name = previewStartOver)]
    pub fn preview_start_over(
        &mut self,
        db: &mut WasmDatabase,
        options: &JsValue,
    ) -> JsResult<JsValue> {
        let options = start_over_options(options).map_err(|e| js(&e))?;
        let report = self.call(db, |host, db| host.start_over_preview(db, &options))?;
        to_js(&start_over_json(&report))
    }

    /// Makes this device the first of a new database with the relay `options.origin`, and returns
    /// `{ recoveryWords, report }`, the new recovery words for the app to show the person once.
    /// `options`: as `previewStartOver`'s, and `{ token, origin, admission?, words? }`.
    /// `progress(done, total)` hears of the transactions that have their new ids.
    #[wasm_bindgen(js_name = startOver)]
    pub fn start_over(
        &mut self,
        db: &mut WasmDatabase,
        options: &JsValue,
        progress: &js_sys::Function,
        now: f64,
    ) -> JsResult<JsValue> {
        let choice = start_over_options(options).map_err(|e| js(&e))?;
        let token = hex_bytes(&string_field(options, "token")?, "the token of a preview")
            .map_err(|e| js(&e))?;
        let origin = string_field(options, "origin")?;
        let root = new_root(options)?;
        let identity = PrivateKeys::from_seeds(&root.identity_seeds());
        let new = StartOver {
            token,
            options: &choice,
            origin: &origin,
            identity: &identity,
            admission: optional_bytes(&get(options, "admission"), "admission")
                .map_err(|e| js(&e))?,
        };
        let mut told = |done, total| {
            // The app's handler does not stop the work.
            let _ = progress.call2(
                &JsValue::NULL,
                &JsValue::from_f64(id_number(done)),
                &JsValue::from_f64(id_number(total)),
            );
        };
        let report = self.call(db, |host, db| {
            host.start_over(db, &new, &mut told, millis(now))
        })?;
        let result = Object::new();
        set(&result, "recoveryWords", &root.to_words().as_str().into());
        set(&result, "report", &to_js(&start_over_json(&report))?);
        Ok(result.into())
    }

    /// Forgets every device key `db` names in its key store, for an app about to delete a
    /// database that synced (`forget_device_keys`).
    #[wasm_bindgen(js_name = forgetDeviceKeys)]
    pub fn forget_device_keys(db: &mut WasmDatabase, config: &JsValue) -> JsResult<()> {
        let store = key_store(db, config, None, None).map_err(|e| js(&e))?;
        cairndb::sync::forget_device_keys(db.db().map_err(|e| js(&e))?, store.as_ref())
            .map_err(|e| js(&e))
    }
}

impl WasmSync {
    /// Runs `call` on the host and `db`'s database.
    fn call<T>(
        &mut self,
        db: &mut WasmDatabase,
        call: impl FnOnce(&mut SyncHost, &mut Database) -> cairndb::Result<T>,
    ) -> JsResult<T> {
        let host = self.host.as_mut().ok_or_else(|| js(&not_syncing()))?;
        let database = db.db_mut().map_err(|e| js(&e))?;
        let result = call(host, database).map_err(|e| js(&e));
        // Blob requests the driver never got: failed, so the host tries again later. An error in
        // that must not hide what the call gave, such as new recovery words. If it broke the
        // host, the next call says so.
        loop {
            let ids = std::mem::take(&mut *self.failed.borrow_mut());
            if ids.is_empty() {
                break;
            }
            for id in ids {
                let now = millis(js_sys::Date::now());
                if let Err(error) = host.blob_answer(database, id, BlobAnswer::Failed, now) {
                    database.log_sync_warning(
                        "attachmentNotAnswered",
                        &format!(
                            "a file transfer that did not start stays open: {}",
                            error.message()
                        ),
                    );
                }
            }
        }
        result
    }
}

/// A new recovery root of `config.words` words, 12 or 24 (default 24).
fn new_root(config: &JsValue) -> JsResult<RecoveryRoot> {
    let count = match get(config, "words").as_f64() {
        None => WordCount::TwentyFour,
        Some(n) if (n - 24.0).abs() < f64::EPSILON => WordCount::TwentyFour,
        Some(n) if (n - 12.0).abs() < f64::EPSILON => WordCount::Twelve,
        Some(_) => return Err(js(&invalid("`words` must be 12 or 24"))),
    };
    RecoveryRoot::generate(count, &OsRandom).map_err(|_| js(&no_random()))
}

fn start_over_options(options: &JsValue) -> Result<StartOverOptions, Error> {
    let choice =
        StartOverOptions::default().with_anyway(get(options, "anyway").as_bool() == Some(true));
    let devices = get(options, "leaveOut");
    if devices.is_undefined() {
        return Ok(choice);
    }
    let bad = || invalid("`leaveOut` must be a list of fingerprints");
    let devices = devices.dyn_ref::<Array>().ok_or_else(bad)?;
    let devices = devices
        .iter()
        .map(|device| fingerprint(&device.as_string().ok_or_else(bad)?))
        .collect::<Result<_, _>>()?;
    Ok(choice.with_leave_out(devices))
}

fn not_syncing() -> Error {
    invalid("the database does not sync: call create, forPairing, recover or resume first")
}

fn no_random() -> Error {
    Error::new(
        ErrorKind::Storage,
        "the operating system gave no random bytes",
    )
}

fn set(object: &Object, name: &str, value: &JsValue) {
    crate::convert::set(object, name, value);
}

fn string_field(config: &JsValue, name: &str) -> JsResult<String> {
    get(config, name)
        .as_string()
        .ok_or_else(|| js(&invalid(format!("`{name}` must be a string"))))
}

fn optional_bytes(value: &JsValue, name: &str) -> Result<Option<Vec<u8>>, Error> {
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    value
        .dyn_ref::<Uint8Array>()
        .map(|b| Some(b.to_vec()))
        .ok_or_else(|| invalid(format!("`{name}` must be a Uint8Array")))
}

/// A pairing's number as JavaScript holds it: pairings are counted from 1, far below 2^53.
#[allow(clippy::cast_precision_loss)]
fn id_number(n: u64) -> f64 {
    n as f64
}

/// What starting a host takes, from `config`.
fn new_sync<'a>(
    key_store: Arc<dyn KeyStore>,
    failed: Rc<RefCell<Vec<u64>>>,
    config: &JsValue,
    origin: &'a str,
) -> JsResult<NewSync<'a>> {
    Ok(NewSync {
        origin,
        options: options(&get(config, "options")).map_err(|e| js(&e))?,
        key_store,
        transport: Box::new(JsTransport::new(&get(config, "transport"), failed)?),
        allow_plain_on_disk: get(config, "plainOnDisk").as_bool() == Some(true),
    })
}

/// The identity's keys from the recovery words.
fn identity(words: &str) -> Result<PrivateKeys, Error> {
    let root = RecoveryRoot::from_words(words)
        .map_err(|_| invalid("the recovery words do not read: check each word and their order"))?;
    Ok(PrivateKeys::from_seeds(&root.identity_seeds()))
}
