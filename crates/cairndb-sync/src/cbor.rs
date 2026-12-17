//! The deterministic CBOR of sync (`spec/sync.md` section 2, "Encoding"): definite lengths, the
//! shortest form of every integer and length, map keys in the order of their encoded bytes and
//! never repeated, no tags, and only unsigned integers, byte strings, arrays, maps, `false`,
//! `true` and `null`. The decoder refuses anything else, bytes after the item, and nesting deeper
//! than 16 levels, so every value has one encoding and every encoding read back is that one.
//!
//! This is narrower than the log's CBOR in the core (no text, negative integers or floats), and
//! its own: sync reads bytes from other devices and the relay, and keeps its reader small.
//!
//! [`Item::decode`] reads a whole item into a tree, for the small objects of sync (entries,
//! headers, slot bodies). [`Reader`] reads one head at a time, with the same rules, for a
//! caller that knows the form it expects and builds its own values as it reads: a message
//! (`protocol::message`), whose tree could take many times its size.

/// One data item of sync's CBOR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    /// An unsigned integer (major type 0).
    Unsigned(u64),
    /// A byte string (major type 2).
    Bytes(Vec<u8>),
    /// An array (major type 4).
    Array(Vec<Item>),
    /// A map (major type 5), its keys in the order of their encoded bytes.
    Map(Vec<(Item, Item)>),
    /// `false` or `true`.
    Bool(bool),
    /// `null`.
    Null,
}

/// The deepest nesting a receiver accepts: an item inside 16 arrays or maps is refused.
const MAX_DEPTH: usize = 16;

/// The most items an array or map reserves room for before they are read.
const RESERVE_AT_MOST: usize = 16;

/// The bytes did not hold one item in sync's deterministic CBOR (`malformed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Malformed;

impl From<Malformed> for crate::Error {
    fn from(_: Malformed) -> Self {
        Self::Malformed
    }
}

impl Item {
    /// The item's deterministic encoding. Map keys are put in the order of their encodings.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Unsigned(n) => head(out, 0, *n),
            Self::Bytes(bytes) => {
                head(out, 2, length(bytes.len()));
                out.extend_from_slice(bytes);
            }
            Self::Array(items) => {
                head(out, 4, length(items.len()));
                for item in items {
                    item.write(out);
                }
            }
            Self::Map(pairs) => {
                let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = pairs
                    .iter()
                    .map(|(key, value)| (key.encode(), value.encode()))
                    .collect();
                encoded.sort();
                head(out, 5, length(encoded.len()));
                for (key, value) in encoded {
                    out.extend_from_slice(&key);
                    out.extend_from_slice(&value);
                }
            }
            Self::Bool(false) => out.push(0xf4),
            Self::Bool(true) => out.push(0xf5),
            Self::Null => out.push(0xf6),
        }
    }

    /// Reads exactly one item from `bytes`, refusing any other form.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(bytes);
        let item = reader.item(1)?;
        reader.finish()?;
        Ok(item)
    }
}

/// A length as a CBOR argument. A `usize` always fits in 64 bits on the targets CairnDB builds.
fn length(n: usize) -> u64 {
    u64::try_from(n).expect("lengths fit in 64 bits")
}

