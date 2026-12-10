//! Values checked against their field's type: what is written to the log (CBOR), to record
//! columns (SQLite values) and to stored schemas (canonical JSON).

use std::cmp::Ordering;

use rusqlite::types::Value as SqlValue;

use crate::encoding::cbor::{Encoder, Item};
use crate::encoding::json::{Json, base64, base64_decode};
use crate::error::{ErrorKind, Result, err};
use crate::schema::{FieldDef, FieldType, ItemType, Rule};
use crate::value::{Decimal, Value};

/// The most bytes a string or a byte value can hold: 1 MiB.
pub const MAX_VALUE_BYTES: usize = 1 << 20;

/// The most bytes a primary key can hold.
pub const MAX_KEY_BYTES: usize = 512;

/// A value that fits its field's type.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldValue {
    /// `string`.
    Str(String),
    /// `number`: finite, never `-0`.
    Num(f64),
    /// `integer` or `date`.
    Int(i64),
    /// `boolean`.
    Bool(bool),
    /// `bytes`.
    Bytes(Vec<u8>),
    /// `array`; for a set, in set order without repeats.
    Array(Vec<FieldValue>),
}

impl FieldValue {
    /// Writes the value in the log's encoding (`spec/storage.md` section 6.1).
    pub fn encode(&self, e: &mut Encoder) {
        match self {
            Self::Str(s) => e.text(s),
            Self::Num(n) => e.float(*n),
            Self::Int(i) => e.integer(*i),
            Self::Bool(b) => e.bool(*b),
            Self::Bytes(b) => e.bytes(b),
            Self::Array(items) => {
                e.array(items.len());
                for item in items {
                    item.encode(e);
                }
            }
        }
    }

    /// The value's log encoding as bytes.
    pub fn to_cbor(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode(&mut e);
        e.into_bytes()
    }

    /// The value in canonical JSON (`spec/storage.md` section 6.3).
    pub fn to_json(&self) -> Json {
        match self {
            Self::Str(s) => Json::Str(s.clone()),
            Self::Num(n) => Json::Float(*n),
            Self::Int(i) => Json::Int(i128::from(*i)),
            Self::Bool(b) => Json::Bool(*b),
            Self::Bytes(b) => Json::Str(base64(b)),
            Self::Array(items) => Json::Array(items.iter().map(Self::to_json).collect()),
        }
    }

    /// The value of the record column (`spec/storage.md` section 6.2).
    pub fn to_sql(&self) -> SqlValue {
        match self {
            Self::Str(s) => SqlValue::Text(s.clone()),
            Self::Num(n) => SqlValue::Real(*n),
            Self::Int(i) => SqlValue::Integer(*i),
            Self::Bool(b) => SqlValue::Integer(i64::from(*b)),
            Self::Bytes(b) => SqlValue::Blob(b.clone()),
            Self::Array(_) => SqlValue::Text(self.to_json().to_canonical()),
        }
    }

    /// The set order of two items: strings by UTF-8 bytes, integers by value
    /// (`spec/data-model.md` section 6.4).
    pub fn set_order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Str(a), Self::Str(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            _ => Ordering::Equal,
        }
    }
}

/// Checks a primary key: 1 to 512 bytes of UTF-8, without U+0000.
pub fn check_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return err(
            ErrorKind::InvalidValue,
            format!("a primary key must be 1 to {MAX_KEY_BYTES} bytes"),
        );
    }
    if key.contains('\0') {
        return err(
            ErrorKind::InvalidValue,
            "a primary key must not hold U+0000",
        );
    }
    Ok(())
}

fn check_string(s: &str, path: &str) -> Result<()> {
    if s.len() > MAX_VALUE_BYTES {
        return err(
            ErrorKind::InvalidValue,
            format!("{path}: a string holds at most 1 MiB"),
        );
    }
    if s.contains('\0') {
        return err(
            ErrorKind::InvalidValue,
            format!("{path}: a string must not hold U+0000"),
        );
    }
    Ok(())
}

/// The float that holds `i` exactly, if there is one.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "the casts may round; converting back tells whether they did"
)]
fn exact_float(i: i64) -> Option<f64> {
    let f = i as f64;
    (f as i128 == i128::from(i)).then_some(f)
}

/// The 64-bit integer equal to `f`, if `f` is whole and in range.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the float is whole and within the range of 64-bit integers"
)]
pub(crate) fn exact_integer(f: f64) -> Option<i64> {
    // 2^63 as a float; every whole float below it in magnitude fits.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    (f.is_finite() && f.fract() == 0.0 && (-LIMIT..LIMIT).contains(&f)).then_some(f as i64)
}

