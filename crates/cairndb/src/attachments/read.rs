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

/// The content of an attachment, read from the device store as it is checked
/// ([`Attachments::read_attachment`](super::Attachments::read_attachment)).
///
/// Each error it gives is an [`io::Error`] whose inner error is a CairnDB [`Error`]: `tampered`
/// when the content does not fit its attachment (before the content's last bytes, and for every
/// later read of it), `attachmentUnavailable` when the device store lost bytes of it while it
/// was read, `storage` when SQLite fails. After an error every later read gives that error
/// again: never an end of content.
pub struct AttachmentReader<'db> {
    db: &'db Database,
    /// The attachment read: its stream's address, key, length, size and hash.
    manifest: AttachmentManifest,
    /// `None` once the stream ended.
    opener: Option<StreamOpener>,
    /// Where the next chunk starts in the stream.
    offset: u64,
    /// Bytes of the stream read from the store, not yet opened.
    sealed: Zeroizing<Vec<u8>>,
    /// Content opened, not yet given, from `given` on.
    open: Zeroizing<Vec<u8>>,
    given: usize,
    /// Whether the stream ended and was found whole.
    ended: bool,
    /// The error that ended the read, given again by every later read.
    failed: Option<Error>,
}

impl fmt::Debug for AttachmentReader<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentReader")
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

/// Whether the stream the device store holds has the length `manifest` names: one of another
/// length does not fit the attachment (`tampered`).
pub(super) fn length_fits(held: &StoredContent, manifest: &AttachmentManifest) -> bool {
    held.length == manifest.length
}

impl<'db> AttachmentReader<'db> {
    /// A reader of the first of `manifests` (the attachment shown, then the versions equal to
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
    /// download found missing.
    pub(super) fn open(db: &'db Database, manifests: Vec<AttachmentManifest>) -> Result<Self> {
        let mut found_tampered = false;
        let mut missing = None;
        let mut not_held = Vec::new();
        for manifest in manifests {
            if core::is_tampered(db, &manifest) {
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
            match Self::header(db, &manifest) {
                Ok((opener, sealed)) => {
                    return Ok(Self {
                        db,
                        manifest,
                        opener: Some(opener),
                        offset: STREAM_HEADER_LENGTH as u64,
                        sealed,
                        open: Zeroizing::new(Vec::with_capacity(STREAM_CHUNK_LENGTH)),
                        given: 0,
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
            core::want_download(db, manifest);
            let reason = if core::is_reachable(db) {
                "downloading"
            } else {
                "offline"
            };
            return Err(unavailable(reason));
        }
        if found_tampered {
            return Err(tampered());
        }
        if let Some(error) = missing {
            return Err(error);
        }
        if let Some((_, ContentState::Unavailable(Unavailable::NotFound))) = wanted {
            // Each is asked for again: a device that put one may have uploaded it since.
            for manifest in &not_held {
                core::want_download(db, manifest);
            }
            return Err(unavailable("notFound"));
        }
        Err(unavailable("noStore"))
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
        let key = Key::from_bytes(*manifest.key.as_bytes());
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

    /// Opens the next chunk into `open`; at the end of the stream, checks it was whole.
    fn next_chunk(&mut self) -> Result<()> {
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
                self.db,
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
        self.given = 0;
        let opener = self.opener.as_mut().expect("checked above");
        opener
            .open(&mut chunk, &mut self.open)
            .map_err(|_| tampered())
    }
}

impl io::Read for AttachmentReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.given < self.open.len() {
                let n = buf.len().min(self.open.len() - self.given);
                buf[..n].copy_from_slice(&self.open[self.given..self.given + n]);
                self.given += n;
                return Ok(n);
            }
            if let Some(error) = &self.failed {
                return Err(io::Error::other(error.clone()));
            }
            if self.ended || buf.is_empty() {
                return Ok(0);
            }
            if let Err(error) = self.next_chunk() {
                self.open.clear();
                self.opener = None;
                if error.kind() == ErrorKind::Tampered {
                    core::mark_tampered(self.db, &self.manifest);
                }
                self.failed = Some(error.clone());
                return Err(io::Error::other(error));
            }
        }
    }
}
