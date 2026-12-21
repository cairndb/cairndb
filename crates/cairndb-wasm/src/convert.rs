//! Values between the core and JavaScript, in their exact form.
//!
//! | Core value | JavaScript |
//! |---|---|
//! | no value ([`Value::Null`]) | `undefined` |
//! | `integer`, `date` ([`Value::Integer`]) | `bigint` |
//! | `number` | `number` |
//! | `bytes` | `Uint8Array` |
//! | counter with scale 0 | `bigint` (exact to 128 bits) |
//! | counter with a scale above 0 | decimal string with exactly that many places, `"12.50"` |
//!
//! From JavaScript, a `number` that is a safe integer is read as an integer and any other
//! `number` as a float; the core then checks it against the field's type. A `bigint` must fit
//! 64 bits. A `Date` is read as its milliseconds. Object properties whose value is `undefined`
//! are left out, as JSON leaves them out.
//!
//! A value nested deeper than [`MAX_DEPTH`] arrays and objects is refused with `invalidValue`,
//! so a value that contains itself, or one built to be very deep, cannot overflow the stack. So
//! is a value with more than [`MAX_VALUES`] values in all, counting a value each time it is
//! reached: arrays that hold the same array twice, level after level, are small in JavaScript
//! but would take for ever to walk.
//!
//! What a custom migration function returns is read in its exact form instead
//! ([`exact_value_from_js`], `spec/migrations.md` section 3.4): a `number` is always a float, and
//! only a `bigint` is an integer.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use cairndb::{
    Conflicts, DeleteConflict, Deletion, DeviceId, Error, FieldConflict, HistoryEntry, Record,
    Value, Version, WriteId,
};
use js_sys::{Array, ArrayBuffer, BigInt, Object, Reflect, Uint8Array};
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};

use crate::errors::invalid;

/// An error as JavaScript receives it: `{ code, message }`, where `code` is the spec's name.
#[must_use]
pub fn error_to_js(error: &Error) -> JsValue {
    error_object(error.name(), error.message())
}

/// An error object with the spec name `code`.
#[must_use]
pub fn error_object(code: &str, message: &str) -> JsValue {
    let object = Object::new();
    set(&object, "code", &JsValue::from_str(code));
    set(&object, "message", &JsValue::from_str(message));
    object.into()
}

/// How deep arrays and objects may nest in a value JavaScript gives. Schemas allow objects 8
/// levels deep (`spec/data-model.md` section 6.3), with arrays inside, so 64 leaves a wide margin.
pub(crate) const MAX_DEPTH: usize = 64;

/// How many values, nested ones included, one value JavaScript gives may hold.
pub(crate) const MAX_VALUES: usize = 1_000_000;

