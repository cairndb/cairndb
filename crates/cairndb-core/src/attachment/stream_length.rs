//! The lengths an attachment's encrypted stream can have (`spec/encryption.md` section 10,
//! "The stream's length"), for check 3 of a received attachment (`spec/storage.md` section 15.2).
//!
//! The core does no cryptography and cannot use the cryptography crate (`ARCHITECTURE.md`
//! section 1), so this module restates the stream's sizes and `padme`: its twins are
//! `cairndb_crypto::padme` and `cairndb_crypto::encrypt_stream`. A test of the facade, which
//! sees both crates, checks that the two give the same lengths.

/// The length of the header of an encrypted stream.
const STREAM_HEADER: u64 = 54;

/// The length of a plaintext chunk of an encrypted stream, and of a chunk's tag.
const STREAM_CHUNK: u64 = 65_536;
const STREAM_TAG: u64 = 16;

/// The padding minimums an app may choose: powers of two from 4,096 to 1,048,576
/// (`spec/encryption.md` section 11).
const PADDING_MINIMUMS: [u64; 9] = [
    4_096, 8_192, 16_384, 32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576,
];

/// `padme` of `spec/encryption.md` section 4.4.
fn padme(length: u64) -> Option<u64> {
    if length < 2 {
        return Some(length);
    }
    let e = length.ilog2();
    let s = e.ilog2() + 1;
    let mask = (1u64 << (e - s)) - 1;
    Some(length.checked_add(mask)? & !mask)
}

/// The length of the encrypted stream of `size` bytes of content padded to at least `minimum`
/// (`spec/encryption.md` section 10, "The stream's length").
#[must_use]
pub fn stream_length(size: u64, minimum: u64) -> Option<u64> {
    let padded = padme(size.checked_add(8)?)?.max(minimum);
    let chunks = padded.div_ceil(STREAM_CHUNK);
    STREAM_HEADER
        .checked_add(padded)?
        .checked_add(chunks.checked_mul(STREAM_TAG)?)
}

/// Whether `length` is one of the stream lengths content of `size` bytes can have: one for
/// each allowed padding minimum.
pub(crate) fn length_allowed(size: u64, length: u64) -> bool {
    PADDING_MINIMUMS
        .iter()
        .any(|&minimum| stream_length(size, minimum) == Some(length))
}
