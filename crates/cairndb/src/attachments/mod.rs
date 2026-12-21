//! Attachments (`spec/data-model.md` section 4.1): files, such as photos and documents, kept
//! with a record under an attachment id. The record holds only their metadata; their content
//! is encrypted as a stream (`spec/encryption.md` section 10) and kept in the database's device
//! store (`spec/storage.md` section 15.2).
//!
//! Content is prepared first, outside any transaction, with
//! [`Attachments::prepare_attachment`]: it is read once, encrypted and stored, and gives a
//! [`PreparedAttachment`]. A write then puts it on a record, in a transaction like any other
//! write ([`AttachmentWrites`]). [`Attachments::read_attachment`] gives the content back as a
//! reader that checks it as it goes: the last bytes come only once the whole content matches
//! its hash.
//!
//! The attachment's key, the address of its stream and the stream's length stay inside
//! CairnDB: no call here gives them. The key is kept in the database file with the record, so
//! content on disk is as protected as the file: turn on the `encryption` feature to encrypt
//! the file at rest.
//!
//! In a database that does not sync, content stays on the device that prepared it. With
//! sync, the sync host ([`SyncHost`](crate::sync::SyncHost)) uploads it to the remote store
//! and downloads it on another device when a read asks for it, checked against its address
//! before any read opens it (`spec/sync.md` section 7.10).
//!
//! ```no_run
//! use cairndb::attachments::{AttachmentWrites, Attachments};
//! # fn run(db: &mut cairndb::Database, key: &str) -> cairndb::Result<()> {
//! let photo = std::fs::File::open("photo.jpg").expect("the file");
//! let size = photo.metadata().expect("its size").len();
//! let prepared = db.prepare_attachment("notes", "image/jpeg", size, photo)?;
//! db.write(|tx| tx.put_attachment("notes", key, Some("photo"), &prepared))?;
//! let mut content = Vec::new();
//! std::io::Read::read_to_end(&mut db.read_attachment("notes", key, "photo")?, &mut content)
//!     .expect("content that checks");
//! # Ok(())
//! # }
//! ```

mod prepare;
mod read;
mod write;

use std::collections::BTreeMap;
use std::fmt;

use cairndb_core::attachments::{self as core, AttachmentManifest, ContentId};

pub use cairndb_core::attachments::{
    AttachmentConflict, AttachmentInfo, AttachmentVersion, MAX_ATTACHMENT_SIZE,
};
pub use prepare::{AttachmentPreparer, PrepareOptions};
pub use read::{AttachmentChunks, AttachmentReader, ReadTry};

use crate::{Database, Error, ErrorKind, Result, Value, WriteId};

/// Content prepared in the device store, to put on a record of the collection it was prepared
/// for (`spec/data-model.md` section 4.1). It holds the attachment's key in memory, and wipes it
/// when dropped; nothing here gives the key.
///
/// It is put by one write: a second put fails, unless the transaction of the first failed.
/// Content no committed write puts is removed by [`Attachments::discard_attachment`], or when
/// the database opens next.
pub struct PreparedAttachment {
    collection: String,
    content: ContentId,
    manifest: AttachmentManifest,
}

impl PreparedAttachment {
    /// The media type, as the app gave it.
    #[must_use]
    pub fn media_type(&self) -> &str {
        &self.manifest.media_type
    }

    /// The content's length in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.manifest.size
    }

    /// The SHA-256 of the content.
    #[must_use]
    pub fn hash(&self) -> &[u8; 32] {
        &self.manifest.hash
    }

    /// The collection it is to be put in.
    #[must_use]
    pub fn collection(&self) -> &str {
        &self.collection
    }
}

impl fmt::Debug for PreparedAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedAttachment")
            .field("collection", &self.collection)
            .field("media_type", &self.manifest.media_type)
            .field("size", &self.manifest.size)
            .finish_non_exhaustive()
    }
}

/// Where an attachment's content is (`spec/data-model.md` section 4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContentState {
    /// On this device.
    Local,
    /// On this device, which put it in a collection that syncs; the remote store does not
    /// hold it yet.
    Uploading,
    /// Not on this device, in a database that syncs: in the remote store, or to be uploaded
    /// there by the device that put it. A read asks sync to download it.
    Remote,
    /// Not to be had; the reason says why.
    Unavailable(Unavailable),
}