/// Checks a value of one item or scalar type and converts it.
fn scalar(value: &Value, ty: ItemType, path: &str) -> Result<FieldValue> {
    let wrong = || {
        err(
            ErrorKind::InvalidValue,
            format!("{path}: expected {}", ty.name()),
        )
    };
    match (ty, value) {
        (ItemType::String, Value::String(s)) => {
            check_string(s, path)?;
            Ok(FieldValue::Str(s.clone()))
        }
        (ItemType::Number, Value::Number(n)) => {
            if !n.is_finite() {
                return err(
                    ErrorKind::InvalidValue,
                    format!("{path}: a number must be finite"),
                );
            }
            Ok(FieldValue::Num(if *n == 0.0 { 0.0 } else { *n }))
        }
        (ItemType::Number, Value::Integer(i)) => match exact_float(*i) {
            Some(f) => Ok(FieldValue::Num(f)),
            None => err(
                ErrorKind::InvalidValue,
                format!("{path}: {i} has no exact 64-bit float"),
            ),
        },
        (ItemType::Number, Value::Decimal(d)) if d.scale() == 0 => err(
            ErrorKind::InvalidValue,
            format!("{path}: {} has no exact 64-bit float", d.units()),
        ),
        (ItemType::Integer | ItemType::Date, Value::Integer(i)) => Ok(FieldValue::Int(*i)),
        (ItemType::Integer | ItemType::Date, Value::Number(n)) => match exact_integer(*n) {
            Some(i) => Ok(FieldValue::Int(i)),
            None => wrong(),
        },
        (ItemType::Boolean, Value::Bool(b)) => Ok(FieldValue::Bool(*b)),
        (ItemType::Bytes, Value::Bytes(b)) => {
            if b.len() > MAX_VALUE_BYTES {
                return err(
                    ErrorKind::InvalidValue,
                    format!("{path}: bytes hold at most 1 MiB"),
                );
            }
            Ok(FieldValue::Bytes(b.clone()))
        }
        _ => wrong(),
    }
}

/// Checks the value of a value field (not a counter, not an object) and converts it. Sets come
/// out in set order without repeats. `Value::Null` is not accepted here.
pub fn coerce(value: &Value, field: &FieldDef, path: &str) -> Result<FieldValue> {
    if let Some(item) = field.ty.scalar() {
        return scalar(value, item, path);
    }
    match (field.ty, value) {
        (FieldType::Array, Value::Array(items)) => {
            let item_type = field.items.unwrap_or(ItemType::String);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(scalar(item, item_type, path)?);
            }
            if field.rule == Some(Rule::Set) {
                sort_set(&mut out);
            }
            Ok(FieldValue::Array(out))
        }
        _ => err(
            ErrorKind::InvalidValue,
            format!("{path}: expected {}", field.ty.name()),
        ),
    }
}

/// Puts set items in set order and drops repeats.
pub fn sort_set(items: &mut Vec<FieldValue>) {
    items.sort_by(FieldValue::set_order);
    items.dedup_by(|a, b| a.set_order(b) == Ordering::Equal);
}

/// Checks one item for a set field (`setAdd`, `setRemove`).
pub fn coerce_set_item(value: &Value, field: &FieldDef, path: &str) -> Result<FieldValue> {
    scalar(value, field.items.unwrap_or(ItemType::String), path)
}

/// The amount of a counter in units of its scale. Integers are whole amounts; strings and
/// decimals may have up to `scale` decimal places. The amount must fit 64 bits.
pub fn counter_units(value: &Value, scale: u8, path: &str) -> Result<i64> {
    let decimal = match value {
        Value::Integer(i) => Decimal::new(i128::from(*i), 0),
        Value::String(s) => Decimal::parse(s),
        Value::Decimal(d) => Some(*d),
        Value::Number(n) => exact_integer(*n).and_then(|i| Decimal::new(i128::from(i), 0)),
        _ => None,
    };
    let Some(decimal) = decimal else {
        return err(
            ErrorKind::InvalidValue,
            format!("{path}: expected a counter amount"),
        );
    };
    if decimal.scale() > scale {
        return err(
            ErrorKind::InvalidValue,
            format!("{path}: an amount has at most {scale} decimal places"),
        );
    }
    let units = decimal.rescale(scale).and_then(|u| i64::try_from(u).ok());
    units.ok_or_else(|| {
        crate::error::Error::new(
            ErrorKind::InvalidValue,
            format!("{path}: a counter amount must fit 64 bits"),
        )
    })
}

/// A counter total as 16 ordered bytes: 128-bit two's complement, most significant byte first,
/// first bit flipped (`spec/storage.md` section 6.4).
pub fn total_bytes(total: i128) -> Vec<u8> {
    let mut bytes = total.to_be_bytes();
    bytes[0] ^= 0x80;
    bytes.to_vec()
}

/// Reads a counter total written by [`total_bytes`].
pub fn total_from_bytes(bytes: &[u8]) -> Option<i128> {
    let mut array: [u8; 16] = bytes.try_into().ok()?;
    array[0] ^= 0x80;
    Some(i128::from_be_bytes(array))
}