/// Writes a head: the major type and its argument in the shortest form.
fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let major = major << 5;
    if n < 24 {
        out.push(major | u8::try_from(n).expect("below 24"));
    } else if let Ok(n) = u8::try_from(n) {
        out.extend_from_slice(&[major | 0x18, n]);
    } else if let Ok(n) = u16::try_from(n) {
        out.push(major | 0x19);
        out.extend_from_slice(&n.to_be_bytes());
    } else if let Ok(n) = u32::try_from(n) {
        out.push(major | 0x1a);
        out.extend_from_slice(&n.to_be_bytes());
    } else {
        out.push(major | 0x1b);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

/// Reads items of sync's deterministic CBOR one head at a time. Each method reads the next
/// item, or the head of the next array or map, refusing it if it is not of the kind asked for
/// or not in its shortest form. A caller reading a map checks the order of its keys.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    /// Refuses bytes left after what was read.
    pub(crate) fn finish(&self) -> Result<(), Malformed> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(Malformed)
        }
    }

    /// The kind of the next item, without reading it: its major type, or 7 for `false`,
    /// `true` and `null`.
    pub(crate) fn peek_major(&self) -> Option<u8> {
        self.bytes.get(self.at).map(|first| first >> 5)
    }

    /// An unsigned integer.
    pub(crate) fn unsigned(&mut self) -> Result<u64, Malformed> {
        self.head(0)
    }

    /// A byte string, borrowed from the bytes read.
    pub(crate) fn bytes(&mut self) -> Result<&'a [u8], Malformed> {
        let n = self.head(2)?;
        let n = self.count(n)?;
        self.take(n)
    }

    /// The head of an array: its number of items, no more than the bytes left could hold.
    pub(crate) fn array(&mut self) -> Result<usize, Malformed> {
        let n = self.head(4)?;
        self.count(n)
    }

    /// The head of a map: its number of pairs, no more than the bytes left could hold.
    pub(crate) fn map(&mut self) -> Result<usize, Malformed> {
        let n = self.head(5)?;
        self.count(n)
    }

    /// `false` or `true`.
    pub(crate) fn boolean(&mut self) -> Result<bool, Malformed> {
        match self.take(1)?[0] {
            0xf4 => Ok(false),
            0xf5 => Ok(true),
            _ => Err(Malformed),
        }
    }

    /// Reads `null` if it comes next, and says whether it did.
    pub(crate) fn null(&mut self) -> bool {
        let null = self.bytes.get(self.at) == Some(&0xf6);
        if null {
            self.at += 1;
        }
        null
    }

    /// The argument of a head of major type `major`.
    fn head(&mut self, major: u8) -> Result<u64, Malformed> {
        let first = self.take(1)?[0];
        if first >> 5 != major {
            return Err(Malformed);
        }
        self.argument(first & 0x1f)
    }

    fn item(&mut self, depth: usize) -> Result<Item, Malformed> {
        let first = self.take(1)?[0];
        let major = first >> 5;
        let info = first & 0x1f;
        if major == 7 {
            return match info {
                20 => Ok(Item::Bool(false)),
                21 => Ok(Item::Bool(true)),
                22 => Ok(Item::Null),
                _ => Err(Malformed),
            };
        }
        let n = self.argument(info)?;
        match major {
            0 => Ok(Item::Unsigned(n)),
            2 => {
                let n = self.count(n)?;
                Ok(Item::Bytes(self.take(n)?.to_vec()))
            }
            4 => {
                let n = self.nested(n, depth)?;
                let mut items = Vec::with_capacity(n.min(RESERVE_AT_MOST));
                for _ in 0..n {
                    items.push(self.item(depth + 1)?);
                }
                Ok(Item::Array(items))
            }
            5 => {
                let n = self.nested(n, depth)?;
                let mut pairs = Vec::with_capacity(n.min(RESERVE_AT_MOST));
                let mut previous: Option<&[u8]> = None;
                for _ in 0..n {
                    let key_start = self.at;
                    let key = self.item(depth + 1)?;
                    let key_bytes = &self.bytes[key_start..self.at];
                    // Keys in the order of their encoded bytes, never repeated.
                    if previous.is_some_and(|previous| previous >= key_bytes) {
                        return Err(Malformed);
                    }
                    previous = Some(key_bytes);
                    pairs.push((key, self.item(depth + 1)?));
                }
                Ok(Item::Map(pairs))
            }
            // Negative integers, text, tags: not in sync's encoding.
            _ => Err(Malformed),
        }
    }

    /// The argument of a head, which must be in its shortest form.
    fn argument(&mut self, info: u8) -> Result<u64, Malformed> {
        let (n, least) = match info {
            0..=23 => return Ok(u64::from(info)),
            24 => (u64::from(self.take(1)?[0]), 24),
            25 => (u64::from(u16::from_be_bytes(self.take_array()?)), 0x100),
            26 => (u64::from(u32::from_be_bytes(self.take_array()?)), 0x1_0000),
            27 => (u64::from_be_bytes(self.take_array()?), 0x1_0000_0000),
            // Reserved values, and indefinite lengths.
            _ => return Err(Malformed),
        };
        if n < least {
            return Err(Malformed);
        }
        Ok(n)
    }

    /// The number of items of an array or map at `depth`: no deeper than allowed, and no more
    /// than the bytes left could hold (each item takes at least one byte). An array or map
    /// reserves room for at most [`RESERVE_AT_MOST`] items ahead, then grows as items are read,
    /// so a claimed length cannot make the reader reserve more than the items it reads.
    fn nested(&self, n: u64, depth: usize) -> Result<usize, Malformed> {
        if depth > MAX_DEPTH {
            return Err(Malformed);
        }
        self.count(n)
    }

    fn count(&self, n: u64) -> Result<usize, Malformed> {
        let n = usize::try_from(n).map_err(|_| Malformed)?;
        if n > self.bytes.len() - self.at {
            return Err(Malformed);
        }
        Ok(n)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        let end = self.at.checked_add(n).ok_or(Malformed)?;
        let bytes = self.bytes.get(self.at..end).ok_or(Malformed)?;
        self.at = end;
        Ok(bytes)
    }

    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        Ok(self.take(N)?.try_into().expect("took N bytes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn integers_use_their_shortest_form() {
        for (n, encoding) in [
            (0, "00"),
            (23, "17"),
            (24, "1818"),
            (255, "18ff"),
            (256, "190100"),
            (65_535, "19ffff"),
            (65_536, "1a00010000"),
            (u64::from(u32::MAX) + 1, "1b0000000100000000"),
        ] {
            let item = Item::Unsigned(n);
            assert_eq!(item.encode(), hex(encoding));
            assert_eq!(Item::decode(&hex(encoding)), Ok(item));
        }
    }

    #[test]
    fn maps_are_written_in_key_order() {
        let map = Item::Map(vec![
            (Item::Bytes(vec![2]), Item::Null),
            (Item::Bytes(vec![1]), Item::Bool(true)),
        ]);
        let bytes = map.encode();
        assert_eq!(bytes, hex("a24101f54102f6"));
        let Ok(Item::Map(pairs)) = Item::decode(&bytes) else {
            panic!("a map");
        };
        assert_eq!(pairs[0].0, Item::Bytes(vec![1]));
    }

    #[test]
    fn other_forms_are_refused() {
        for (bytes, why) in [
            ("1817", "an integer not in its shortest form"),
            ("190017", "a 16-bit integer that fits in 8"),
            ("20", "a negative integer"),
            ("6161", "a text string"),
            ("c100", "a tag"),
            ("f97e00", "a float"),
            ("f7", "undefined"),
            ("5f4101ff", "an indefinite length"),
            ("9f00ff", "an indefinite array"),
            ("a24102f64101f5", "map keys out of order"),
            ("a24101f64101f5", "a repeated map key"),
            ("0000", "bytes after the item"),
            ("43", "a byte string longer than the bytes left"),
            ("9b00000000ffffffff", "an array longer than the bytes left"),
            ("1c", "a reserved additional value"),
            ("", "no bytes"),
        ] {
            assert_eq!(Item::decode(&hex(bytes)), Err(Malformed), "{why}");
        }
    }

    #[test]
    fn claimed_lengths_reserve_no_more_than_is_read() {
        // 16 maps, each claiming as many pairs as bytes are left, then zeros: refused without
        // reserving room for the claimed pairs.
        let size = 1 << 20;
        let mut bytes = Vec::with_capacity(size);
        for _ in 0..16 {
            let left = u32::try_from(size - bytes.len() - 5).unwrap();
            bytes.push(0xba);
            bytes.extend_from_slice(&left.to_be_bytes());
        }
        bytes.resize(size, 0);
        assert_eq!(Item::decode(&bytes), Err(Malformed));
    }

    #[test]
    fn nesting_stops_at_16_levels() {
        let mut ok = vec![0x81; 15];
        ok.push(0x80);
        assert!(Item::decode(&ok).is_ok(), "16 arrays");
        let mut deep = vec![0x81; 16];
        deep.push(0x80);
        assert_eq!(Item::decode(&deep), Err(Malformed), "17 arrays");
    }
}
