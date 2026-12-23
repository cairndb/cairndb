//! Reading an attachment's content from the device store: the stream opened chunk by chunk,
//! with its size and hash checked before the last bytes of content are given
//! (`spec/encryption.md` section 10).

use std::fmt;
use std::io;

use cairndb_core::attachments::{self as core, AttachmentManifest, StoredContent};
use cairndb_crypto::{Key, STREAM_CHUNK_LENGTH, STREAM_HEADER_LENGTH, StreamOpener};
use zeroize::Zeroizing;

use super::{ContentState, Unavailable};
use crate::{Database, Error, ErrorKind, Result};

/// Which try of a read [`Attachments::open_attachment`](super::Attachments::open_attachment)
/// makes, for content that is not on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadTry {
    /// The only one: it asks sync for the content, and fails as
    /// [`Attachments::read_attachment`](super::Attachments::read_attachment) says.
    Only,
    /// The first of a read that waits for the content. As `Only`, but content that an earlier
    /// download found missing is `downloading` until this read's own download is over.
    First,
    /// A later one of a read that waits. It asks for the content only if no download of it is
    /// asked for: the record may show other content now, or another sync host may run. It
    /// fails with `notFound` once the download it waited for found nothing, and with the
    /// storage's error if this device could not store it.
    Again,
}

/// The content of an attachment, taken chunk by chunk from the device store as it is checked
/// ([`Attachments::open_attachment`](super::Attachments::open_attachment)). It does not hold the
/// database, so the app can write between two chunks: each call takes the one it was opened in.
pub struct AttachmentChunks {
    /// The attachment read: its stream's address, key, length, size and hash.
    manifest: AttachmentManifest,
    /// `None` once the stream ended.
    opener: Option<StreamOpener>,
    /// Where the next chunk starts in the stream.
    offset: u64,
    /// Bytes of the stream read from the store, not yet opened.
    sealed: Zeroizing<Vec<u8>>,
    /// The chunk of content opened last.
    open: Zeroizing<Vec<u8>>,
    /// Whether the stream ended and was found whole.
    ended: bool,
    /// The error that ended the read, given again by every later read.
    failed: Option<Error>,
}

impl fmt::Debug for AttachmentChunks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentChunks")
            .field("offset", &self.offset)
            .field("ended", &self.ended)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

fn tampered() -> Error {
    Error::new(
        ErrorKind::Tampered,
        "the attachment's content does not fit the attachment",
    )
}

fn unavailable(reason: &str) -> Error {
    Error::new(
        ErrorKind::AttachmentUnavailable,
        format!("{reason}: the attachment's content is not on this device"),
    )
}

/// The error while content is asked for: `downloading`, or `offline` while sync cannot.
fn coming(db: &Database) -> Error {
    unavailable(if core::is_reachable(db) {
        "downloading"
    } else {
        "offline"
    })
}

/// Whether the stream the device store holds has the length `manifest` names: one of another
/// length does not fit the attachment (`tampered`).
pub(super) fn length_fits(held: &StoredContent, manifest: &AttachmentManifest) -> bool {
    held.length == manifest.length
}

