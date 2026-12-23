//! Compression of what is sealed (`spec/encryption.md` section 4.6): which form a batch's
//! payload or a snapshot's content is in, and LZ4 blocks, written and read within a length that
//! was checked first.
//!
//! The decoder is the crate `lz4_flex`'s, in its variant without unsafe code. It writes into a
//! buffer of the block's length and stops at its end, and it does not ask for the rules that the
//! format gives to compressors for the end of a block, as section 4.6 says.

use lz4_flex::block::{compress_into, decompress_into, get_maximum_output_size};

use crate::error::Error;

/// The compression number of content as it is.
const PLAIN: u8 = 0;

/// The compression number of LZ4 blocks.
const LZ4: u8 = 1;

/// The most bytes one byte of an LZ4 block decodes to: a byte of a match's length counts at
/// most 255.
const MAX_EXPANSION: usize = 255;

/// How the content of a batch or a snapshot is compressed: a number inside what is signed. One
/// this version does not know can be held and passed on, but not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compression(u8);

impl Compression {
    /// The content as it is.
    pub const PLAIN: Self = Self(PLAIN);

    /// LZ4 blocks.
    pub const LZ4: Self = Self(LZ4);

    /// The compression a received object names, known to this version or not.
    #[must_use]
    pub fn from_number(number: u8) -> Self {
        Self(number)
    }

    /// Its number, as it is signed.
    #[must_use]
    pub fn number(self) -> u8 {
        self.0
    }

    /// Whether this version can read content in this form.
    #[must_use]
    pub fn is_known(self) -> bool {
        matches!(self.0, PLAIN | LZ4)
    }
}

/// The LZ4 block of `content`. Its bytes may differ between versions of the compressor and
/// between processors; each decodes to `content`.
pub(crate) fn compress_block(content: &[u8]) -> Vec<u8> {
    let mut block = vec![0; get_maximum_output_size(content.len())];
    let length = compress_into(content, &mut block).expect("a block of the largest length fits");
    block.truncate(length);
    block
}

