//! Preparing content: read once from the app, encrypted as a stream with its size padded, and
//! kept in the device store in parts (`spec/encryption.md` section 10, `spec/storage.md`
//! section 15.2).

use cairndb_core::attachments::{self as core, AttachmentManifest, ContentId};
use cairndb_crypto::{
    DEFAULT_PADDING_MINIMUM, Key, OsRandom, StreamSealer, StreamSize, padding_minimum_allowed,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{PreparedAttachment, invalid};
use crate::{Database, Error, ErrorKind, Result};

/// The bytes of content read from the app at a time.
const READ_PIECE: usize = 64 * 1024;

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
    let content_id = core::prepare_begin(db, sealer.stream_length())?;
    let (hash, address, length) = match seal(db, content_id, sealer, size, content) {
        Ok(done) => done,
        Err(error) => {
            // Best effort: what is left goes when the database opens next.
            let _ = core::discard(db, content_id, None);
            return Err(error);
        }
    };
    Ok(PreparedAttachment {
        collection: collection.to_owned(),
        content: content_id,
        manifest: AttachmentManifest {
            media_type: media_type.to_owned(),
            size,
            hash,
            key: core::AttachmentKey::new(*key.as_bytes()),
            address,
            length,
        },
    })
}

fn no_random() -> Error {
    Error::new(
        ErrorKind::Storage,
        "the operating system gave no secure random bytes",
    )
}

/// Reads `size` bytes of `content`, seals them and stores the stream under `id`. Returns the
/// content's hash, the stream's address and its length.
fn seal(
    db: &Database,
    id: ContentId,
    mut sealer: StreamSealer,
    size: u64,
    mut content: impl std::io::Read,
) -> Result<([u8; 32], [u8; 32], u64)> {
    let length = sealer.stream_length();
    let mut content_hash = Sha256::new();
    let mut stream_hash = Sha256::new();
    let mut part = Vec::with_capacity(core::MAX_PART_BYTES);
    part.extend_from_slice(sealer.header());
    let mut piece = Zeroizing::new(vec![0u8; READ_PIECE]);
    let mut left = size;
    let mut flush = |part: &mut Vec<u8>, all: bool| -> Result<()> {
        while part.len() >= core::MAX_PART_BYTES || (all && !part.is_empty()) {
            let take = part.len().min(core::MAX_PART_BYTES);
            stream_hash.update(&part[..take]);
            core::prepare_part(db, id, &part[..take])?;
            part.drain(..take);
        }
        Ok(())
    };
    loop {
        let want = usize::try_from(left.min(READ_PIECE as u64)).unwrap_or(READ_PIECE);
        // One byte more than is left, to find content longer than its size.
        let ask = if want == 0 { 1 } else { want };
        let read = match content.read(&mut piece[..ask]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(Error::new(
                    ErrorKind::Storage,
                    format!("the content could not be read: {e}"),
                ));
            }
        };
        if read == 0 {
            if left != 0 {
                return Err(invalid(format!(
                    "the content ended {left} bytes before its size of {size}"
                )));
            }
            break;
        }
        if left == 0 {
            return Err(invalid(format!(
                "the content is longer than its size of {size}"
            )));
        }
        left -= read as u64;
        content_hash.update(&piece[..read]);
        sealer
            .update(&piece[..read], &mut part)
            .map_err(|e| invalid(e.to_string()))?;
        flush(&mut part, false)?;
    }
    // The padding can be many chunks: sealed and stored one at a time.
    while !sealer
        .finish_chunk(&mut part)
        .map_err(|e| invalid(e.to_string()))?
    {
        flush(&mut part, false)?;
    }
    flush(&mut part, true)?;
    drop(flush);
    let address: [u8; 32] = stream_hash.finalize().into();
    core::prepare_end(db, id, &address)?;
    Ok((content_hash.finalize().into(), address, length))
}
