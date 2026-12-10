//! Values as the app gives and reads them.

use std::collections::BTreeMap;
use std::fmt;

/// A value of a field, as the app writes and reads it.
///
/// Records are maps from field name to value, with nested objects as [`Value::Object`].
/// [`Value::Null`] means "no value": an update that writes it unsets a field, and an insert
/// that gives it is the same as one that leaves the field out, so the field gets its default.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// No value.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A whole number: an `integer` or a `date` (milliseconds since 1970-01-01T00:00:00Z). Also
    /// accepted for `number` fields when the float holds it exactly, and for counters.
    Integer(i64),
    /// A finite 64-bit float. Also accepted for `integer` and `date` fields when it is whole.
    Number(f64),
    /// Unicode text. Also accepted as a decimal amount for counters (`"12.50"`).
    String(String),
    /// Binary data.
    Bytes(Vec<u8>),
    /// A list: an `array` field, or a set.
    Array(Vec<Value>),
    /// Nested fields.
    Object(BTreeMap<String, Value>),
    /// An exact decimal: how counters are read, and one way to write them.
    Decimal(Decimal),
}

impl Value {
    /// Converts JSON without a schema: whole numbers that fit 64 bits become
    /// [`Value::Integer`], other numbers [`Value::Number`], `null` becomes [`Value::Null`].
    ///
    /// A whole number beyond 64 bits is never rounded (`spec/data-model.md` section 6.2): one
    /// that a 64-bit float holds exactly becomes that [`Value::Number`]; any other becomes a
    /// [`Value::Decimal`] with scale 0, which every field type refuses (or a NaN, refused too,
    /// beyond 128 bits).
    #[must_use]
    pub fn from_json(json: &serde_json::Value) -> Self {
        match json {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return Self::Integer(i);
                }
                let text = n.to_string();
                let float = n.as_f64().unwrap_or(f64::NAN);
                if text.contains(['.', 'e', 'E']) {
                    return Self::Number(float);
                }
                // A whole number beyond 64 bits, as written: exact as a float, or refused.
                if float.is_finite() && format!("{float:.0}") == text {
                    return Self::Number(float);
                }
                match text.parse::<i128>() {
                    Ok(units) => Self::Decimal(Decimal { units, scale: 0 }),
                    Err(_) => Self::Number(f64::NAN),
                }
            }
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Array(items) => {
                Self::Array(items.iter().map(Self::from_json).collect())
            }
            serde_json::Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<Decimal> for Value {
    fn from(value: Decimal) -> Self {
        Self::Decimal(value)
    }
}

/// An exact decimal number: `units` × 10^−`scale`. A counter with scale 2 holding 12.50 reads as
/// `Decimal { units: 1250, scale: 2 }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Decimal {
    units: i128,
    scale: u8,
}

impl Decimal {
    /// The largest scale a counter can have.
    pub const MAX_SCALE: u8 = 9;

    /// The decimal `units` × 10^−`scale`. `None` if `scale` is above 9.
    #[must_use]
    pub fn new(units: i128, scale: u8) -> Option<Self> {
        (scale <= Self::MAX_SCALE).then_some(Self { units, scale })
    }

    /// Reads a decimal written as `-?[0-9]+(\.[0-9]{1,9})?`, such as `"-12.50"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (negative, body) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (whole, fraction) = match body.split_once('.') {
            Some((w, f)) => (w, Some(f)),
            None => (body, None),
        };
        if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let fraction = fraction.unwrap_or("");
        if body.contains('.') && fraction.is_empty() {
            return None;
        }
        if fraction.len() > usize::from(Self::MAX_SCALE)
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let mut units: i128 = 0;
        for b in whole.bytes().chain(fraction.bytes()) {
            units = units.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
        }
        let scale = u8::try_from(fraction.len()).ok()?;
        Some(Self {
            units: if negative { -units } else { units },
            scale,
        })
    }

    /// The whole number of units of 10^−scale.
    #[must_use]
    pub fn units(self) -> i128 {
        self.units
    }

    /// The number of decimal places.
    #[must_use]
    pub fn scale(self) -> u8 {
        self.scale
    }

    /// The same number in units of 10^−`scale`, if that is exact and fits.
    #[must_use]
    pub fn rescale(self, scale: u8) -> Option<i128> {
        if scale >= self.scale {
            let factor = 10i128.checked_pow(u32::from(scale - self.scale))?;
            self.units.checked_mul(factor)
        } else {
            let factor = 10i128.pow(u32::from(self.scale - scale));
            (self.units % factor == 0).then_some(self.units / factor)
        }
    }
}

