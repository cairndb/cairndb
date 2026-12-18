//! Deterministic CBOR ([RFC 8949 section 4.2.1](https://www.rfc-editor.org/rfc/rfc8949#section-4.2.1)),
//! the encoding of values in the change log (`spec/storage.md` section 6.1).
//!
//! Every value has exactly one encoding: shortest integers and lengths, definite lengths, map
//! keys in order of their encoded bytes, no tags, and floats in the shortest of 16, 32 or 64 bits
//! that holds them exactly. So two values are equal if and only if their encodings are equal.
//! The decoder accepts only that form.

use std::fmt;

/// One decoded CBOR data item, limited to what the change log uses.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// An unsigned integer (major type 0).
    Unsigned(u64),
    /// A negative integer −1 − n (major type 1), holding n.
    Negative(u64),
    /// A byte string.
    Bytes(Vec<u8>),
    /// A text string, valid UTF-8.
    Text(String),
    /// An array.
    Array(Vec<Item>),
    /// A map, keys in their deterministic order.
    Map(Vec<(Item, Item)>),
    /// `false` or `true`.
    Bool(bool),
    /// `null`.
    Null,
    /// A float, finite or not, never `-0`.
    Float(f64),
}

impl Item {
    /// The item as a signed 64-bit integer, if it is an integer that fits.
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Unsigned(n) => i64::try_from(n).ok(),
            Self::Negative(n) => i64::try_from(n).ok().map(|n| -1 - n),
            _ => None,
        }
    }
}

/// A CBOR encoder writing into a byte vector.
#[derive(Default)]
pub struct Encoder {
    out: Vec<u8>,
}

impl Encoder {
    /// A new, empty encoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// The bytes written so far.
    pub fn into_bytes(self) -> Vec<u8> {
        self.out
    }

    fn head(&mut self, major: u8, n: u64) {
        let major = major << 5;
        if n < 24 {
            self.out.push(major | u8::try_from(n).unwrap_or(0));
        } else if let Ok(n) = u8::try_from(n) {
            self.out.push(major | 0x18);
            self.out.push(n);
        } else if let Ok(n) = u16::try_from(n) {
            self.out.push(major | 0x19);
            self.out.extend_from_slice(&n.to_be_bytes());
        } else if let Ok(n) = u32::try_from(n) {
            self.out.push(major | 0x1a);
            self.out.extend_from_slice(&n.to_be_bytes());
        } else {
            self.out.push(major | 0x1b);
            self.out.extend_from_slice(&n.to_be_bytes());
        }
    }

    /// Writes an unsigned integer.
    pub fn unsigned(&mut self, n: u64) {
        self.head(0, n);
    }

    /// Writes a signed integer.
    pub fn integer(&mut self, n: i64) {
        if n >= 0 {
            self.head(0, n.unsigned_abs());
        } else {
            self.head(1, (-1 - n).unsigned_abs());
        }
    }

    /// Writes a byte string.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.head(2, bytes.len() as u64);
        self.out.extend_from_slice(bytes);
    }

    /// Writes a text string.
    pub fn text(&mut self, text: &str) {
        self.head(3, text.len() as u64);
        self.out.extend_from_slice(text.as_bytes());
    }

    /// Starts an array of `len` items; the caller writes the items next.
    pub fn array(&mut self, len: usize) {
        self.head(4, len as u64);
    }

    /// Starts a map of `len` pairs; the caller writes the keys and values next, keys in order.
    pub fn map(&mut self, len: usize) {
        self.head(5, len as u64);
    }

    /// Writes `false` or `true`.
    pub fn bool(&mut self, value: bool) {
        self.out.push(if value { 0xf5 } else { 0xf4 });
    }

    /// Writes `null`.
    pub fn null(&mut self) {
        self.out.push(0xf6);
    }

    /// Writes a finite float in its shortest exact form; `-0` is written as `0`.
    pub fn float(&mut self, value: f64) {
        let value = if value == 0.0 { 0.0 } else { value };
        if let Some(half) = f64_to_f16_exact(value) {
            self.out.push(0xf9);
            self.out.extend_from_slice(&half.to_be_bytes());
        } else if let Some(single) = f64_to_f32_exact(value) {
            self.out.push(0xfa);
            self.out.extend_from_slice(&single.to_bits().to_be_bytes());
        } else {
            self.out.push(0xfb);
            self.out.extend_from_slice(&value.to_bits().to_be_bytes());
        }
    }

    /// Writes bytes that already are one encoded data item.
    pub fn raw(&mut self, item: &[u8]) {
        self.out.extend_from_slice(item);
    }
}

