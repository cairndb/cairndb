//! An attachment's stream (`spec/encryption.md` section 10), and so a snapshot's content: the
//! content, its length before it and zeros after it, cut into chunks of 64 KiB, each sealed
//! with XChaCha20-Poly1305 under a key derived from the attachment key, behind a header that
//! commits to that key.
//!
//! [`StreamSealer`] and [`StreamOpener`] work a chunk at a time, so content of any size goes
//! through in bounded memory, with each plaintext chunk wiped once sealed or given out;
//! [`encrypt_stream`] and [`decrypt_stream`] do the same on whole byte strings.

use chacha20poly1305::{AeadInOut, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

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
/// How many bytes a sealed chunk adds to its plaintext: its tag.
pub const STREAM_TAG_LENGTH: usize = TAG_LENGTH;

const PREFIX_LENGTH: usize = 19;
const TAG_LENGTH: usize = 16;
const SEALED_CHUNK: usize = STREAM_CHUNK_LENGTH + TAG_LENGTH;

/// The lengths of a stream for content of a given size: checked, so a size no stream can hold
/// is refused before anything is sealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamSize {
    size: u64,
    padded: u64,
    chunks: u64,
}

impl StreamSize {
    /// The lengths for `size` bytes of content padded to `max(padme(8 + size), minimum)`.
    /// `minimum` is the app's `paddingMinimum` option, already checked.
    ///
    /// # Errors
    ///
    /// [`Error::ContentSize`] (`invalidValue`) when the padded length does not fit in 64 bits
    /// or needs more than 2^32 chunks (256 TiB): far above any attachment's size (4 GiB).
    pub fn new(size: u64, minimum: u64) -> Result<Self, Error> {
        let padded = size
            .checked_add(8)
            .and_then(|plain| padded_length(plain, minimum))
            .ok_or(Error::ContentSize)?;
        let chunks = padded.div_ceil(STREAM_CHUNK_LENGTH as u64);
        if chunks > 1 << 32 {
            return Err(Error::ContentSize);
        }
        Ok(Self {
            size,
            padded,
            chunks,
        })
    }

    /// The whole stream's length in bytes, header included.
    #[must_use]
    pub fn stream_length(&self) -> u64 {
        // At most 2^32 chunks of 64 KiB and their tags: well within 64 bits.
        STREAM_HEADER_LENGTH as u64 + self.padded + self.chunks * TAG_LENGTH as u64
    }
}

/// Seals content of a size known in advance as a stream (section 10, steps 1 to 5), a chunk
/// at a time: [`StreamSealer::header`] first, then what [`StreamSealer::update`] and
/// [`StreamSealer::finish`] (or each [`StreamSealer::finish_chunk`]) give, in order. It holds
/// at most one chunk of plaintext, wiped when it is sealed or the sealer is dropped.
pub struct StreamSealer {
    cipher: XChaCha20Poly1305,
    header: [u8; STREAM_HEADER_LENGTH],
    prefix: [u8; PREFIX_LENGTH],
    /// The number of chunks, and the next one's index.
    chunks: u64,
    index: u64,
    /// The plaintext of the chunk being filled.
    buffer: Zeroizing<Vec<u8>>,
    /// Content bytes still to come, and plaintext bytes after them (the zeros of the padding).
    content_left: u64,
    padding: u64,
    /// The whole stream's length, header included.
    length: u64,
}