/// Why an attachment's content cannot be had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unavailable {
    /// The remote store does not have it (the device that put it has not uploaded it yet, or
    /// it was lost), or bytes of it are missing from the device store.
    NotFound,
    /// The content is not on this device, and the database has no remote store: it does not
    /// sync, or the sync option `attachmentStore` is `none`.
    NoStore,
    /// The content does not fit the attachment (`spec/encryption.md` section 10).
    Tampered,
}

impl Unavailable {
    /// The reason's name as the spec writes it, such as `notFound`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NotFound => "notFound",
            Self::NoStore => "noStore",
            Self::Tampered => "tampered",
        }
    }
}

/// An attachment a record shows: its metadata and where its content is.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Attachment {
    /// Its id, media type, size and hash.
    pub info: AttachmentInfo,
    /// Where its content is.
    pub content: ContentState,
}

/// How [`AttachmentWrites::resolve_attachment`] resolves a conflict.
#[derive(Clone, Copy, Debug)]
pub enum Resolution<'a> {
    /// Keep one of the conflict's versions, by the write that holds it
    /// ([`AttachmentVersion::write`]). A version that is a removal removes the attachment.
    Version(WriteId),
    /// Put a prepared attachment.
    Put(&'a PreparedAttachment),
    /// Remove the attachment.
    Remove,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}

mod sealed {
    /// Keeps the attachment traits to this crate's types, so they may gain calls.
    pub trait Sealed {}
    impl Sealed for crate::Database {}
    impl Sealed for crate::Transaction<'_> {}
}

/// The attachment calls on a database: preparing content, reading it, and what a record's
/// attachments are.
pub trait Attachments: sealed::Sealed {
    /// Reads `size` bytes of `content` once, encrypts them and stores them on the device, and
    /// returns a prepared attachment to put in `collection`. It runs outside any transaction,
    /// in SQLite transactions of its own.
    ///
    /// # Errors
    ///
    /// - `invalidValue` if the collection does not turn attachments on, the media type does not
    ///   fit, `size` is above the collection's `maxSize`, or `content` ends at another length
    ///   (nothing is kept then);
    /// - `storage` if `content` fails to read, the operating system gives no secure random
    ///   bytes, or SQLite fails.
    fn prepare_attachment(
        &self,
        collection: &str,
        media_type: &str,
        size: u64,
        content: impl std::io::Read,
    ) -> Result<PreparedAttachment>;

    /// As [`Attachments::prepare_attachment`], with these settings.
    ///
    /// # Errors
    ///
    /// As [`Attachments::prepare_attachment`], and `invalidValue` for a padding minimum that
    /// is not a power of two from 4,096 to 1,048,576.
    fn prepare_attachment_with(
        &self,
        collection: &str,
        media_type: &str,
        size: u64,
        content: impl std::io::Read,
        options: PrepareOptions,
    ) -> Result<PreparedAttachment>;

    /// Starts preparing `size` bytes for `collection`, for content that arrives in pieces: the
    /// app gives them to the [`AttachmentPreparer`]. Otherwise as
    /// [`Attachments::prepare_attachment_with`].
    ///
    /// # Errors
    ///
    /// As [`Attachments::prepare_attachment_with`], without the content's errors.
    fn begin_attachment(
        &self,
        collection: &str,
        media_type: &str,
        size: u64,
        options: PrepareOptions,
    ) -> Result<AttachmentPreparer>;

    /// Removes prepared content that no committed write put. Content a committed write put is
    /// left as it is.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails.
    fn discard_attachment(&self, attachment: PreparedAttachment) -> Result<()>;

    /// The attachments a record shows, in order of id, with where their content is. An
    /// attachment in conflict shows its latest version, or nothing when that is a removal.
    ///
    /// # Errors
    ///
    /// `notFound` if the record does not exist; `invalidValue` if there is no such collection,
    /// or it does not turn attachments on.
    fn attachments(&self, collection: &str, key: &str) -> Result<Vec<Attachment>>;

