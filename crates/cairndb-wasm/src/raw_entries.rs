//! The raw change log for `cairndb/testing`'s `sync`, `entries` and `applyEntries`. Entries hold
//! attachment keys and addresses, which no app-facing call gives (`spec/data-model.md` section
//! 4.1), so these serve only a test database that `createTestDatabase` made: any other
//! database, an app's own or one that already existed when opened as a test database, refuses
//! them with `notSupported`.

use std::collections::BTreeMap;

use cairndb::{Entry, Error, ErrorKind};
use js_sys::{Array, Object, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::convert::{device_from_hex, error_to_js, set, usize_float, whole};
use crate::database::WasmDatabase;
use crate::errors::{JsResult, invalid, js};

#[wasm_bindgen(js_class = Db)]
impl WasmDatabase {
    /// The change log entries another device lacks, given its version vector (`[[device, held], …]`).
    ///
    /// # Errors
    ///
    /// `notSupported` for a database that is not a test database the test made;
    /// `invalidValue` for a malformed vector, `storage`.
    #[wasm_bindgen(js_name = entriesSince)]
    pub fn entries_since(&self, vector: &JsValue) -> JsResult<Array> {
        self.must_be_test().map_err(|e| js(&e))?;
        let parsed = (|| {
            let mut map = BTreeMap::new();
            if !Array::is_array(vector) {
                return Err(invalid("a version vector is a list of [device, number]"));
            }
            for pair in Array::from(vector).iter() {
                let device = device_from_hex(&pair_item(&pair, 0).as_string().unwrap_or_default())?;
                map.insert(device, whole(&pair_item(&pair, 1), "a write number")?);
            }
            Ok(map)
        })()
        .map_err(|e| js(&e))?;
        let entries = self
            .db()
            .and_then(|db| db.entries_since(&parsed))
            .map_err(|e| js(&e))?;
        Ok(entries
            .iter()
            .map(|e| JsValue::from(Uint8Array::from(e.as_bytes())))
            .collect())
    }

    /// Takes in entries from another device: `{ applied, alreadyHeld, heldBack, refused }`,
    /// `refused` listing `{ index, error }`.
    ///
    /// # Errors
    ///
    /// `notSupported` for a database that is not a test database the test made. `storage` or
    /// `storageFull` if SQLite or the platform fails. The entries taken in before the failure
    /// may stay stored; sending the same entries again is safe.
    pub fn apply(&mut self, entries: &JsValue) -> JsResult<Object> {
        self.must_be_test().map_err(|e| js(&e))?;
        if !Array::is_array(entries) {
            return Err(js(&invalid("entries are a list of Uint8Array")));
        }
        let entries: Vec<Entry> = Array::from(entries)
            .iter()
            .map(|e| Entry::from_bytes(Uint8Array::new(&e).to_vec()))
            .collect();
        let report = self
            .db_mut()
            .and_then(|db| db.apply(&entries))
            .map_err(|e| js(&e))?;
        let object = Object::new();
        set(
            &object,
            "applied",
            &JsValue::from_f64(usize_float(report.applied)),
        );
        set(
            &object,
            "alreadyHeld",
            &JsValue::from_f64(usize_float(report.already_held)),
        );
        set(
            &object,
            "heldBack",
            &JsValue::from_f64(usize_float(report.held_back)),
        );
        let refused: Array = report
            .refused
            .iter()
            .map(|(index, error)| {
                let item = Object::new();
                set(&item, "index", &JsValue::from_f64(usize_float(*index)));
                set(&item, "error", &error_to_js(error));
                JsValue::from(item)
            })
            .collect();
        set(&object, "refused", &refused);
        Ok(object)
    }
}

/// Item `index` of `pair` if it is an array; `undefined` otherwise.
fn pair_item(pair: &JsValue, index: u32) -> JsValue {
    if Array::is_array(pair) {
        Array::from(pair).get(index)
    } else {
        JsValue::UNDEFINED
    }
}

impl WasmDatabase {
    /// Fails with `notSupported` unless this is a test database this open made.
    fn must_be_test(&self) -> Result<(), Error> {
        if self.raw_log {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::NotSupported,
                "only a test database that cairndb/testing made gives or takes raw change log entries",
            ))
        }
    }
}