impl StreamSealer {
    /// A sealer under `key` for content of the size `size` was made for. The nonce prefix is 19
    /// bytes from `random`.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn new<R: RandomSource + ?Sized>(
        key: &Key,
        size: StreamSize,
        random: &R,
    ) -> Result<Self, R::Error> {
        let mut prefix = [0; PREFIX_LENGTH];
        random.fill_random(&mut prefix)?;
        let length = size.stream_length();
        let StreamSize {
            size,
            padded,
            chunks,
        } = size;
        let mut buffer = Zeroizing::new(Vec::with_capacity(STREAM_CHUNK_LENGTH));
        buffer.extend_from_slice(&size.to_be_bytes());
        Ok(Self {
            cipher: cipher(key),
            header: header(key, &prefix),
            prefix,
            chunks,
            index: 0,
            buffer,
            content_left: size,
            padding: padded - 8 - size,
            length,
        })
    }

    /// The stream's header: its first bytes.
    #[must_use]
    pub fn header(&self) -> &[u8; STREAM_HEADER_LENGTH] {
        &self.header
    }

    /// The whole stream's length in bytes, header included.
    #[must_use]
    pub fn stream_length(&self) -> u64 {
        self.length
    }

    /// Takes the next bytes of the content, and appends to `out` the chunks they fill, sealed.
    /// The last chunk is sealed by [`StreamSealer::finish`] or [`StreamSealer::finish_chunk`].
    ///
    /// # Errors
    ///
    /// [`Error::ContentSize`], with nothing appended, for more content than the size given.
    pub fn update(&mut self, mut content: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        if content.len() as u64 > self.content_left {
            return Err(Error::ContentSize);
        }
        self.content_left -= content.len() as u64;
        while !content.is_empty() {
            let take = content.len().min(STREAM_CHUNK_LENGTH - self.buffer.len());
            self.buffer.extend_from_slice(&content[..take]);
            content = &content[take..];
            self.seal_if_full(out);
        }
        Ok(())
    }

    /// Ends the stream: appends the padding's zeros and the chunks left, sealed, the last marked
    /// as such. The padding can be many chunks (up to 1 MiB, more for large content): a caller
    /// that writes the stream out as it goes calls [`StreamSealer::finish_chunk`] instead.
    ///
    /// # Errors
    ///
    /// [`Error::ContentSize`], with nothing appended, for less content than the size given.
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        while !self.finish_chunk(out)? {}
        Ok(())
    }

    /// Ends the stream one chunk at a time: appends to `out` the next chunk of the padding's
    /// zeros, sealed, and returns whether that was the last chunk. Once it was, it appends
    /// nothing and returns `true`.
    ///
    /// # Errors
    ///
    /// [`Error::ContentSize`], with nothing appended, for less content than the size given.
    ///
    /// # Panics
    ///
    /// Never: what it converts is at most a chunk.
    pub fn finish_chunk(&mut self, out: &mut Vec<u8>) -> Result<bool, Error> {
        if self.content_left != 0 {
            return Err(Error::ContentSize);
        }
        if self.index == self.chunks {
            return Ok(true);
        }
        let room = (STREAM_CHUNK_LENGTH - self.buffer.len()) as u64;
        let take = usize::try_from(self.padding.min(room)).expect("at most a chunk");
        let filled = self.buffer.len() + take;
        self.buffer.resize(filled, 0);
        self.padding -= take as u64;
        if self.buffer.len() == STREAM_CHUNK_LENGTH && self.index + 1 < self.chunks {
            self.seal(out);
            return Ok(false);
        }
        // The buffer holds the rest of the padding, so this is the last chunk.
        debug_assert_eq!(self.padding, 0);
        debug_assert_eq!(self.index + 1, self.chunks);
        self.seal(out);
        Ok(true)
    }

    /// Seals the buffer if it holds a whole chunk that is not the last.
    fn seal_if_full(&mut self, out: &mut Vec<u8>) {
        if self.buffer.len() == STREAM_CHUNK_LENGTH && self.index + 1 < self.chunks {
            self.seal(out);
        }
    }

    /// Seals the buffer as chunk `index` and appends it to `out`.
    fn seal(&mut self, out: &mut Vec<u8>) {
        let last = self.index + 1 == self.chunks;
        let nonce = nonce(&self.prefix, self.index, last);
        let tag = self
            .cipher
            .encrypt_inout_detached(&nonce, &self.header, self.buffer.as_mut_slice().into())
            .expect("a chunk of 64 KiB is within the cipher's limit");
        out.extend_from_slice(&self.buffer);
        out.extend_from_slice(&tag);
        self.buffer.clear();
        self.index += 1;
    }
}