/// The single-precision float equal to `value`, if single precision holds it exactly.
#[expect(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "the cast may round; comparing back to the exact value tells whether it did"
)]
fn f64_to_f32_exact(value: f64) -> Option<f32> {
    let single = value as f32;
    (single.is_finite() && f64::from(single) == value).then_some(single)
}

/// The half-precision bits of `value`, if half precision holds it exactly.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    reason = "the bits are taken from a finite float whose range is checked first; zero is \
              compared exactly on purpose"
)]
fn f64_to_f16_exact(value: f64) -> Option<u16> {
    if !value.is_finite() {
        return None;
    }
    let sign: u16 = if value.is_sign_negative() { 0x8000 } else { 0 };
    let magnitude = value.abs();
    if magnitude == 0.0 {
        return Some(sign);
    }
    let bits = magnitude.to_bits();
    let exponent = i64::from(u16::try_from((bits >> 52) & 0x7ff).unwrap_or(0)) - 1023;
    let mantissa = bits & ((1 << 52) - 1);
    let half = if exponent >= -14 {
        // Normal half: 10 mantissa bits, exponent from -14 to 15.
        if exponent > 15 || mantissa & ((1 << 42) - 1) != 0 {
            return None;
        }
        sign | (((exponent + 15) as u16) << 10) | ((mantissa >> 42) as u16)
    } else {
        // Subnormal half: a multiple of 2^-24 below 2^-14.
        let units = magnitude * f64::from(1u32 << 24);
        if units.fract() != 0.0 || units < 1.0 || units >= 1024.0 {
            return None;
        }
        sign | (units as u16)
    };
    (f16_to_f64(half) == value).then_some(half)
}

/// The value of half-precision bits.
fn f16_to_f64(half: u16) -> f64 {
    let sign = if half & 0x8000 == 0 { 1.0 } else { -1.0 };
    let exponent = i32::from((half >> 10) & 0x1f);
    let mantissa = f64::from(half & 0x3ff);
    let magnitude = match exponent {
        0 => mantissa * 2f64.powi(-24),
        31 => {
            if mantissa == 0.0 {
                f64::INFINITY
            } else {
                f64::NAN
            }
        }
        _ => (1.0 + mantissa / 1024.0) * 2f64.powi(exponent - 15),
    };
    sign * magnitude
}

/// Why bytes are not deterministic CBOR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError(pub &'static str);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Decodes exactly one data item in deterministic CBOR, with nothing after it.
pub fn decode(bytes: &[u8]) -> Result<Item, DecodeError> {
    let mut decoder = Decoder { bytes, at: 0 };
    let item = decoder.item(0)?;
    if decoder.at != bytes.len() {
        return Err(DecodeError("bytes after the data item"));
    }
    Ok(item)
}

/// Nesting deeper than this is refused, so that hostile input cannot exhaust the stack.
const MAX_DEPTH: usize = 64;

/// The most items an array or map reserves room for before they are read. The count an input
/// declares is only a claim: reserving by it would let a small hostile input, with a large count
/// at each of [`MAX_DEPTH`] levels, take gigabytes before it is refused. Beyond this, the vector
/// grows as items actually arrive.
const RESERVE_LIMIT: usize = 64;