impl fmt::Display for Decimal {
    /// Writes the decimal with exactly `scale` decimal places, such as `-12.50`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.units < 0 { "-" } else { "" };
        let magnitude = self.units.unsigned_abs();
        if self.scale == 0 {
            return write!(f, "{sign}{magnitude}");
        }
        let factor = 10u128.pow(u32::from(self.scale));
        write!(
            f,
            "{sign}{}.{:0width$}",
            magnitude / factor,
            magnitude % factor,
            width = usize::from(self.scale)
        )
    }
}

/// A record as read: its primary key and the values of its fields that have one.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Record {
    /// The primary key.
    pub key: String,
    /// Every field that has a value, by name, nested objects as [`Value::Object`]. The primary
    /// key field is included. Counters and sets always have a value.
    pub values: BTreeMap<String, Value>,
    /// Whether the record is in conflict: a field has an open conflict, or the record has a
    /// delete conflict.
    pub in_conflict: bool,
    /// The record's open conflicts, when it is in conflict (`spec/query.md` section 9);
    /// `None` otherwise. With `select`, the field conflicts of every field are still listed.
    pub conflicts: Option<crate::merge::conflicts::Conflicts>,
}

impl Record {
    /// A record from its parts, for a binding that reads back a record it was given, to compare
    /// two results with [`LiveChange::between`](crate::LiveChange::between).
    #[must_use]
    pub fn new(
        key: String,
        values: BTreeMap<String, Value>,
        in_conflict: bool,
        conflicts: Option<crate::merge::conflicts::Conflicts>,
    ) -> Self {
        Self {
            key,
            values,
            in_conflict,
            conflicts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_parse_and_print_exactly() {
        let d = Decimal::parse("-12.50").unwrap();
        assert_eq!((d.units(), d.scale()), (-1250, 2));
        assert_eq!(d.to_string(), "-12.50");
        assert_eq!(Decimal::parse("7").unwrap().to_string(), "7");
        assert_eq!(Decimal::new(5, 3).unwrap().to_string(), "0.005");
        assert_eq!(Decimal::new(-5, 1).unwrap().to_string(), "-0.5");
        for bad in [
            "",
            "-",
            "1.",
            ".5",
            "1.2.3",
            "+1",
            "1e5",
            "0.1234567890",
            " 1",
        ] {
            assert_eq!(Decimal::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn whole_json_numbers_beyond_64_bits_stay_exact() {
        let exact: serde_json::Value = serde_json::from_str("9223372036854775808").unwrap();
        assert_eq!(
            Value::from_json(&exact),
            Value::Number(9_223_372_036_854_775_808.0)
        );
        let inexact: serde_json::Value = serde_json::from_str("18446744073709551617").unwrap();
        assert_eq!(
            Value::from_json(&inexact),
            Value::Decimal(Decimal::new(18_446_744_073_709_551_617, 0).unwrap())
        );
        let huge: serde_json::Value =
            serde_json::from_str("1000000000000000000000000000000000000000001").unwrap();
        assert!(matches!(Value::from_json(&huge), Value::Number(n) if n.is_nan()));
        let max: serde_json::Value = serde_json::from_str("9223372036854775807").unwrap();
        assert_eq!(Value::from_json(&max), Value::Integer(i64::MAX));
    }

    #[test]
    fn rescale_refuses_lost_digits() {
        let d = Decimal::parse("1.25").unwrap();
        assert_eq!(d.rescale(4), Some(12_500));
        assert_eq!(d.rescale(1), None);
        assert_eq!(Decimal::parse("1.20").unwrap().rescale(1), Some(12));
    }
}