std::thread_local! {
    /// The values the current write may still read, while one runs: its writes share
    /// [`MAX_VALUES`] (see [`with_shared_budget`]).
    static SHARED_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Runs `body` with one budget of [`MAX_VALUES`] for every value it reads from JavaScript, so
/// a list of writes, or a bulk write, cannot read more than one value may.
pub(crate) fn with_shared_budget<T>(body: impl FnOnce() -> T) -> T {
    let outer = SHARED_LEFT.with(|left| left.replace(Some(MAX_VALUES)));
    let result = body();
    SHARED_LEFT.with(|left| left.set(outer));
    result
}

/// Where a conversion is: how deep, and how many values it may still read.
struct Walk {
    depth: usize,
    left: usize,
}

impl Walk {
    /// A walk with the shared budget, if one is running, else [`MAX_VALUES`] of its own.
    fn new() -> Self {
        Self {
            depth: 0,
            left: SHARED_LEFT.with(std::cell::Cell::get).unwrap_or(MAX_VALUES),
        }
    }

    /// Steps into an array or object, or fails if it is too deep.
    fn enter(&mut self) -> Result<(), Error> {
        if self.depth >= MAX_DEPTH {
            return Err(too_deep());
        }
        self.depth += 1;
        Ok(())
    }

    /// Counts one value read, or fails if there were too many.
    fn count(&mut self) -> Result<(), Error> {
        self.left = self.left.checked_sub(1).ok_or_else(too_many)?;
        Ok(())
    }
}

impl Drop for Walk {
    /// Gives what is left back to the shared budget, if one is running.
    fn drop(&mut self) {
        SHARED_LEFT.with(|left| {
            if left.get().is_some() {
                left.set(Some(self.left));
            }
        });
    }
}

/// The error for a value holding more than [`MAX_VALUES`] values.
fn too_many() -> Error {
    invalid(format!(
        "a value holding more than {MAX_VALUES} values (a value held in two places counts twice): store less in one value"
    ))
}

/// Sets `object[name] = value`. Setting a property of a plain object cannot fail.
pub(crate) fn set(object: &Object, name: &str, value: &JsValue) {
    let _ = Reflect::set(object, &JsValue::from_str(name), value);
}

/// Makes `name` a property of `object` with `value`, whatever the name: another device chose
/// it, and setting `__proto__` would change the object's prototype instead.
#[cfg(feature = "encryption")]
pub(crate) fn define(object: &Object, name: &str, value: &JsValue) {
    let property = Object::new();
    set(&property, "value", value);
    for flag in ["enumerable", "writable", "configurable"] {
        set(&property, flag, &JsValue::TRUE);
    }
    let _ = Reflect::define_property(object, &JsValue::from_str(name), &property);
}

/// Reads `object[name]`; `undefined` if it is missing or `object` is not an object.
pub(crate) fn get(object: &JsValue, name: &str) -> JsValue {
    Reflect::get(object, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED)
}

/// `bytes` as lower-case hex digits.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A device id as 32 lower-case hex digits.
#[must_use]
pub fn device_hex(device: &DeviceId) -> String {
    hex(device)
}

/// A device id from 32 hex digits.
///
/// # Errors
///
/// `invalidValue` if the text is not 32 hex digits.
pub fn device_from_hex(text: &str) -> Result<DeviceId, Error> {
    let bad = || invalid(format!("`{text}` is not a device id (32 hex digits)"));
    if text.len() != 32 || !text.is_ascii() {
        return Err(bad());
    }
    let mut device = [0u8; 16];
    for (i, byte) in device.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(device)
}

/// A `bigint` from a whole number of any size.
fn bigint(value: i128) -> JsValue {
    // `BigInt(string)` is exact for every i128; the constructor cannot fail on digits.
    BigInt::new(&JsValue::from_str(&value.to_string())).map_or(JsValue::UNDEFINED, Into::into)
}

/// A core value as JavaScript reads it.
#[must_use]
pub fn value_to_js(value: &Value) -> JsValue {
    match value {
        Value::Null => JsValue::UNDEFINED,
        Value::Bool(b) => JsValue::from_bool(*b),
        Value::Integer(i) => bigint(i128::from(*i)),
        Value::Number(n) => JsValue::from_f64(*n),
        Value::String(s) => JsValue::from_str(s),
        Value::Bytes(bytes) => Uint8Array::from(bytes.as_slice()).into(),
        Value::Array(items) => items.iter().map(value_to_js).collect::<Array>().into(),
        Value::Object(fields) => object_to_js(fields).into(),
        Value::Decimal(d) if d.scale() == 0 => bigint(d.units()),
        Value::Decimal(d) => JsValue::from_str(&d.to_string()),
    }
}

/// Fields as a plain JavaScript object; fields with no value are left out.
#[must_use]
pub fn object_to_js(fields: &BTreeMap<String, Value>) -> Object {
    let object = Object::new();
    for (name, value) in fields {
        if *value != Value::Null {
            set(&object, name, &value_to_js(value));
        }
    }
    object
}

/// A JavaScript value as a core value.
///
/// # Errors
///
/// `invalidValue` for a value with no CairnDB form: a `bigint` beyond 64 bits, a symbol, a
/// function, an invalid `Date`, an object that is not a plain object, an array, a `Uint8Array`
/// or a `Date`, or arrays and objects nested deeper than [`MAX_DEPTH`] (a value that contains
/// itself is one).
pub fn value_from_js(value: &JsValue) -> Result<Value, Error> {
    from_js(value, false, &mut Walk::new())
}

/// A JavaScript value as a core value, in the exact form of `spec/migrations.md` section 3.4: a
/// `number` is a float even when it is whole, so an `integer` or `date` must be a `bigint`, and a
/// `Date` is an integer.
///
/// # Errors
///
/// As [`value_from_js`].
pub fn exact_value_from_js(value: &JsValue) -> Result<Value, Error> {
    from_js(value, true, &mut Walk::new())
}

/// The error for a value nested too deep.
fn too_deep() -> Error {
    invalid(format!(
        "arrays and objects nested more than {MAX_DEPTH} levels deep, or a value that contains itself: flatten it, or remove the reference to itself"
    ))
}

// The JavaScript operations the conversion uses that can throw: on a `Proxy` whose traps throw,
// or a revoked one. Each is called so that it gives the exception back instead of throwing it
// through the core, which would leave the database borrowed and unusable.
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_namespace = Object, js_name = keys)]
    pub(crate) fn object_keys(object: &JsValue) -> Result<Array, JsValue>;
    #[wasm_bindgen(catch, js_namespace = Array, js_name = isArray)]
    fn is_array(value: &JsValue) -> Result<bool, JsValue>;
    /// A `Date`, or a value that claims to be one.
    type MaybeDate;
    #[wasm_bindgen(catch, method, js_name = getTime)]
    fn time_of(date: &MaybeDate) -> Result<f64, JsValue>;
}