/// Opens an attachment's stream made under `key` a chunk at a time (section 10, decryption):
/// checks the header's commitment in constant time, opens each chunk where it stands, and gives
/// the content without its length and padding. The stream's length, the content's size and its
/// SHA-256 are known in advance (the attachment's `length`, `size` and `hash`), so the opener
/// knows each chunk's length and which one is last, refuses a content length other than the
/// size, and holds back the content of the chunk where the content ends until the chunk marked
/// last has opened, the padding is checked and the hash of the whole content matches
/// (section 10): a reader that passes on what it gives never passes on a whole content that
/// does not check.
/// Plaintext is wiped as it is given out.
pub struct StreamOpener {
    cipher: XChaCha20Poly1305,
    header: [u8; STREAM_HEADER_LENGTH],
    prefix: [u8; PREFIX_LENGTH],
    /// Sealed bytes after the header that are still to come, and the next chunk's index.
    left: u64,
    index: u64,
    /// Content bytes still to give; `None` before the first chunk.
    content_left: Option<u64>,
    content_length: Option<u64>,
    /// The size and hash the content must have, and the hash so far; `None` for
    /// [`decrypt_stream`], whose caller checks the whole stream's address instead.
    expected: Option<(u64, [u8; 32], Sha256)>,
    /// With `expected`: the content of the chunk where the content ends, held back until the
    /// chunk marked last has opened, its padding is checked and the hash matches.
    held: Zeroizing<Vec<u8>>,
    /// Where the stream stands: chunks still to open, ended whole, or refused.
    state: OpenState,
}

/// Where a [`StreamOpener`]'s stream stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenState {
    Open,
    Ended,
    Failed,
}

impl StreamOpener {
    /// An opener for an attachment's stream of `length` bytes, given its header (its first
    /// [`STREAM_HEADER_LENGTH`] bytes), whose content must be `size` bytes with the SHA-256
    /// `hash`.
    ///
    /// # Errors
    ///
    /// [`Error::TooShort`] for a header that is not [`STREAM_HEADER_LENGTH`] bytes, or a length
    /// shorter than a header and one tag; [`Error::WrongKind`]; [`Error::UnsupportedSuite`];
    /// [`Error::Commitment`] when the header does not commit to `key`; [`Error::Tag`] for a
    /// length whose last chunk is shorter than a tag; [`Error::Length`] for a length of more
    /// than 2^32 chunks.
    ///
    /// # Panics
    ///
    /// Never: the slices it converts have the lengths checked before.
    pub fn new(
        key: &Key,
        header: &[u8],
        length: u64,
        size: u64,
        hash: &[u8; 32],
    ) -> Result<Self, Error> {
        let mut opener = Self::unchecked(key, header, length)?;
        opener.expected = Some((size, *hash, Sha256::new()));
        Ok(opener)
    }

    /// An opener that does not check the content's size and hash.
    fn unchecked(key: &Key, header: &[u8], length: u64) -> Result<Self, Error> {
        ObjectKind::Attachment.check(header)?;
        if header.len() != STREAM_HEADER_LENGTH
            || length < (STREAM_HEADER_LENGTH + TAG_LENGTH) as u64
        {
            return Err(Error::TooShort);
        }
        if u16::from_be_bytes([header[1], header[2]]) != SUITE_1 {
            return Err(Error::UnsupportedSuite);
        }
        let prefix: [u8; PREFIX_LENGTH] = header[3..3 + PREFIX_LENGTH]
            .try_into()
            .expect("the header's length was checked");
        commitment(key, &prefix)
            .verify_slice(&header[3 + PREFIX_LENGTH..])
            .map_err(|_| Error::Commitment)?;
        let left = length - STREAM_HEADER_LENGTH as u64;
        if left.div_ceil(SEALED_CHUNK as u64) > 1 << 32 {
            return Err(Error::Length);
        }
        let last = left % SEALED_CHUNK as u64;
        if last != 0 && last < TAG_LENGTH as u64 {
            return Err(Error::Tag);
        }
        Ok(Self {
            cipher: cipher(key),
            header: header.try_into().expect("the header's length was checked"),
            prefix,
            left,
            index: 0,
            content_left: None,
            content_length: None,
            expected: None,
            held: Zeroizing::new(Vec::new()),
            state: OpenState::Open,
        })
    }

