//! What a batch reads of each transaction it carries: the device id it was made under and its
//! write numbers, from the start of its canonical encoding (`spec/storage.md` section 5.6),
//! `[device, first, saw, schema, hash, writes]`, and what it saw, for what depends on writes
//! a cut-off leaves out (`spec/sync.md` section 6.6). The rest is the core's to read and check when the
//! transaction is taken in; this reads only as far as the head of `writes`.

use std::collections::BTreeMap;

use crate::device_list::DeviceId;

/// The device id and the first and last write numbers of one transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) device_id: DeviceId,
    pub(crate) first: u64,
    pub(crate) last: u64,
}

/// Reads a transaction's span, or `None` if its encoding does not start as a transaction's:
/// an array of six, a 16-byte device id, a first write number from 1, then three items, then an
/// array of one write or more.
pub(crate) fn span(transaction: &[u8]) -> Option<Span> {
    let mut reader = Reader {
        bytes: transaction,
        at: 0,
    };
    if reader.head()? != (ARRAY, 6) {
        return None;
    }
    let device_id = reader.byte_string::<16>()?;
    let (UNSIGNED, first) = reader.head()? else {
        return None;
    };
    // `saw`, `schema` and `hash`, whatever their form: the core checks them.
    for _ in 0..3 {
        reader.skip()?;
    }
    let (ARRAY, writes) = reader.head()? else {
        return None;
    };
    if first == 0 || writes == 0 {
        return None;
    }
    let last = first.checked_add(writes - 1)?;
    // Write numbers are signed 64-bit numbers in the core.
    i64::try_from(last).ok()?;
    Some(Span {
        device_id,
        first,
        last,
    })
}

/// Reads a transaction's span and `saw`, the version vector it was made with (`spec/storage.md`
/// section 5.4): a map from device id to write number. `None` if the encoding does not start as
/// [`span`] reads it, or `saw` is not a map of 16-byte device ids to numbers.
pub(crate) fn span_and_saw(transaction: &[u8]) -> Option<(Span, BTreeMap<DeviceId, u64>)> {
    let span = span(transaction)?;
    let mut reader = Reader {
        bytes: transaction,
        at: 0,
    };
    // The array, the device id and `first`, read already by `span`.
    reader.head()?;
    reader.byte_string::<16>()?;
    reader.head()?;
    let (MAP, entries) = reader.head()? else {
        return None;
    };
    let mut saw = BTreeMap::new();
    for _ in 0..entries {
        let device = reader.byte_string::<16>()?;
        let (UNSIGNED, number) = reader.head()? else {
            return None;
        };
        saw.insert(device, number);
    }
    Some((span, saw))
}