/// The error for a value that threw while it was read, such as a `Proxy`.
fn unreadable(_: JsValue) -> Error {
    invalid("a value that throws when it is read, such as a Proxy: give plain values")
}

/// `value` as a core value.
fn from_js(value: &JsValue, exact: bool, walk: &mut Walk) -> Result<Value, Error> {
    walk.count()?;
    if value.is_undefined() || value.is_null() {
        return Ok(Value::Null);
    }
    if let Some(b) = value.as_bool() {
        return Ok(Value::Bool(b));
    }
    if let Some(n) = value.as_f64() {
        return Ok(if exact { Value::Number(n) } else { number(n) });
    }
    if value.is_bigint() {
        let text = value
            .dyn_ref::<BigInt>()
            .and_then(|b| b.to_string(10).ok())
            .map(String::from)
            .unwrap_or_default();
        return text
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| invalid(format!("{text} does not fit 64 bits")));
    }
    if let Some(s) = value.as_string() {
        return Ok(Value::String(s));
    }
    // `isView` reads the value itself, never a Proxy's traps.
    if ArrayBuffer::is_view(value)
        && let Some(bytes) = value.dyn_ref::<Uint8Array>()
    {
        return Ok(Value::Bytes(bytes.to_vec()));
    }
    if let Some(date) = value.dyn_ref::<js_sys::Date>() {
        let ms = date
            .unchecked_ref::<MaybeDate>()
            .time_of()
            .map_err(unreadable)?;
        return if ms.is_finite() {
            // Milliseconds of a valid Date are whole and within ±8.64e15.
            Ok(number(ms))
        } else {
            Err(invalid("an invalid Date"))
        };
    }
    if let Some(length) = array_length(value)? {
        // Refused before any item is read: an array's `length` costs nothing to make large.
        if length as usize > walk.left {
            return Err(too_many());
        }
        walk.enter()?;
        let mut items = Vec::with_capacity(length as usize);
        for index in 0..length {
            let item = Reflect::get_u32(value, index).map_err(unreadable)?;
            items.push(from_js(&item, exact, walk)?);
        }
        walk.depth -= 1;
        return Ok(Value::Array(items));
    }
    if is_plain_object(value)? {
        return fields_from_js(value, exact, walk).map(Value::Object);
    }
    Err(invalid(
        "a value CairnDB cannot store (use strings, numbers, bigints, booleans, Uint8Array, Date, arrays and plain objects)",
    ))
}

/// The length of `value` if it is an array, read without throwing; `None` if it is not one.
fn array_length(value: &JsValue) -> Result<Option<u32>, Error> {
    if !is_array(value).map_err(unreadable)? {
        return Ok(None);
    }
    let length = Reflect::get(value, &JsValue::from_str("length")).map_err(unreadable)?;
    match length.as_f64() {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a whole number from 0 to 2^32 − 1 converts exactly"
        )]
        Some(n) if n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&n) => {
            Ok(Some(n as u32))
        }
        // Only a Proxy gives an array another `length`.
        _ => Err(invalid(
            "an array whose `length` is not an array length, such as a Proxy: give plain values",
        )),
    }
}