struct Decoder<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Decoder<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], DecodeError> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or(DecodeError("data item cut short"))?;
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn argument(&mut self, info: u8) -> Result<u64, DecodeError> {
        let (n, least) = match info {
            0..=23 => return Ok(u64::from(info)),
            24 => (u64::from(self.take(1)?[0]), 24),
            25 => (u64::from(u16::from_be_bytes(self.fixed()?)), 0x100),
            26 => (u64::from(u32::from_be_bytes(self.fixed()?)), 0x1_0000),
            27 => (u64::from_be_bytes(self.fixed()?), 0x1_0000_0000),
            31 => return Err(DecodeError("indefinite length")),
            _ => return Err(DecodeError("reserved additional information")),
        };
        if n < least {
            return Err(DecodeError("integer or length not in its shortest form"));
        }
        Ok(n)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn length(&mut self, info: u8) -> Result<usize, DecodeError> {
        let n = self.argument(info)?;
        let n = usize::try_from(n).map_err(|_| DecodeError("length too large"))?;
        if n > self.bytes.len() - self.at {
            return Err(DecodeError("data item cut short"));
        }
        Ok(n)
    }

    fn item(&mut self, depth: usize) -> Result<Item, DecodeError> {
        if depth > MAX_DEPTH {
            return Err(DecodeError("nested too deeply"));
        }
        let initial = self.take(1)?[0];
        let (major, info) = (initial >> 5, initial & 0x1f);
        match major {
            0 => Ok(Item::Unsigned(self.argument(info)?)),
            1 => Ok(Item::Negative(self.argument(info)?)),
            2 => {
                let n = self.length(info)?;
                Ok(Item::Bytes(self.take(n)?.to_vec()))
            }
            3 => {
                let n = self.length(info)?;
                let text = std::str::from_utf8(self.take(n)?)
                    .map_err(|_| DecodeError("text string is not valid UTF-8"))?;
                Ok(Item::Text(text.to_owned()))
            }
            4 => {
                let n = self.length(info)?;
                let mut items = Vec::with_capacity(n.min(RESERVE_LIMIT));
                for _ in 0..n {
                    items.push(self.item(depth + 1)?);
                }
                Ok(Item::Array(items))
            }
            5 => {
                let n = self.length(info)?;
                let mut pairs = Vec::with_capacity(n.min(RESERVE_LIMIT));
                let mut previous: Option<&[u8]> = None;
                for _ in 0..n {
                    let start = self.at;
                    let key = self.item(depth + 1)?;
                    let key_bytes = &self.bytes[start..self.at];
                    if previous.is_some_and(|p| p >= key_bytes) {
                        return Err(DecodeError("map keys out of order or repeated"));
                    }
                    previous = Some(key_bytes);
                    let value = self.item(depth + 1)?;
                    pairs.push((key, value));
                }
                Ok(Item::Map(pairs))
            }
            6 => Err(DecodeError("tags are not allowed")),
            _ => self.simple(info),
        }
    }

    fn simple(&mut self, info: u8) -> Result<Item, DecodeError> {
        let value = match info {
            20 => return Ok(Item::Bool(false)),
            21 => return Ok(Item::Bool(true)),
            22 => return Ok(Item::Null),
            25 => f16_to_f64(u16::from_be_bytes(self.fixed()?)),
            26 => {
                let value = f64::from(f32::from_bits(u32::from_be_bytes(self.fixed()?)));
                if value.is_nan() || value.is_infinite() || f64_to_f16_exact(value).is_some() {
                    return Err(DecodeError("float not in its shortest form"));
                }
                value
            }
            27 => {
                let value = f64::from_bits(u64::from_be_bytes(self.fixed()?));
                if value.is_nan() || f64_to_f32_exact(value).is_some() || value.is_infinite() {
                    return Err(DecodeError("float not in its shortest form"));
                }
                value
            }
            _ => return Err(DecodeError("simple value not allowed")),
        };
        if value == 0.0 && value.is_sign_negative() {
            return Err(DecodeError("-0 is written as 0"));
        }
        if !value.is_finite() {
            // Values are finite (`spec/data-model.md` section 6.2): refuse NaN and infinity.
            return Err(DecodeError("NaN and infinity are not values"));
        }
        Ok(Item::Float(value))
    }
}