/// Reads a log value of a value field back: the inverse of [`FieldValue::encode`]. `None` for
/// `null`.
pub fn decode_field(item: &Item, field: &FieldDef) -> Option<FieldValue> {
    fn scalar(item: &Item, ty: ItemType) -> Option<FieldValue> {
        Some(match (ty, item) {
            (ItemType::String, Item::Text(s)) => FieldValue::Str(s.clone()),
            (ItemType::Number, Item::Float(f)) => FieldValue::Num(*f),
            (ItemType::Integer | ItemType::Date, _) => FieldValue::Int(item.as_i64()?),
            (ItemType::Boolean, Item::Bool(b)) => FieldValue::Bool(*b),
            (ItemType::Bytes, Item::Bytes(b)) => FieldValue::Bytes(b.clone()),
            _ => return None,
        })
    }
    if matches!(item, Item::Null) {
        return None;
    }
    if let Some(ty) = field.ty.scalar() {
        return scalar(item, ty);
    }
    match item {
        Item::Array(items) => {
            let ty = field.items?;
            items
                .iter()
                .map(|i| scalar(i, ty))
                .collect::<Option<Vec<_>>>()
                .map(FieldValue::Array)
        }
        _ => None,
    }
}

/// Reads a record column back as the app's value.
pub fn column_to_value(sql: &SqlValue, field: &FieldDef) -> Option<Value> {
    Some(match (field.ty, sql) {
        (FieldType::String, SqlValue::Text(s)) => Value::String(s.clone()),
        (FieldType::Number, SqlValue::Real(n)) => Value::Number(*n),
        (FieldType::Integer | FieldType::Date, SqlValue::Integer(i)) => Value::Integer(*i),
        (FieldType::Boolean, SqlValue::Integer(i)) => Value::Bool(*i != 0),
        (FieldType::Bytes, SqlValue::Blob(b)) => Value::Bytes(b.clone()),
        (FieldType::Counter, SqlValue::Blob(b)) => {
            Value::Decimal(Decimal::new(total_from_bytes(b)?, field.scale)?)
        }
        (FieldType::Array, SqlValue::Text(text)) => {
            let items: Vec<serde_json::Value> = serde_json::from_str(text).ok()?;
            let ty = field.items?;
            Value::Array(
                items
                    .iter()
                    .map(|i| json_item(i, ty))
                    .collect::<Option<Vec<_>>>()?,
            )
        }
        _ => return None,
    })
}

fn json_item(json: &serde_json::Value, ty: ItemType) -> Option<Value> {
    Some(match ty {
        ItemType::String => Value::String(json.as_str()?.to_owned()),
        ItemType::Number => Value::Number(json.as_f64()?),
        ItemType::Integer | ItemType::Date => Value::Integer(json.as_i64()?),
        ItemType::Boolean => Value::Bool(json.as_bool()?),
        ItemType::Bytes => Value::Bytes(base64_decode(json.as_str()?)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_totals_sort_as_bytes() {
        let totals = [
            i128::MIN,
            -1_000_000,
            -1,
            0,
            1,
            1250,
            i128::from(i64::MAX) + 1,
            i128::MAX,
        ];
        let bytes: Vec<_> = totals.iter().map(|&t| total_bytes(t)).collect();
        assert!(bytes.windows(2).all(|w| w[0] < w[1]));
        for (&t, b) in totals.iter().zip(&bytes) {
            assert_eq!(total_from_bytes(b), Some(t));
        }
        assert_eq!(
            total_bytes(0),
            [0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn whole_numbers_cross_between_number_and_integer_only_exactly() {
        assert_eq!(exact_float(1 << 53), Some(9_007_199_254_740_992.0));
        assert_eq!(exact_float((1 << 53) + 1), None);
        assert_eq!(exact_float(i64::MAX), None);
        assert_eq!(exact_integer(9_223_372_036_854_775_808.0), None);
        assert_eq!(exact_integer(-9_223_372_036_854_775_808.0), Some(i64::MIN));
        assert_eq!(exact_integer(1.5), None);
    }

    #[test]
    fn counter_amounts_respect_the_scale() {
        assert_eq!(counter_units(&Value::from("12.5"), 2, "c"), Ok(1250));
        assert_eq!(counter_units(&Value::Integer(3), 2, "c"), Ok(300));
        assert_eq!(
            counter_units(&Value::from("1.230"), 2, "c")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidValue
        );
        assert_eq!(
            counter_units(&Value::from("1.235"), 2, "c")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidValue
        );
        assert_eq!(
            counter_units(&Value::Integer(i64::MAX), 1, "c")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidValue
        );
        assert_eq!(
            counter_units(&Value::Bool(true), 0, "c")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidValue
        );
    }
}