    /// A record's open attachment conflicts, by attachment id.
    ///
    /// # Errors
    ///
    /// As [`Attachments::attachments`].
    fn attachment_conflicts(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<BTreeMap<String, AttachmentConflict>>;

    /// The content of the attachment a record shows under `id`, as a reader. It checks the
    /// content as it reads: a read that finds it does not fit the attachment fails with
    /// `tampered` before the end, and so does every later read of it. When equal versions are
    /// current, a read uses the next one's content when the first one's is not on the device
    /// or found not to fit.
    ///
    /// # Errors
    ///
    /// - `notFound` if the record does not exist or shows no attachment `id`;
    /// - `attachmentUnavailable` if the content is not on the device: `noStore` when the
    ///   database does not sync; `downloading` when it does, until sync has downloaded it (the
    ///   read asks for it, [`SyncHost::transfer`](crate::sync::SyncHost::transfer)
    ///   starts the download, and `HostUpdate::AttachmentDownloaded` says it is held); `notFound` when a download found the remote store does not
    ///   hold it, or bytes of it are missing from the device store;
    /// - `tampered` if every content to be had was found not to fit;
    /// - `invalidValue` if there is no such collection.
    fn read_attachment(
        &self,
        collection: &str,
        key: &str,
        id: &str,
    ) -> Result<AttachmentReader<'_>>;

    /// As [`Attachments::read_attachment`], giving the content chunk by chunk without holding
    /// the database between them. `read_try` is [`ReadTry::Only`], or says which try this is of a
    /// read that waits for its content.
    ///
    /// # Errors
    ///
    /// As [`Attachments::read_attachment`].
    fn open_attachment(
        &self,
        collection: &str,
        key: &str,
        id: &str,
        read_try: ReadTry,
    ) -> Result<AttachmentChunks>;

    /// Removes the device's copy of the content of the attachment a record shows under `id`
    /// if the remote store said it holds it whole, when it was uploaded or downloaded. It does
    /// nothing to other content. The store is not asked again: content it lost since is lost.
    /// With the sync option `attachmentDownload`, the content may be downloaded again without a
    /// read. Returns whether it removed any content.
    ///
    /// # Errors
    ///
    /// As [`Attachments::read_attachment`], without the content's errors.
    fn release_attachment(&self, collection: &str, key: &str, id: &str) -> Result<bool>;
}

/// The attachment writes of a transaction. Each is a write of the record.
pub trait AttachmentWrites: sealed::Sealed {
    /// Inserts a record with prepared attachments, by attachment id, and returns its key.
    ///
    /// # Errors
    ///
    /// As [`Transaction::insert`](crate::Transaction::insert), and as [`AttachmentWrites::put_attachment`] for each
    /// attachment.
    fn insert_with_attachments(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
        attachments: &BTreeMap<String, &PreparedAttachment>,
    ) -> Result<String>;

    /// Puts a prepared attachment on a record that exists, under `id`, or under a new id when
    /// `id` is `None`, replacing the one with that id. Returns the id.
    ///
    /// # Errors
    ///
    /// - `notFound` if the record does not exist;
    /// - `invalidValue` if the collection does not turn attachments on, the attachment was
    ///   prepared for another collection or in another database, a write already put it, its
    ///   content is gone (discarded, or removed when the database opened again), its size is
    ///   above the collection's `maxSize` now, or the id is not 1 to 255 bytes without U+0000.
    fn put_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: Option<&str>,
        attachment: &PreparedAttachment,
    ) -> Result<String>;

    /// Removes an attachment. With an open conflict on it, this closes the conflict.
    ///
    /// # Errors
    ///
    /// `notFound` if the record does not exist, or shows no attachment `id` and has no open
    /// conflict on it; `invalidValue` if the collection does not turn attachments on.
    fn remove_attachment(&mut self, collection: &str, key: &str, id: &str) -> Result<()>;

    /// Resolves an attachment's conflict with one of its versions, a prepared attachment, or
    /// none.
    ///
    /// # Errors
    ///
    /// `noConflict` if the attachment has no open conflict on this device; `notFound` if the
    /// record does not exist or the write is not one of the conflict's versions;
    /// `invalidValue` as [`AttachmentWrites::put_attachment`].
    fn resolve_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: &str,
        resolution: Resolution<'_>,
    ) -> Result<()>;
}

