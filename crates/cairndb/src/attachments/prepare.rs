//! Preparing content: read once from the app, encrypted as a stream with its size padded, and
//! kept in the device store in parts (`spec/encryption.md` section 10, `spec/storage.md`
//! section 15.2).

use std::fmt;

use cairndb_core::attachments::{self as core, AttachmentManifest, ContentId};
use cairndb_crypto::{
    DEFAULT_PADDING_MINIMUM, Key, OsRandom, StreamSealer, StreamSize, padding_minimum_allowed,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{PreparedAttachment, invalid};
use crate::{Database, Error, ErrorKind, Result};

/// The bytes of content sealed at a time, and read from the app's reader at a time.
const PIECE: usize = 64 * 1024;

/// Settings of [`Attachments::prepare_attachment_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrepareOptions {
    /// The smallest padded length of the stream, in bytes: a power of two from 4,096 to
    /// 1,048,576, the app's `paddingMinimum` (`spec/encryption.md` section 11). A larger one
    /// hides more about the sizes of small files, and costs that much space for each. Once a
    /// sync host was made for the database, the larger of this and the `paddingMinimum` it was
    /// last made with is used, which the database file keeps.
    pub padding_minimum: u64,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        Self {
            padding_minimum: DEFAULT_PADDING_MINIMUM,
        }
    }
}

impl PrepareOptions {
    /// The defaults: a padding minimum of 4,096 bytes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// With this padding minimum.
    #[must_use]
    pub fn padding_minimum(mut self, bytes: u64) -> Self {
        self.padding_minimum = bytes;
        self
    }
}

/// Content being prepared from bytes the app gives piece by piece, as they arrive
/// ([`Attachments::begin_attachment`](super::Attachments::begin_attachment)). It holds the
/// attachment's key in memory, and wipes it when dropped, and does not hold the database: each
/// call takes the one it was begun in.
///
/// After an error every later call gives that error again; [`AttachmentPreparer::discard`] removes what it stored,
/// or the database does when it opens next.
pub struct AttachmentPreparer {
    collection: String,
    media_type: String,
    size: u64,
    content: ContentId,
    key: Key,
    sealer: StreamSealer,
    content_hash: Sha256,
    stream_hash: Sha256,
    /// Sealed bytes of the stream, not stored yet: less than one part between calls.
    part: Vec<u8>,
    /// The bytes of content still to come.
    left: u64,
    /// The first error, given again by every later call: what was stored before it is unknown.
    failed: Option<Error>,
}

impl fmt::Debug for AttachmentPreparer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentPreparer")
            .field("collection", &self.collection)
            .field("media_type", &self.media_type)
            .field("size", &self.size)
            .field("left", &self.left)
            .finish_non_exhaustive()
    }
}

impl AttachmentPreparer {
    /// Starts preparing `size` bytes for `collection`.
    pub(super) fn begin(
        db: &Database,
        collection: &str,
        media_type: &str,
        size: u64,
        options: PrepareOptions,
    ) -> Result<Self> {
        core::check_prepare(db, collection, media_type, size)?;
        if !padding_minimum_allowed(options.padding_minimum) {
            return Err(invalid(
                "the padding minimum is a power of two from 4,096 to 1,048,576 bytes",
            ));
        }
        // Sync's own setting, when larger: content syncs padded as the app chose for sync.
        let minimum = core::padding_minimum(db)?.map_or(options.padding_minimum, |synced| {
            synced.max(options.padding_minimum)
        });
        let stream_size = StreamSize::new(size, minimum).map_err(|e| invalid(e.to_string()))?;
        let key = Key::random(&OsRandom).map_err(|_| no_random())?;
        let sealer = StreamSealer::new(&key, stream_size, &OsRandom).map_err(|_| no_random())?;
        let content = core::prepare_begin(db, sealer.stream_length())?;
        let mut part = Vec::with_capacity(core::MAX_PART_BYTES);
        part.extend_from_slice(sealer.header());
        Ok(Self {
            collection: collection.to_owned(),
            media_type: media_type.to_owned(),
            size,
            content,
            key,
            sealer,
            content_hash: Sha256::new(),
            stream_hash: Sha256::new(),
            part,
            left: size,
            failed: None,
        })
    }

