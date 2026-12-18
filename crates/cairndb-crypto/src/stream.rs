//! An attachment's stream (`spec/encryption.md` section 10), and so a snapshot's content: the
//! content, its length before it and zeros after it, cut into chunks of 64 KiB, each sealed
//! with XChaCha20-Poly1305 under a key derived from the attachment key, behind a header that
//! commits to that key.
//!
//! Both directions work on whole byte strings for now; one that reads and writes chunk by chunk
//! comes with attachments.

use chacha20poly1305::{AeadInOut, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::grant::SUITE_1;
use crate::key::Key;
use crate::kind::ObjectKind;
use crate::padding::padded_length;
use crate::random::RandomSource;

/// The length of a stream's header: kind, suite, nonce prefix and commitment.
pub const STREAM_HEADER_LENGTH: usize = 1 + 2 + PREFIX_LENGTH + 32;
/// How many bytes of the plaintext stream one chunk holds; the last may hold fewer.
pub const STREAM_CHUNK_LENGTH: usize = 65_536;

const PREFIX_LENGTH: usize = 19;
const TAG_LENGTH: usize = 16;

/// Encrypts `content` under `key` as a stream (section 10, steps 1 to 5), padded to
/// `max(padme(8 + length), minimum)`. `minimum` is the app's `paddingMinimum` option, already
/// checked. The nonce prefix is 19 bytes from `random`.
///
/// # Errors
///
/// When `random` has no random bytes to give; its error is returned unchanged.
///
/// # Panics
///
/// When the padded length does not fit in memory.
pub fn encrypt_stream<R: RandomSource + ?Sized>(
    key: &Key,
    content: &[u8],
    minimum: u64,
    random: &R,
) -> Result<Vec<u8>, R::Error> {
    let mut prefix = [0; PREFIX_LENGTH];
    random.fill_random(&mut prefix)?;
    let header = header(key, &prefix);
    let length = content.len() as u64;
    let padded = padded_length(8 + length, minimum).expect("a length in memory fits");
    let padded = usize::try_from(padded).expect("a padded length in memory");
    let mut plaintext = Vec::with_capacity(padded);
    plaintext.extend_from_slice(&length.to_be_bytes());
    plaintext.extend_from_slice(content);
    plaintext.resize(padded, 0);

    let cipher = cipher(key);
    let chunks = plaintext.len().div_ceil(STREAM_CHUNK_LENGTH);
    let mut out = Vec::with_capacity(STREAM_HEADER_LENGTH + plaintext.len() + chunks * TAG_LENGTH);
    out.extend_from_slice(&header);
    for (i, chunk) in plaintext.chunks_mut(STREAM_CHUNK_LENGTH).enumerate() {
        let nonce = nonce(&prefix, i, i + 1 == chunks);
        let tag = cipher
            .encrypt_inout_detached(&nonce, &header, chunk.into())
            .expect("a chunk of 64 KiB is within the cipher's limit");
        out.extend_from_slice(chunk);
        out.extend_from_slice(&tag);
    }
    Ok(out)
}

/// Decrypts a stream made by [`encrypt_stream`] under `key` and returns its content. The
/// header's commitment is checked in constant time, the chunks open in order, the stream ends
/// with the chunk marked last and nothing after it, the content length fits and the padding is
/// zeros. The caller compares the content's size and hash with what it was told (the
/// attachment's metadata), or the stream's SHA-256 with its address (a snapshot's header).
///
/// # Errors
///
/// [`Error::TooShort`] for bytes shorter than a header and one chunk; [`Error::WrongKind`];
/// [`Error::UnsupportedSuite`]; [`Error::Commitment`] when the header does not commit to
/// `key`; [`Error::Tag`] when a chunk does not open where it stands, or the last chunk is
/// missing or followed by more; [`Error::Length`] for a content length that does not fit, or
/// padding that is not zeros. Each is `tampered` for a received object.
///
/// # Panics
///
/// Never: the slices it converts have the lengths checked before.
pub fn decrypt_stream(key: &Key, encrypted: &[u8]) -> Result<Vec<u8>, Error> {
    ObjectKind::Attachment.check(encrypted)?;
    if encrypted.len() < STREAM_HEADER_LENGTH + TAG_LENGTH {
        return Err(Error::TooShort);
    }
    let (header, body) = encrypted.split_at(STREAM_HEADER_LENGTH);
    if u16::from_be_bytes([header[1], header[2]]) != SUITE_1 {
        return Err(Error::UnsupportedSuite);
    }
    let prefix: [u8; PREFIX_LENGTH] = header[3..3 + PREFIX_LENGTH]
        .try_into()
        .expect("the header's length was checked");
    commitment(key, &prefix)
        .verify_slice(&header[3 + PREFIX_LENGTH..])
        .map_err(|_| Error::Commitment)?;

    let cipher = cipher(key);
    let sealed_chunk = STREAM_CHUNK_LENGTH + TAG_LENGTH;
    let mut plaintext = Vec::with_capacity(body.len());
    let mut rest = body;
    let mut i = 0;
    loop {
        // A chunk shorter than a full one, or the bytes that end the stream, must be the last.
        let last = rest.len() <= sealed_chunk;
        let take = rest.len().min(sealed_chunk);
        if take < TAG_LENGTH {
            return Err(Error::Tag);
        }
        let (chunk, after) = rest.split_at(take);
        let (ciphertext, tag) = chunk.split_at(take - TAG_LENGTH);
        let start = plaintext.len();
        plaintext.extend_from_slice(ciphertext);
        let tag: [u8; TAG_LENGTH] = tag.try_into().expect("split at the tag's length");
        cipher
            .decrypt_inout_detached(
                &nonce(&prefix, i, last),
                header,
                (&mut plaintext[start..]).into(),
                &Tag::from(tag),
            )
            .map_err(|_| Error::Tag)?;
        rest = after;
        i += 1;
        if last {
            break;
        }
    }
    let (length, stream) = plaintext.split_first_chunk::<8>().ok_or(Error::Length)?;
    let length = usize::try_from(u64::from_be_bytes(*length)).map_err(|_| Error::Length)?;
    if length > stream.len() || stream[length..].iter().any(|&b| b != 0) {
        return Err(Error::Length);
    }
    let mut content = plaintext;
    content.drain(..8);
    content.truncate(length);
    Ok(content)
}

/// `0x03 || suite || prefix || HMAC-SHA-256(Kc, 0x03 || suite || prefix)`.
fn header(key: &Key, prefix: &[u8; PREFIX_LENGTH]) -> [u8; STREAM_HEADER_LENGTH] {
    let mut header = [0; STREAM_HEADER_LENGTH];
    header[0] = ObjectKind::Attachment.byte();
    header[1..3].copy_from_slice(&SUITE_1.to_be_bytes());
    header[3..3 + PREFIX_LENGTH].copy_from_slice(prefix);
    let mac = commitment(key, prefix).finalize().into_bytes();
    header[3 + PREFIX_LENGTH..].copy_from_slice(&mac);
    header
}

/// The header's MAC, not yet finalized: `HMAC-SHA-256(Kc, 0x03 || suite || prefix)`.
fn commitment(key: &Key, prefix: &[u8; PREFIX_LENGTH]) -> Hmac<Sha256> {
    let commit_key = derive(key.as_bytes(), DeriveLabel::StreamCommit, &[]);
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(commit_key.as_bytes())
        .expect("HMAC takes a key of any length");
    mac.update(&[ObjectKind::Attachment.byte()]);
    mac.update(&SUITE_1.to_be_bytes());
    mac.update(prefix);
    mac
}

/// The cipher under `Ke = derive(attachment key, "stream-encrypt", "")`.
fn cipher(key: &Key) -> XChaCha20Poly1305 {
    let encrypt_key = derive(key.as_bytes(), DeriveLabel::StreamEncrypt, &[]);
    XChaCha20Poly1305::new(<&chacha20poly1305::Key>::from(encrypt_key.as_bytes()))
}

/// Chunk `i`'s nonce: `prefix || i (u32) || last`.
fn nonce(prefix: &[u8; PREFIX_LENGTH], i: usize, last: bool) -> XNonce {
    let mut nonce = [0; 24];
    nonce[..PREFIX_LENGTH].copy_from_slice(prefix);
    let i = u32::try_from(i).expect("at most 2^32 chunks: 256 TiB");
    nonce[PREFIX_LENGTH..PREFIX_LENGTH + 4].copy_from_slice(&i.to_be_bytes());
    nonce[23] = u8::from(last);
    XNonce::from(nonce)
}