/// Walks bytes already checked to be deterministic CBOR, to cut out the raw bytes of items.
pub(crate) struct Walker<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Walker<'a> {
    /// A walker at the start of `bytes`.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn byte(&mut self) -> Result<u8, DecodeError> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or(DecodeError("data item cut short"))?;
        self.at += 1;
        Ok(b)
    }

    /// Reads one head: the major type and its argument.
    pub fn head(&mut self) -> Result<(u8, u64), DecodeError> {
        let initial = self.byte()?;
        let (major, info) = (initial >> 5, initial & 0x1f);
        let size = match info {
            0..=23 => return Ok((major, u64::from(info))),
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => return Err(DecodeError("indefinite or reserved length")),
        };
        let mut n: u64 = 0;
        for _ in 0..size {
            n = (n << 8) | u64::from(self.byte()?);
        }
        Ok((major, n))
    }

    /// Skips one whole data item.
    pub fn skip(&mut self) -> Result<(), DecodeError> {
        let (major, n) = self.head()?;
        match major {
            // Only a string's argument is a length in bytes. Other arguments, such as a date or a
            // clock reading, may not fit a 32-bit usize and must not be converted.
            2 | 3 => {
                let n_usize = usize::try_from(n).map_err(|_| DecodeError("length too large"))?;
                self.at = self
                    .at
                    .checked_add(n_usize)
                    .filter(|&end| end <= self.bytes.len())
                    .ok_or(DecodeError("data item cut short"))?;
            }
            4 => {
                for _ in 0..n {
                    self.skip()?;
                }
            }
            5 => {
                for _ in 0..n {
                    self.skip()?;
                    self.skip()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// How many bytes are left after where it stands.
    pub fn rest(&self) -> usize {
        self.bytes.len() - self.at
    }

    /// The raw bytes of the next data item.
    pub fn span(&mut self) -> Result<&[u8], DecodeError> {
        let start = self.at;
        self.skip()?;
        Ok(&self.bytes[start..self.at])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float_bytes(value: f64) -> Vec<u8> {
        let mut e = Encoder::new();
        e.float(value);
        e.into_bytes()
    }

    #[test]
    fn floats_take_their_shortest_exact_form() {
        assert_eq!(float_bytes(1.0), [0xf9, 0x3c, 0x00]);
        assert_eq!(float_bytes(0.0), [0xf9, 0x00, 0x00]);
        assert_eq!(float_bytes(-0.0), [0xf9, 0x00, 0x00]);
        assert_eq!(float_bytes(1.5), [0xf9, 0x3e, 0x00]);
        assert_eq!(float_bytes(65504.0), [0xf9, 0x7b, 0xff]);
        assert_eq!(float_bytes(5.960_464_477_539_063e-8), [0xf9, 0x00, 0x01]);
        assert_eq!(float_bytes(100_000.0), [0xfa, 0x47, 0xc3, 0x50, 0x00]);
        assert_eq!(
            float_bytes(1.1),
            [0xfb, 0x3f, 0xf1, 0x99, 0x99, 0x99, 0x99, 0x99, 0x9a]
        );
        assert_eq!(float_bytes(-4.0), [0xf9, 0xc4, 0x00]);
    }

    #[test]
    fn floats_round_trip() {
        for value in [1.0, -2.5, 1.1, 1e300, 5e-324, 65504.0, 65505.0, 0.1, -1e-7] {
            assert_eq!(decode(&float_bytes(value)), Ok(Item::Float(value)));
        }
    }

    #[test]
    fn integers_take_their_shortest_form() {
        let mut e = Encoder::new();
        e.integer(0);
        e.integer(23);
        e.integer(24);
        e.integer(-1);
        e.integer(-25);
        e.integer(i64::MIN);
        assert_eq!(
            e.into_bytes(),
            [
                0x00, 0x17, 0x18, 0x18, 0x20, 0x38, 0x18, 0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff,
                0xff, 0xff
            ]
        );
        assert_eq!(
            decode(&[0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])
                .unwrap()
                .as_i64(),
            Some(i64::MIN)
        );
    }

    #[test]
    fn decoder_refuses_what_is_not_deterministic() {
        let refused: &[&[u8]] = &[
            &[0x18, 0x01],                   // 1 not in its shortest form
            &[0x5f, 0xff],                   // indefinite length
            &[0xc0, 0x00],                   // a tag
            &[0xf9, 0x80, 0x00],             // -0
            &[0xfa, 0x3f, 0x80, 0x00, 0x00], // 1.0 as a 32-bit float
            &[0xf9, 0x7e, 0x00],             // NaN
            &[0x62, 0xc3, 0x28],             // invalid UTF-8
            &[0xa2, 0x01, 0x00, 0x00, 0x00], // map keys out of order
            &[0xa2, 0x00, 0x00, 0x00, 0x00], // map key repeated
            &[0x00, 0x00],                   // bytes after the item
            &[0x82, 0x00],                   // cut short
            &[0xf7],                         // undefined
            &[0xf9, 0x7c, 0x00],             // infinity
        ];
        for bytes in refused {
            assert!(decode(bytes).is_err(), "accepted {bytes:x?}");
        }
    }

    #[test]
    fn maps_and_arrays_decode() {
        let mut e = Encoder::new();
        e.map(2);
        e.integer(1);
        e.text("a");
        e.integer(2);
        e.array(2);
        e.bool(true);
        e.null();
        assert_eq!(
            decode(&e.into_bytes()),
            Ok(Item::Map(vec![
                (Item::Unsigned(1), Item::Text("a".into())),
                (
                    Item::Unsigned(2),
                    Item::Array(vec![Item::Bool(true), Item::Null])
                ),
            ]))
        );
    }

    #[test]
    fn skips_integers_beyond_32_bits() {
        // 0x1b: an unsigned integer with an 8-byte argument (2^40), then a 1-byte text "a".
        let bytes = [0x1b, 0, 0, 1, 0, 0, 0, 0, 0, 0x61, b'a'];
        let mut w = Walker {
            bytes: &bytes,
            at: 0,
        };
        w.skip().unwrap();
        assert_eq!(w.at, 9);
        w.skip().unwrap();
        assert_eq!(w.at, bytes.len());
    }

    #[test]
    fn refuses_a_string_longer_than_the_bytes() {
        let bytes = [0x7b, 0, 0, 1, 0, 0, 0, 0, 0];
        let mut w = Walker {
            bytes: &bytes,
            at: 0,
        };
        assert!(w.skip().is_err());
    }
}