    /// The length of the next sealed chunk; 0 once the stream is opened whole, or after an
    /// error.
    ///
    /// # Panics
    ///
    /// Never: it is at most a chunk.
    #[must_use]
    pub fn next_chunk_length(&self) -> usize {
        usize::try_from(self.left.min(SEALED_CHUNK as u64)).expect("at most a chunk")
    }

    /// The content's length, once the first chunk is open.
    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    /// Opens the next chunk, which is [`StreamOpener::next_chunk_length`] bytes long, in
    /// place, and appends the content it holds to `out`.
    ///
    /// # Errors
    ///
    /// [`Error::Length`] for a chunk of another length, a chunk after the last, a content
    /// length that does not fit the stream or is not the size given, or padding that is not
    /// zeros; [`Error::Tag`] when the chunk does not open where it stands;
    /// [`Error::ContentHash`], with the end of the content held back, when the content's hash
    /// is not the one given. After an error the opener gives nothing more. A stream is whole
    /// only once [`StreamOpener::finish`] says so.
    ///
    /// # Panics
    ///
    /// Never: the slices it converts have the lengths checked before.
    pub fn open(&mut self, chunk: &mut [u8], out: &mut Vec<u8>) -> Result<(), Error> {
        let expected = self.next_chunk_length();
        if self.state != OpenState::Open || expected == 0 || chunk.len() != expected {
            self.fail();
            return Err(Error::Length);
        }
        let last = self.left == expected as u64;
        let (plaintext, tag) = chunk.split_at_mut(expected - TAG_LENGTH);
        let tag: [u8; TAG_LENGTH] = (&*tag).try_into().expect("split at the tag's length");
        let opened = self.cipher.decrypt_inout_detached(
            &nonce(&self.prefix, self.index, last),
            &self.header,
            (&mut *plaintext).into(),
            &Tag::from(tag),
        );
        if opened.is_err() {
            self.fail();
            return Err(Error::Tag);
        }
        let result = self.take(plaintext, last, out);
        plaintext.fill(0);
        self.left -= expected as u64;
        self.index += 1;
        match result {
            Err(_) => self.fail(),
            Ok(()) if last => self.state = OpenState::Ended,
            Ok(()) => {}
        }
        result
    }

    /// Ends the stream. A reader calls it after the last chunk it has: only then does it know
    /// that the stream was whole (a stream cut after any chunk opens chunk by chunk without
    /// error).
    ///
    /// # Errors
    ///
    /// [`Error::Length`] unless the chunk marked last has opened and every check passed.
    pub fn finish(self) -> Result<(), Error> {
        if self.state == OpenState::Ended {
            Ok(())
        } else {
            Err(Error::Length)
        }
    }

    /// Refuses the rest of the stream, and wipes what it holds back.
    fn fail(&mut self) {
        self.state = OpenState::Failed;
        self.left = 0;
        self.held.clear();
    }