    /// Adds the next bytes of the content: any number of them, encrypted and stored a part at
    /// a time.
    ///
    /// # Errors
    ///
    /// `invalidValue` for bytes past the content's size; `storage` or `storageFull` if SQLite
    /// fails.
    pub fn write(&mut self, db: &Database, bytes: &[u8]) -> Result<()> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        let added = self.add(db, bytes);
        if let Err(error) = &added {
            self.failed = Some(error.clone());
        }
        added
    }

    fn add(&mut self, db: &Database, bytes: &[u8]) -> Result<()> {
        if bytes.len() as u64 > self.left {
            return Err(invalid(format!(
                "the content is longer than its size of {}",
                self.size
            )));
        }
        for piece in bytes.chunks(PIECE) {
            self.left -= piece.len() as u64;
            self.content_hash.update(piece);
            self.sealer
                .update(piece, &mut self.part)
                .map_err(|e| invalid(e.to_string()))?;
            self.store(db, false)?;
        }
        Ok(())
    }

    /// Ends the content, which was given whole, and returns the prepared attachment.
    ///
    /// # Errors
    ///
    /// `invalidValue` if less than its size was given; `storage` or `storageFull` if SQLite
    /// fails. What was stored is removed then.
    pub fn finish(mut self, db: &Database) -> Result<PreparedAttachment> {
        match self.end(db) {
            Ok((hash, address)) => Ok(PreparedAttachment {
                collection: self.collection,
                content: self.content,
                manifest: AttachmentManifest {
                    media_type: self.media_type,
                    size: self.size,
                    hash,
                    key: core::AttachmentKey::copy_from(self.key.as_bytes()),
                    address,
                    length: self.sealer.stream_length(),
                },
            }),
            Err(error) => {
                // Best effort: what is left goes when the database opens next.
                let _ = self.discard(db);
                Err(error)
            }
        }
    }

    /// Gives up: what was stored is removed.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails; what is left goes when the database opens next.
    pub fn discard(self, db: &Database) -> Result<()> {
        core::discard(db, self.content, None)
    }

    /// Seals the padding, stores the rest of the stream and ends it: the content's hash and
    /// the stream's address.
    fn end(&mut self, db: &Database) -> Result<([u8; 32], [u8; 32])> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        if self.left != 0 {
            return Err(invalid(format!(
                "the content ended {} bytes before its size of {}",
                self.left, self.size
            )));
        }
        // The padding can be many chunks: sealed and stored one at a time.
        while !self
            .sealer
            .finish_chunk(&mut self.part)
            .map_err(|e| invalid(e.to_string()))?
        {
            self.store(db, false)?;
        }
        self.store(db, true)?;
        let address: [u8; 32] = self.stream_hash.finalize_reset().into();
        core::prepare_end(db, self.content, &address)?;
        Ok((self.content_hash.finalize_reset().into(), address))
    }

    /// Stores the sealed bytes held, in whole parts; with `all`, the last short one too.
    fn store(&mut self, db: &Database, all: bool) -> Result<()> {
        while self.part.len() >= core::MAX_PART_BYTES || (all && !self.part.is_empty()) {
            let take = self.part.len().min(core::MAX_PART_BYTES);
            self.stream_hash.update(&self.part[..take]);
            core::prepare_part(db, self.content, &self.part[..take])?;
            self.part.drain(..take);
        }
        Ok(())
    }
}

/// Prepares `size` bytes of `content` for `collection`
/// ([`Attachments::prepare_attachment_with`](super::Attachments::prepare_attachment_with)).
pub(super) fn prepare(
    db: &Database,
    collection: &str,
    media_type: &str,
    size: u64,
    content: impl std::io::Read,
    options: PrepareOptions,
) -> Result<PreparedAttachment> {
    let mut preparer = AttachmentPreparer::begin(db, collection, media_type, size, options)?;
    if let Err(error) = copy(db, &mut preparer, content) {
        // Best effort: what is left goes when the database opens next.
        let _ = preparer.discard(db);
        return Err(error);
    }
    preparer.finish(db)
}

/// Reads `content` to its end into `preparer`. One byte past its size is read, to find content
/// that is longer.
fn copy(
    db: &Database,
    preparer: &mut AttachmentPreparer,
    mut content: impl std::io::Read,
) -> Result<()> {
    let mut piece = Zeroizing::new(vec![0u8; PIECE]);
    loop {
        let ask = usize::try_from(preparer.left.clamp(1, PIECE as u64)).unwrap_or(PIECE);
        match content.read(&mut piece[..ask]) {
            Ok(0) => return Ok(()),
            Ok(read) => preparer.write(db, &piece[..read])?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(Error::new(
                    ErrorKind::Storage,
                    format!("the content could not be read: {e}"),
                ));
            }
        }
    }
}

fn no_random() -> Error {
    Error::new(
        ErrorKind::Storage,
        "the operating system gave no secure random bytes",
    )
}