/// Decodes `block`, which must give exactly `length` bytes. The caller has checked `length`
/// against its limit: memory is set aside for it here, unless so short a block cannot fill it.
///
/// # Errors
///
/// [`Error::Tampered`] when the block is not in the format, or gives fewer or more bytes.
pub(crate) fn decompress_block(block: &[u8], length: usize) -> Result<Vec<u8>, Error> {
    if length > block.len().saturating_mul(MAX_EXPANSION) {
        return Err(Error::Tampered);
    }
    let mut content = vec![0; length];
    match decompress_into(block, &mut content) {
        Ok(written) if written == length => Ok(content),
        _ => Err(Error::Tampered),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    /// A small generator of test bytes (`SplitMix64`), the same in every run.
    struct Bytes(u64);

    impl Bytes {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap()
        }

        /// `length` bytes, of which some repeat what came before.
        fn content(&mut self, length: usize) -> Vec<u8> {
            let mut bytes: Vec<u8> = Vec::with_capacity(length);
            while bytes.len() < length {
                let run = 1 + self.below(40);
                if bytes.len() > 8 && self.below(2) == 0 {
                    let from = self.below(bytes.len());
                    for i in 0..run {
                        bytes.push(bytes[from + i]);
                    }
                } else {
                    for _ in 0..run {
                        bytes.push(self.next().to_le_bytes()[0]);
                    }
                }
            }
            bytes.truncate(length);
            bytes
        }
    }

    /// The decoder of section 4.6 written plainly, to compare the crate's with.
    fn reference(block: &[u8], length: usize) -> Option<Vec<u8>> {
        fn long(input: &mut std::slice::Iter<'_, u8>, nibble: u8) -> Option<usize> {
            let mut n = usize::from(nibble);
            if nibble == 15 {
                loop {
                    let byte = *input.next()?;
                    n += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
            }
            Some(n)
        }
        let mut input = block.iter();
        let mut out: Vec<u8> = Vec::new();
        loop {
            let token = *input.next()?;
            for _ in 0..long(&mut input, token >> 4)? {
                out.push(*input.next()?);
                if out.len() > length {
                    return None;
                }
            }
            if input.len() == 0 {
                return (out.len() == length).then_some(out);
            }
            let offset = usize::from(u16::from_le_bytes([*input.next()?, *input.next()?]));
            let run = 4 + long(&mut input, token & 15)?;
            if offset == 0 || offset > out.len() || out.len() + run > length {
                return None;
            }
            for _ in 0..run {
                out.push(out[out.len() - offset]);
            }
        }
    }

    #[test]
    fn content_of_any_length_reads_back() {
        let mut bytes = Bytes(1);
        let lengths = (0..70).chain([255, 4096, 65_535, 65_536, 65_537, 300_000]);
        for length in lengths {
            for content in [
                bytes.content(length),
                vec![7; length],
                (0..length).map(|_| bytes.next().to_le_bytes()[0]).collect(),
            ] {
                let block = compress_block(&content);
                assert_eq!(
                    decompress_block(&block, length).as_ref(),
                    Ok(&content),
                    "{length}"
                );
                assert_eq!(reference(&block, length), Some(content), "{length}");
            }
        }
    }

    #[test]
    fn blocks_out_of_form_are_refused() {
        // Two literals, a match of 6 at offset 2, then the last literals.
        let good = [0x22, b'a', b'b', 2, 0, 0x10, b'c'];
        assert_eq!(decompress_block(&good, 9), Ok(b"ababababc".to_vec()));
        let refused = |block: &[u8], length: usize, why: &str| {
            assert_eq!(
                decompress_block(block, length),
                Err(Error::Tampered),
                "{why}"
            );
            assert_eq!(reference(block, length), None, "{why}");
        };
        refused(&good, 8, "more bytes than the length");
        refused(&good, 10, "fewer bytes than the length");
        for end in 0..good.len() {
            refused(&good[..end], 9, "cut off");
        }
        refused(&[&good[..], &[0]].concat(), 9, "a byte left over");
        refused(&[0x22, b'a', b'b', 0, 0, 0x10, b'c'], 9, "offset 0");
        refused(
            &[0x22, b'a', b'b', 3, 0, 0x10, b'c'],
            9,
            "an offset before the start",
        );
        refused(&[0x0f, 1, 0, 0, 0], 19, "a match before any literal");
        refused(&[0xf0, 255, 255], 600, "literals that are not there");
        refused(&[], 0, "no block");
        refused(&[0x10, b'a'], 5 << 20, "a length no block so short gives");
    }

    /// Section 4.6: the rules for the end of a block bind the sender only.
    #[test]
    fn a_block_that_ends_with_a_match_is_taken() {
        // One literal, a match of 19 + 5 at offset 1, and a last sequence with no literals.
        assert_eq!(
            decompress_block(&[0x1f, b'a', 1, 0, 5, 0], 25),
            Ok(vec![b'a'; 25])
        );
        // The low bits of the last token say nothing.
        assert_eq!(decompress_block(&[0x1f, b'a'], 1), Ok(vec![b'a']));
    }

    /// A bomb stops at the length: 255 bytes for each of its own, and no more.
    #[test]
    fn a_bomb_stops_at_the_length() {
        let mut bomb = vec![0x1f, 0, 1, 0];
        bomb.resize(20_000, 255);
        bomb.extend_from_slice(&[0, 0]);
        let full = 1 + 19 + 255 * (20_000 - 4);
        assert_eq!(decompress_block(&bomb, full), Ok(vec![0; full]));
        for length in [0, 1, 1 << 20, full - 1, full + 1] {
            assert_eq!(decompress_block(&bomb, length), Err(Error::Tampered));
        }
    }

    /// Random and damaged blocks: the crate's decoder never panics, and agrees with the plain
    /// one on every block, taken or refused.
    #[test]
    fn random_blocks_are_read_as_the_plain_decoder_reads_them() {
        let mut bytes = Bytes(2);
        let cases = if cfg!(target_family = "wasm") {
            20_000
        } else {
            200_000
        };
        let mut taken = 0;
        for case in 0..cases {
            let (block, length) = if case % 2 == 0 {
                // Sequences made of small numbers, so that many are nearly in form.
                let size = 1 + bytes.below(60);
                let block: Vec<u8> = (0..size)
                    .map(|_| match bytes.below(4) {
                        0 => 0,
                        1 => bytes.next().to_le_bytes()[0],
                        _ => u8::try_from(bytes.below(20)).unwrap(),
                    })
                    .collect();
                (block, bytes.below(120))
            } else {
                let size = bytes.below(400);
                let content = bytes.content(size);
                let mut block = compress_block(&content);
                for _ in 0..bytes.below(3) {
                    let at = bytes.below(block.len());
                    block[at] = bytes.next().to_le_bytes()[0];
                }
                (block, content.len())
            };
            let expected = reference(&block, length);
            taken += usize::from(expected.is_some());
            assert_eq!(
                decompress_block(&block, length).ok(),
                expected,
                "case {case}: {block:02x?} to {length} bytes"
            );
        }
        assert!(taken > cases / 10, "{taken} of {cases} were in form");
    }
}