/// The items of `value` if it is an array of at most [`MAX_VALUES`] items, read without
/// throwing; `None` if it is not an array.
pub(crate) fn array_items(value: &JsValue) -> Result<Option<Vec<JsValue>>, Error> {
    let Some(length) = array_length(value)? else {
        return Ok(None);
    };
    if length as usize > MAX_VALUES {
        return Err(too_many());
    }
    (0..length)
        .map(|index| Reflect::get_u32(value, index).map_err(unreadable))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Whether `value` is a plain object: made by `{}` or `Object.create(null)`, not a `Map`, a
/// class instance or another built-in, whose contents would be lost.
fn is_plain_object(value: &JsValue) -> Result<bool, Error> {
    if !value.is_object() || value.is_function() || is_array(value).map_err(unreadable)? {
        return Ok(false);
    }
    let prototype = Reflect::get_prototype_of(value).map_err(unreadable)?;
    Ok(prototype.is_null()
        || Reflect::get_prototype_of(&prototype)
            .map_err(unreadable)?
            .is_null())
}

/// The largest whole number a JavaScript number holds exactly: 2^53 − 1.
pub(crate) const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// A float that holds a whole number in the safe range is an integer.
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a whole float within ±(2^53 − 1) converts exactly"
        )]
        return Value::Integer(n as i64);
    }
    Value::Number(n)
}

/// A plain object's own properties as fields. Properties whose value is `undefined` are left
/// out.
///
/// # Errors
///
/// As [`value_from_js`], for any property.
pub fn object_from_js(value: &JsValue) -> Result<BTreeMap<String, Value>, Error> {
    fields_from_js(value, false, &mut Walk::new())
}

/// A plain object's fields.
fn fields_from_js(
    value: &JsValue,
    exact: bool,
    walk: &mut Walk,
) -> Result<BTreeMap<String, Value>, Error> {
    if !is_plain_object(value)? {
        return Err(invalid("expected a plain object"));
    }
    walk.enter()?;
    let mut fields = BTreeMap::new();
    for name in object_keys(value).map_err(unreadable)?.iter() {
        let item = Reflect::get(value, &name).map_err(unreadable)?;
        if item.is_undefined() {
            continue;
        }
        let name = name.as_string().unwrap_or_default();
        let converted =
            from_js(&item, exact, walk).map_err(|e| invalid(format!("{name}: {}", e.message())))?;
        fields.insert(name, converted);
    }
    walk.depth -= 1;
    Ok(fields)
}

/// A write id as `{ device, number }`.
pub(crate) fn write_to_js(write: &WriteId) -> JsValue {
    let object = Object::new();
    set(
        &object,
        "device",
        &JsValue::from_str(&device_hex(&write.device)),
    );
    #[allow(
        clippy::cast_precision_loss,
        reason = "write numbers stay far below 2^53 in practice"
    )]
    set(&object, "number", &JsValue::from_f64(write.number as f64));
    object.into()
}

#[allow(
    clippy::cast_precision_loss,
    reason = "times are milliseconds since 1970, well below 2^53"
)]
pub(crate) fn time_to_js(time: i64) -> JsValue {
    JsValue::from_f64(time as f64)
}

pub(crate) fn author_to_js(author: Option<&String>) -> JsValue {
    author.map_or(JsValue::UNDEFINED, |a| JsValue::from_str(a))
}

/// One version of a field in conflict, or given to a custom rule.
fn version_to_js(version: &Version) -> JsValue {
    let object = Object::new();
    set(&object, "value", &value_to_js(&version.value));
    set(&object, "author", &author_to_js(version.author.as_ref()));
    set(
        &object,
        "device",
        &JsValue::from_str(&device_hex(&version.device)),
    );
    set(&object, "time", &time_to_js(version.time));
    set(&object, "write", &write_to_js(&version.write));
    object.into()
}

/// The versions of a custom rule's input.
pub(crate) fn versions_to_js(versions: &[Version]) -> Array {
    versions.iter().map(version_to_js).collect()
}