impl AttachmentChunks {
    /// The content of the first of `manifests` (the attachment shown, then the versions equal to
    /// it) whose content the device holds whole, has not found tampered, and starts to open.
    /// A stream is whole only when this device prepared it, or downloaded it and found it
    /// matches its address (the core makes a download whole only then), so a read never opens
    /// bytes that were not checked.
    ///
    /// When no content is held whole and fitting, and the database syncs, the first version
    /// not held is asked for, before a version found tampered is reported, since it may fit:
    /// sync downloads it ([`SyncHost::transfer`](crate::sync::SyncHost::transfer)), and the read
    /// fails with `attachmentUnavailable` (`downloading`) until it is held, (`offline`) while
    /// sync does not run or cannot reach the relay, or (`notFound`) once a download found the
    /// remote store does not hold it. A version the store may hold is asked for before one a
    /// download found missing. `read_try` says what a read that waits is told instead.
    pub(super) fn open(
        db: &Database,
        manifests: Vec<AttachmentManifest>,
        read_try: ReadTry,
    ) -> Result<Self> {
        let mut found_tampered = false;
        let mut missing = None;
        let mut not_held = Vec::new();
        for manifest in manifests {
            let damaged = core::is_damaged(db, &manifest.address);
            if core::is_tampered(db, &manifest) && !damaged {
                found_tampered = true;
                continue;
            }
            let Some(held) = core::content(db, &manifest.address)? else {
                not_held.push(manifest);
                continue;
            };
            if !held.checked() {
                // A download not yet whole: its length is the one some attachment asked for,
                // unchecked, so it says nothing about this one.
                not_held.push(manifest);
                continue;
            }
            if !length_fits(&held, &manifest) {
                core::mark_tampered(db, &manifest);
                found_tampered = true;
                continue;
            }
            if !held.whole() {
                not_held.push(manifest);
                continue;
            }
            if damaged {
                // Good bytes may be had: it is asked for as content not held is.
                found_tampered = true;
                not_held.push(manifest);
                continue;
            }
            match Self::header(db, &manifest) {
                Ok((opener, sealed)) => {
                    return Ok(Self {
                        manifest,
                        opener: Some(opener),
                        offset: STREAM_HEADER_LENGTH as u64,
                        sealed,
                        open: Zeroizing::new(Vec::with_capacity(STREAM_CHUNK_LENGTH)),
                        ended: false,
                        failed: None,
                    });
                }
                Err(error) => match error.kind() {
                    ErrorKind::Tampered => {
                        core::mark_tampered(db, &manifest);
                        found_tampered = true;
                    }
                    ErrorKind::AttachmentUnavailable => missing = Some(error),
                    _ => return Err(error),
                },
            }
        }
        if read_try == ReadTry::Again
            && !not_held.iter().any(|m| core::is_asked(db, m))
            && let Some(error) = not_held.iter().find_map(|m| core::failure(db, m))
        {
            return Err(error);
        }
        // The first version not held that the remote store may hold, else the first.
        let mut wanted = None;
        for manifest in &not_held {
            let state = super::not_held(db, manifest)?;
            if state == ContentState::Remote {
                wanted = Some((manifest, state));
                break;
            }
            wanted.get_or_insert((manifest, state));
        }
        if let Some((manifest, ContentState::Remote)) = wanted {
            if read_try != ReadTry::Again || !core::is_asked(db, manifest) {
                core::want_download(db, manifest);
            }
            return Err(coming(db));
        }
        let store_lacks = matches!(
            wanted,
            Some((_, ContentState::Unavailable(Unavailable::NotFound)))
        );
        if found_tampered {
            if store_lacks {
                not_held.retain(|m| core::is_damaged(db, &m.address));
                if Self::ask_again(db, &not_held, read_try) {
                    return Err(coming(db));
                }
            }
            return Err(tampered());
        }
        if let Some(error) = missing {
            return Err(error);
        }
        if store_lacks {
            return Err(if Self::ask_again(db, &not_held, read_try) {
                coming(db)
            } else {
                unavailable("notFound")
            });
        }
        Err(unavailable("noStore"))
    }

    /// Asks again for each of `lacking`, which the remote store did not have: a device that put one
    /// may have uploaded it since. Returns whether the read waits for one.
    fn ask_again(db: &Database, lacking: &[AttachmentManifest], read_try: ReadTry) -> bool {
        if read_try != ReadTry::Again {
            for manifest in lacking {
                core::want_download(db, manifest);
            }
        }
        read_try != ReadTry::Only && lacking.iter().any(|m| core::is_asked(db, m))
    }