    /// Appends the content of an opened chunk to `out`, and checks the length and padding.
    fn take(&mut self, mut plaintext: &[u8], last: bool, out: &mut Vec<u8>) -> Result<(), Error> {
        if self.content_left.is_none() {
            let (length, rest) = plaintext.split_first_chunk::<8>().ok_or(Error::Length)?;
            let length = u64::from_be_bytes(*length);
            if self
                .expected
                .as_ref()
                .is_some_and(|(size, ..)| *size != length)
            {
                return Err(Error::Length);
            }
            // The content fits in what is left of the stream after the length.
            let room = self.left - self.left.div_ceil(SEALED_CHUNK as u64) * TAG_LENGTH as u64 - 8;
            if length > room {
                return Err(Error::Length);
            }
            self.content_left = Some(length);
            self.content_length = Some(length);
            plaintext = rest;
        }
        let content_left = self.content_left.as_mut().expect("set above");
        let take =
            usize::try_from((*content_left).min(plaintext.len() as u64)).expect("at most a chunk");
        let (content, padding) = plaintext.split_at(take);
        if padding.iter().any(|&b| b != 0) {
            return Err(Error::Length);
        }
        *content_left -= take as u64;
        if last && *content_left != 0 {
            return Err(Error::Length);
        }
        let ends_here = *content_left == 0;
        let Some((_, hash, hasher)) = self.expected.as_mut() else {
            out.extend_from_slice(content);
            return Ok(());
        };
        hasher.update(content);
        if ends_here && !last {
            // Chunks of padding only follow: hold this chunk's content until they are checked.
            if !content.is_empty() {
                self.held.extend_from_slice(content);
            }
            return Ok(());
        }
        if last {
            let found: [u8; 32] = std::mem::take(hasher).finalize().into();
            if !bool::from(found.ct_eq(hash)) {
                return Err(Error::ContentHash);
            }
            out.extend_from_slice(&self.held);
            self.held.clear();
        }
        out.extend_from_slice(content);
        Ok(())
    }
}

/// Encrypts `content` under `key` as a stream (section 10, steps 1 to 5), padded to
/// `max(padme(8 + length), minimum)`, as [`StreamSealer`] does. `minimum` is the app's
/// `paddingMinimum` option, already checked. The nonce prefix is 19 bytes from `random`.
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
    let size = StreamSize::new(content.len() as u64, minimum).expect("a length in memory fits");
    let mut sealer = StreamSealer::new(key, size, random)?;
    let length = usize::try_from(sealer.stream_length()).expect("a stream that fits in memory");
    let mut out = Vec::with_capacity(length);
    out.extend_from_slice(sealer.header());
    sealer
        .update(content, &mut out)
        .expect("the content is the size given");
    sealer
        .finish(&mut out)
        .expect("the content is the size given");
    Ok(out)
}

/// Decrypts a stream made by [`encrypt_stream`] under `key` and returns its content, as
/// [`StreamOpener`] does. The caller compares the content's size and hash with what it was told
/// (the attachment's metadata), or the stream's SHA-256 with its address (a snapshot's header).
///
/// # Errors
///
/// [`Error::TooShort`] for bytes shorter than a header and one chunk; [`Error::WrongKind`];
/// [`Error::UnsupportedSuite`]; [`Error::Commitment`] when the header does not commit to
/// `key`; [`Error::Tag`] when a chunk does not open where it stands, or the last chunk is
/// missing or followed by more; [`Error::Length`] for a content length that does not fit, or
/// padding that is not zeros. Each is `tampered` for a received object.
pub fn decrypt_stream(key: &Key, encrypted: &[u8]) -> Result<Vec<u8>, Error> {
    ObjectKind::Attachment.check(encrypted)?;
    if encrypted.len() < STREAM_HEADER_LENGTH + TAG_LENGTH {
        return Err(Error::TooShort);
    }
    let (header, mut body) = encrypted.split_at(STREAM_HEADER_LENGTH);
    let mut opener = StreamOpener::unchecked(key, header, encrypted.len() as u64)?;
    let mut content = Zeroizing::new(Vec::with_capacity(body.len()));
    let mut chunk = Zeroizing::new(Vec::with_capacity(SEALED_CHUNK));
    while !body.is_empty() {
        let (next, rest) = body.split_at(opener.next_chunk_length());
        chunk.clear();
        chunk.extend_from_slice(next);
        opener.open(&mut chunk, &mut content)?;
        body = rest;
    }
    opener.finish()?;
    Ok(std::mem::take(&mut *content))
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
fn nonce(prefix: &[u8; PREFIX_LENGTH], i: u64, last: bool) -> XNonce {
    let mut nonce = [0; 24];
    nonce[..PREFIX_LENGTH].copy_from_slice(prefix);
    let i = u32::try_from(i).expect("at most 2^32 chunks: 256 TiB");
    nonce[PREFIX_LENGTH..PREFIX_LENGTH + 4].copy_from_slice(&i.to_be_bytes());
    nonce[23] = u8::from(last);
    XNonce::from(nonce)
}