/// A record's conflicts: `{ fields: { path: { base, versions, provisional } }, delete }`.
#[must_use]
pub fn conflicts_to_js(conflicts: &Conflicts) -> JsValue {
    let fields = Object::new();
    for (path, conflict) in &conflicts.fields {
        let field = Object::new();
        set(&field, "base", &value_to_js(&conflict.base));
        set(&field, "versions", &versions_to_js(&conflict.versions));
        set(&field, "provisional", &value_to_js(&conflict.provisional));
        set(&fields, path, &field);
    }
    let object = Object::new();
    set(&object, "fields", &fields);
    if let Some(delete) = &conflicts.delete {
        let deletes: Array = delete
            .deletes
            .iter()
            .map(|d| {
                let item = Object::new();
                set(&item, "author", &author_to_js(d.author.as_ref()));
                set(&item, "device", &JsValue::from_str(&device_hex(&d.device)));
                set(&item, "time", &time_to_js(d.time));
                set(&item, "write", &write_to_js(&d.write));
                JsValue::from(item)
            })
            .collect();
        let delete_object = Object::new();
        set(&delete_object, "deletes", &deletes);
        set(&object, "delete", &delete_object);
    }
    object.into()
}

/// A record: `{ key, values, inConflict, conflicts }` (`conflicts` only when in conflict).
#[must_use]
pub fn record_to_js(record: &Record) -> JsValue {
    let object = Object::new();
    set(&object, "key", &JsValue::from_str(&record.key));
    set(&object, "values", &object_to_js(&record.values));
    set(
        &object,
        "inConflict",
        &JsValue::from_bool(record.in_conflict),
    );
    if let Some(conflicts) = &record.conflicts {
        set(&object, "conflicts", &conflicts_to_js(conflicts));
    }
    object.into()
}

/// A record as [`record_to_js`] gives it, read back, in the exact form of
/// [`exact_value_from_js`]: for comparing two results a page was given with
/// [`LiveChange::between`](cairndb::LiveChange::between).
///
/// # Errors
///
/// `invalidValue` if `value` is not a record in that form.
pub(crate) fn record_from_js(value: &JsValue) -> Result<Record, Error> {
    let key = string(value, "key")?;
    let values = fields_from_js(&get(value, "values"), true, &mut Walk::new())?;
    let in_conflict = get(value, "inConflict").as_bool().unwrap_or(false);
    let conflicts = get(value, "conflicts");
    let conflicts = if conflicts.is_undefined() {
        None
    } else {
        Some(conflicts_from_js(&conflicts)?)
    };
    Ok(Record::new(key, values, in_conflict, conflicts))
}