    /// Reads the stream's header and checks it against `manifest`: the opener, and the bytes
    /// read past the header.
    fn header(
        db: &Database,
        manifest: &AttachmentManifest,
    ) -> Result<(StreamOpener, Zeroizing<Vec<u8>>)> {
        let mut header = Vec::new();
        while header.len() < STREAM_HEADER_LENGTH {
            let before = header.len();
            core::read(db, &manifest.address, before as u64, &mut header)?;
            if header.len() == before {
                return Err(unavailable("notFound"));
            }
        }
        let key = Key::copy_from(manifest.key.as_bytes());
        let opener = StreamOpener::new(
            &key,
            &header[..STREAM_HEADER_LENGTH],
            manifest.length,
            manifest.size,
            &manifest.hash,
        )
        .map_err(|_| tampered())?;
        let mut sealed = Zeroizing::new(Vec::new());
        sealed.extend_from_slice(&header[STREAM_HEADER_LENGTH..]);
        Ok((opener, sealed))
    }

    /// The content's length in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.manifest.size
    }

    /// The media type, as the app that put it gave it.
    #[must_use]
    pub fn media_type(&self) -> &str {
        &self.manifest.media_type
    }

    /// The next chunk of the content, at most 64 KiB and never empty, or `None` once the whole
    /// content was given and found to fit its attachment.
    ///
    /// # Errors
    ///
    /// `tampered` when the content does not fit its attachment (before its last bytes are
    /// given), `attachmentUnavailable` when the device store lost bytes of it since it was
    /// opened, `storage` when SQLite fails. After an error every later call gives that error
    /// again: never an end of content.
    pub fn next_chunk(&mut self, db: &Database) -> Result<Option<&[u8]>> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        self.open.clear();
        while self.open.is_empty() && !self.ended {
            if let Err(error) = self.open_chunk(db) {
                self.open.clear();
                self.opener = None;
                if error.kind() == ErrorKind::Tampered {
                    core::mark_tampered(db, &self.manifest);
                }
                self.failed = Some(error.clone());
                return Err(error);
            }
        }
        Ok((!self.open.is_empty()).then_some(self.open.as_slice()))
    }

    /// Opens the next chunk into `open`; at the end of the stream, checks it was whole.
    fn open_chunk(&mut self, db: &Database) -> Result<()> {
        let Some(opener) = self.opener.as_mut() else {
            return Err(tampered());
        };
        let need = opener.next_chunk_length();
        if need == 0 {
            self.ended = true;
            let opener = self.opener.take().expect("checked above");
            return opener.finish().map_err(|_| tampered());
        }
        while self.sealed.len() < need {
            let before = self.sealed.len();
            core::read(
                db,
                &self.manifest.address,
                self.offset + before as u64,
                &mut self.sealed,
            )?;
            if self.sealed.len() == before {
                return Err(unavailable("notFound"));
            }
        }
        let mut chunk = Zeroizing::new(self.sealed[..need].to_vec());
        self.sealed.drain(..need);
        self.offset += need as u64;
        self.open.clear();
        let opener = self.opener.as_mut().expect("checked above");
        opener
            .open(&mut chunk, &mut self.open)
            .map_err(|_| tampered())
    }
}

/// The content of an attachment as a reader
/// ([`Attachments::read_attachment`](super::Attachments::read_attachment)).
///
/// Each error it gives is an [`io::Error`] whose inner error is the CairnDB [`Error`] of
/// [`AttachmentChunks::next_chunk`]. After an error every later read gives that error again:
/// never an end of content.
#[derive(Debug)]
pub struct AttachmentReader<'db> {
    db: &'db Database,
    chunks: AttachmentChunks,
    /// How much of the chunk opened last was given.
    given: usize,
}

impl<'db> AttachmentReader<'db> {
    pub(super) fn new(db: &'db Database, chunks: AttachmentChunks) -> Self {
        Self {
            db,
            chunks,
            given: 0,
        }
    }
}

impl io::Read for AttachmentReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.given == self.chunks.open.len() {
            self.given = 0;
            if self
                .chunks
                .next_chunk(self.db)
                .map_err(io::Error::other)?
                .is_none()
            {
                return Ok(0);
            }
        }
        let rest = &self.chunks.open[self.given..];
        let n = buf.len().min(rest.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.given += n;
        Ok(n)
    }
}