impl Attachments for Database {
    fn prepare_attachment(
        &self,
        collection: &str,
        media_type: &str,
        size: u64,
        content: impl std::io::Read,
    ) -> Result<PreparedAttachment> {
        self.prepare_attachment_with(collection, media_type, size, content, PrepareOptions::new())
    }

    fn prepare_attachment_with(
        &self,
        collection: &str,
        media_type: &str,
        size: u64,
        content: impl std::io::Read,
        options: PrepareOptions,
    ) -> Result<PreparedAttachment> {
        prepare::prepare(self, collection, media_type, size, content, options)
    }

    fn begin_attachment(
        &self,
        collection: &str,
        media_type: &str,
        size: u64,
        options: PrepareOptions,
    ) -> Result<AttachmentPreparer> {
        AttachmentPreparer::begin(self, collection, media_type, size, options)
    }

    fn discard_attachment(&self, attachment: PreparedAttachment) -> Result<()> {
        core::discard(self, attachment.content, Some(&attachment.manifest.address))
    }

    fn attachments(&self, collection: &str, key: &str) -> Result<Vec<Attachment>> {
        core::check_collection(self, collection)?;
        core::attachments(self, collection, key)?
            .into_iter()
            .map(|info| {
                let manifests = core::manifests(self, collection, key, &info.id)?;
                let content = content_state(self, &manifests)?;
                Ok(Attachment { info, content })
            })
            .collect()
    }

    fn attachment_conflicts(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<BTreeMap<String, AttachmentConflict>> {
        core::conflicts(self, collection, key)
    }

    fn read_attachment(
        &self,
        collection: &str,
        key: &str,
        id: &str,
    ) -> Result<AttachmentReader<'_>> {
        let chunks = self.open_attachment(collection, key, id, ReadTry::Only)?;
        Ok(AttachmentReader::new(self, chunks))
    }

    fn open_attachment(
        &self,
        collection: &str,
        key: &str,
        id: &str,
        read_try: ReadTry,
    ) -> Result<AttachmentChunks> {
        let manifests = core::manifests(self, collection, key, id)?;
        AttachmentChunks::open(self, manifests, read_try)
    }

    fn release_attachment(&self, collection: &str, key: &str, id: &str) -> Result<bool> {
        let mut released = false;
        for manifest in core::manifests(self, collection, key, id)? {
            released |= core::release(self, &manifest.address)?;
        }
        Ok(released)
    }
}

/// Where content the device does not hold is: `noStore` in a database with no remote store,
/// `notFound` once a download found the remote store does not hold it, `remote` otherwise.
pub(super) fn not_held(db: &Database, manifest: &AttachmentManifest) -> Result<ContentState> {
    Ok(if !core::has_store(db)? {
        ContentState::Unavailable(Unavailable::NoStore)
    } else if core::is_missing(db, &manifest.address, manifest.length) {
        ContentState::Unavailable(Unavailable::NotFound)
    } else {
        ContentState::Remote
    })
}

/// Where the content of an attachment is, given the attachment it shows and its equal
/// versions: the first one whose content is on the device, else the first one's state.
fn content_state(db: &Database, manifests: &[AttachmentManifest]) -> Result<ContentState> {
    let mut first = None;
    for manifest in manifests {
        let state = if core::is_tampered(db, manifest) {
            ContentState::Unavailable(Unavailable::Tampered)
        } else {
            match core::content(db, &manifest.address)? {
                // Only a checked stream's length is compared: a download not yet whole has
                // the length some attachment asked for, which may be another's.
                Some(held) if held.checked() && !read::length_fits(&held, manifest) => {
                    ContentState::Unavailable(Unavailable::Tampered)
                }
                Some(held) if held.whole() => {
                    return Ok(if core::uploading(db, &manifest.address)? {
                        ContentState::Uploading
                    } else {
                        ContentState::Local
                    });
                }
                _ => not_held(db, manifest)?,
            }
        };
        first.get_or_insert(state);
    }
    Ok(first.unwrap_or(ContentState::Unavailable(Unavailable::NoStore)))
}