/// A record's conflicts as [`conflicts_to_js`] gives them, read back.
fn conflicts_from_js(value: &JsValue) -> Result<Conflicts, Error> {
    let given = get(value, "fields");
    let mut fields = BTreeMap::new();
    for path in object_keys(&given).map_err(unreadable)?.iter() {
        let path = path.as_string().unwrap_or_default();
        let field = get(&given, &path);
        let versions = list(&get(&field, "versions"), "versions")?
            .iter()
            .map(version_from_js)
            .collect::<Result<Vec<_>, _>>()?;
        let conflict = FieldConflict {
            base: exact_value_from_js(&get(&field, "base"))?,
            versions,
            provisional: exact_value_from_js(&get(&field, "provisional"))?,
        };
        fields.insert(path, conflict);
    }
    let delete = get(value, "delete");
    let delete = if delete.is_undefined() {
        None
    } else {
        let deletes = list(&get(&delete, "deletes"), "deletes")?
            .iter()
            .map(|d| {
                Ok(Deletion {
                    author: get(d, "author").as_string(),
                    device: device_from_hex(&string(d, "device")?)?,
                    time: time_from_js(d)?,
                    write: write_from_js(&get(d, "write"))?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Some(DeleteConflict { deletes })
    };
    Ok(Conflicts { fields, delete })
}

/// One version of a field in conflict, read back.
fn version_from_js(value: &JsValue) -> Result<Version, Error> {
    Ok(Version {
        value: exact_value_from_js(&get(value, "value"))?,
        author: get(value, "author").as_string(),
        device: device_from_hex(&string(value, "device")?)?,
        time: time_from_js(value)?,
        write: write_from_js(&get(value, "write"))?,
    })
}

/// A write id `{ device, number }`, read back.
pub(crate) fn write_from_js(value: &JsValue) -> Result<WriteId, Error> {
    Ok(WriteId {
        device: device_from_hex(&string(value, "device")?)?,
        number: whole(&get(value, "number"), "number")?,
    })
}

/// The `time` of `value`: whole milliseconds since 1970.
fn time_from_js(value: &JsValue) -> Result<i64, Error> {
    let time = get(value, "time")
        .as_f64()
        .filter(|t| t.fract() == 0.0 && t.abs() <= MAX_SAFE_INTEGER)
        .ok_or_else(|| invalid("`time` must be whole milliseconds"))?;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a whole float within ±(2^53 − 1) converts exactly"
    )]
    Ok(time as i64)
}

/// The items of the array `value`, the property `name` of a record read back.
fn list(value: &JsValue, name: &str) -> Result<Vec<JsValue>, Error> {
    array_items(value)?.ok_or_else(|| invalid(format!("`{name}` must be an array")))
}

/// Records as an array.
#[must_use]
pub fn records_to_js(records: &[Record]) -> Array {
    records.iter().map(record_to_js).collect()
}

/// A record's history.
#[must_use]
pub fn history_to_js(entries: &[HistoryEntry]) -> Array {
    entries
        .iter()
        .map(|entry| {
            let object = Object::new();
            set(&object, "write", &write_to_js(&entry.write));
            set(&object, "kind", &JsValue::from_str(entry.kind.name()));
            set(&object, "author", &author_to_js(entry.author.as_ref()));
            set(
                &object,
                "device",
                &JsValue::from_str(&device_hex(&entry.device)),
            );
            set(&object, "time", &time_to_js(entry.time));
            let changes = Object::new();
            for (path, change) in &entry.changes {
                let item = Object::new();
                set(&item, "op", &JsValue::from_str(change.op()));
                set(&item, "value", &value_to_js(change.value()));
                set(&changes, path, &item);
            }
            set(&object, "changes", &changes);
            #[cfg(feature = "encryption")]
            if !entry.attachments.is_empty() {
                let attachments = Object::new();
                for (id, put) in &entry.attachments {
                    let info = put.as_ref().map_or(JsValue::NULL, |info| {
                        crate::attachments::info_to_js(info).into()
                    });
                    define(&attachments, id, &info);
                }
                set(&object, "attachments", &attachments);
            }
            JsValue::from(object)
        })
        .collect()
}

/// JSON as JavaScript reads it: numbers, strings, booleans, `null`, arrays and plain objects.
#[must_use]
pub fn json_to_js(json: &serde_json::Value) -> JsValue {
    use serde_json::Value as JsonValue;
    match json {
        JsonValue::Null => JsValue::NULL,
        JsonValue::Bool(b) => JsValue::from_bool(*b),
        JsonValue::Number(n) => n.as_f64().map_or(JsValue::NULL, JsValue::from_f64),
        JsonValue::String(s) => JsValue::from_str(s),
        JsonValue::Array(items) => items.iter().map(json_to_js).collect::<Array>().into(),
        JsonValue::Object(fields) => {
            let object = Object::new();
            for (name, value) in fields {
                set(&object, name, &json_to_js(value));
            }
            object.into()
        }
    }
}

/// A count, write number or file offset as a JavaScript number.
#[allow(
    clippy::cast_precision_loss,
    reason = "counts, write numbers and file offsets stay far below 2^53"
)]
pub(crate) fn float(n: u64) -> f64 {
    n as f64
}

/// A length or index as a JavaScript number.
pub(crate) fn usize_float(n: usize) -> f64 {
    float(u64::try_from(n).unwrap_or(u64::MAX))
}

/// A whole, non-negative JavaScript number as `u64`.
pub(crate) fn whole(value: &JsValue, what: &str) -> Result<u64, Error> {
    let n = value
        .as_f64()
        .ok_or_else(|| invalid(format!("{what} must be a number")))?;
    if n.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER).contains(&n) {
        return Err(invalid(format!("{what} must be a whole number from 0")));
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked to be whole and within 0..2^53"
    )]
    Ok(n as u64)
}

/// The string property `name` of `value`.
pub(crate) fn string(value: &JsValue, name: &str) -> Result<String, Error> {
    get(value, name)
        .as_string()
        .ok_or_else(|| invalid(format!("`{name}` must be a string")))
}