const UNSIGNED: u8 = 0;
const BYTES: u8 = 2;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;
const TAG: u8 = 6;

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    /// One item's head: its major type and argument. Indefinite lengths, and arguments not in
    /// their shortest form, are refused, as the core refuses them (`spec/storage.md` 5.6).
    fn head(&mut self) -> Option<(u8, u64)> {
        let first = *self.bytes.get(self.at)?;
        self.at += 1;
        let (major, info) = (first >> 5, first & 0x1f);
        let size = match info {
            0..24 => return Some((major, u64::from(info))),
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => return None,
        };
        let bytes = self.bytes.get(self.at..self.at + size)?;
        self.at += size;
        let mut argument = [0; 8];
        argument[8 - size..].copy_from_slice(bytes);
        let argument = u64::from_be_bytes(argument);
        let shortest = match size {
            1 => argument >= 24,
            2 => argument > 0xff,
            4 => argument > 0xffff,
            _ => argument > 0xffff_ffff,
        };
        // Floats (major 7) keep their width; the reader only skips them.
        (shortest || major == 7).then_some((major, argument))
    }

    fn byte_string<const N: usize>(&mut self) -> Option<[u8; N]> {
        if self.head()? != (BYTES, u64::try_from(N).ok()?) {
            return None;
        }
        let bytes = self.bytes.get(self.at..self.at + N)?.try_into().ok()?;
        self.at += N;
        Some(bytes)
    }

    /// Skips one whole item, nested items included, without recursion: it counts the items
    /// still to skip.
    fn skip(&mut self) -> Option<()> {
        let mut left: u64 = 1;
        while left > 0 {
            left -= 1;
            let (major, argument) = self.head()?;
            match major {
                BYTES | TEXT => {
                    let length = usize::try_from(argument).ok()?;
                    self.at = self.at.checked_add(length)?;
                    if self.at > self.bytes.len() {
                        return None;
                    }
                }
                ARRAY => left = left.checked_add(argument)?,
                MAP => left = left.checked_add(argument.checked_mul(2)?)?,
                TAG => left = left.checked_add(1)?,
                // Integers and simple values, floating-point numbers included, are their head.
                _ => {}
            }
            // An item takes a byte at least: no more items are left to skip than bytes.
            if left > u64::try_from(self.bytes.len() - self.at).ok()? {
                return None;
            }
        }
        Some(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    /// A transaction's start as the core writes it: device, first, `saw` with one entry, schema
    /// 1, a hash, and `writes` writes whose fields hold text and a negative number.
    pub(crate) fn transaction(device: DeviceId, first: u64, writes: usize) -> Vec<u8> {
        let mut bytes = vec![0x86, 0x50];
        bytes.extend_from_slice(&device);
        // `first` in its shortest form.
        match first {
            0..24 => bytes.push(u8::try_from(first).unwrap()),
            24..=0xff => bytes.extend_from_slice(&[0x18, u8::try_from(first).unwrap()]),
            0x100..=0xffff => {
                bytes.push(0x19);
                bytes.extend_from_slice(&u16::try_from(first).unwrap().to_be_bytes());
            }
            0x1_0000..=0xffff_ffff => {
                bytes.push(0x1a);
                bytes.extend_from_slice(&u32::try_from(first).unwrap().to_be_bytes());
            }
            _ => {
                bytes.push(0x1b);
                bytes.extend_from_slice(&first.to_be_bytes());
            }
        }
        bytes.extend_from_slice(&[0xa1, 0x50]);
        bytes.extend_from_slice(&[7; 16]);
        bytes.extend_from_slice(&[0x05, 0x01, 0x58, 0x20]);
        bytes.extend_from_slice(&[3; 32]);
        bytes.push(0x80 | u8::try_from(writes).unwrap());
        for _ in 0..writes {
            // [wall, count, kind, collection, "key", onDelete, [[1, 0, null, -1.5]]]
            bytes.extend_from_slice(&[0x87, 0x01, 0x00, 0x00, 0x01, 0x63, b'k', b'e', b'y']);
            bytes.extend_from_slice(&[0x00, 0x81, 0x84, 0x01, 0x00, 0xf6, 0xf9, 0xbe, 0x00]);
        }
        bytes
    }

    #[test]
    fn spans_are_read_from_the_start_of_a_transaction() {
        assert_eq!(
            span(&transaction([4; 16], 10, 3)),
            Some(Span {
                device_id: [4; 16],
                first: 10,
                last: 12
            })
        );
    }

    #[test]
    fn saw_is_read_after_first() {
        let (read, saw) = span_and_saw(&transaction([4; 16], 10, 3)).unwrap();
        assert_eq!(read.first, 10);
        assert_eq!(saw, BTreeMap::from([([7; 16], 5)]));
        let mut negative = transaction([4; 16], 10, 1);
        assert_eq!(negative[37], 0x05, "saw's number");
        negative[37] = 0x24;
        assert!(span(&negative).is_some(), "the span does not read saw");
        assert_eq!(span_and_saw(&negative), None, "a negative number in saw");
    }

    #[test]
    fn other_starts_are_refused() {
        assert_eq!(
            span(&transaction([4; 16], 0, 1)),
            None,
            "write numbers start at 1"
        );
        assert_eq!(span(&transaction([4; 16], 1, 0)), None, "no writes");
        assert_eq!(
            span(&transaction([4; 16], i64::MAX as u64, 2)),
            None,
            "beyond 64 bits"
        );
        let whole = transaction([4; 16], 1, 1);
        for cut in 0..whole.len() - 20 {
            assert_eq!(span(&whole[..cut]), None, "cut at {cut}");
        }
        let mut five = whole.clone();
        five[0] = 0x85;
        assert_eq!(span(&five), None, "an array of five");
        let mut short_id = whole;
        short_id[1] = 0x4f;
        assert_eq!(span(&short_id), None, "a 15-byte device id");
        // A claimed array of 2^64 - 1 items in `saw`'s place.
        let mut huge = vec![0x86, 0x50];
        huge.extend_from_slice(&[4; 16]);
        huge.extend_from_slice(&[0x01, 0x9b]);
        huge.extend_from_slice(&[0xff; 8]);
        assert_eq!(span(&huge), None, "more items claimed than bytes");
        // `first` = 5 written in 8 bytes, not its shortest form.
        let mut long = vec![0x86, 0x50];
        long.extend_from_slice(&[4; 16]);
        long.push(0x1b);
        long.extend_from_slice(&5_u64.to_be_bytes());
        long.extend_from_slice(&transaction([4; 16], 5, 1)[19..]);
        assert_eq!(span(&transaction([4; 16], 5, 1)).map(|s| s.first), Some(5));
        assert_eq!(span(&long), None, "not in its shortest form");
    }
}
