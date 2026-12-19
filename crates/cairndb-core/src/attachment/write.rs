//! Putting, removing and resolving attachments (`spec/data-model.md` section 4.1): each is a
//! write of the record with one attachment change (`spec/storage.md` section 15.2).
//!
//! The core takes a put's attachment as the attachments add-on prepared it, with its key,
//! address and stream length; the add-on keeps those from the app.

use std::borrow::Borrow;
use std::collections::BTreeMap;

use super::read::rows;
use super::{AttachmentManifest, NULL, check_id, length_allowed, media_type_fits};
use crate::database::View;
use crate::error::{ErrorKind, Result, err};
use crate::merge::WriteId;
use crate::schema::AttachmentSettings;
use crate::storage::kind;
use crate::value::Value;
use crate::write::{AttachmentChange, Transaction, uuid_v7};

/// How to resolve an attachment's conflict (`spec/data-model.md` section 4.1).
#[derive(Clone, Copy, Debug)]
pub enum AttachmentChoice<'a> {
    /// Keep one of the conflict's versions: the write that holds it, as
    /// [`crate::AttachmentVersion::write`] gives it. A version that is a removal removes the
    /// attachment.
    Version(WriteId),
    /// Put a new attachment, as the attachments add-on prepared it.
    Put(&'a AttachmentManifest),
    /// Remove the attachment.
    Remove,
}

/// The collection's attachment settings, or `invalidValue` if it does not turn attachments on.
pub(crate) fn settings<'v>(view: &'v View<'_>) -> Result<&'v AttachmentSettings> {
    view.def.attachments.as_ref().map_or_else(
        || {
            err(
                ErrorKind::InvalidValue,
                format!("collection `{}` does not turn attachments on", view.name),
            )
        },
        Ok,
    )
}

/// Checks the media type and size of content this device prepares or puts, against its
/// collection's settings.
pub(crate) fn check_content(
    settings: &AttachmentSettings,
    media_type: &str,
    size: u64,
) -> Result<()> {
    if !media_type_fits(media_type) {
        return err(
            ErrorKind::InvalidValue,
            "a media type is 3 to 255 characters from U+0020 to U+007E, with a `/`",
        );
    }
    if size > settings.max_size {
        return err(
            ErrorKind::InvalidValue,
            format!(
                "an attachment of {size} bytes is larger than the collection's maxSize ({} bytes)",
                settings.max_size
            ),
        );
    }
    Ok(())
}

/// Checks an attachment this device puts, against its collection's settings.
fn check_put(settings: &AttachmentSettings, manifest: &AttachmentManifest) -> Result<()> {
    check_content(settings, &manifest.media_type, manifest.size)?;
    if !length_allowed(manifest.size, manifest.length) {
        return err(
            ErrorKind::InvalidValue,
            "the attachment's stream length is not one its size allows",
        );
    }
    Ok(())
}

impl Transaction<'_> {
    /// Inserts a record with attachments, and returns its key. `attachments` maps each
    /// attachment id to the attachment to put. See [`Transaction::insert`] for the record.
    ///
    /// # Errors
    ///
    /// As [`Transaction::insert`], and `invalidValue` if the collection does not turn
    /// attachments on, or an id or attachment does not fit (`spec/data-model.md` section 4.1).
    pub(crate) fn insert_with_attachments<M: Borrow<AttachmentManifest>>(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
        attachments: &BTreeMap<String, M>,
    ) -> Result<String> {
        let result = self.insert_with_attachments_unguarded(collection, record, attachments);
        self.guard(result)
    }

    fn insert_with_attachments_unguarded<M: Borrow<AttachmentManifest>>(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
        attachments: &BTreeMap<String, M>,
    ) -> Result<String> {
        let view = self.db.view(collection)?;
        let changes = if attachments.is_empty() {
            Vec::new()
        } else {
            let settings = settings(&view)?;
            let mut changes = Vec::with_capacity(attachments.len());
            for (id, manifest) in attachments {
                let manifest = manifest.borrow();
                check_id(id)?;
                check_put(settings, manifest)?;
                changes.push(AttachmentChange {
                    id: id.clone(),
                    rule: settings.rule.clone(),
                    value: manifest.to_cbor(),
                });
            }
            changes
        };
        self.insert_with(collection, record, changes)
    }

    /// Puts an attachment on a record that exists, under `id`, or under a new `UUIDv7` when
    /// `id` is `None`; replaces the one with that id. Returns the id.
    ///
    /// # Errors
    ///
    /// - `notFound` if the record does not exist;
    /// - `invalidValue` if the collection does not turn attachments on, the id is not 1 to 255
    ///   bytes without U+0000, the media type does not fit, the size is above the collection's
    ///   `maxSize`, or the stream length is not one the size allows.
    pub(crate) fn put_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: Option<&str>,
        attachment: &AttachmentManifest,
    ) -> Result<String> {
        let result = self.put_attachment_unguarded(collection, key, id, attachment);
        self.guard(result)
    }

    fn put_attachment_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        id: Option<&str>,
        attachment: &AttachmentManifest,
    ) -> Result<String> {
        let db = self.db;
        let view = db.view(collection)?;
        let settings = settings(&view)?;
        let id = match id {
            Some(id) => id.to_owned(),
            None => uuid_v7(db)?,
        };
        check_id(&id)?;
        check_put(settings, attachment)?;
        self.must_exist(&view, key)?;
        let change = AttachmentChange {
            id: id.clone(),
            rule: settings.rule.clone(),
            value: attachment.to_cbor(),
        };
        self.push_with_attachments(&view, kind::UPDATE, key, Vec::new(), vec![change])?;
        Ok(id)
    }

    /// Removes an attachment. With an open conflict on it, this closes the conflict, as any
    /// write that saw every version does.
    ///
    /// # Errors
    ///
    /// - `notFound` if the record does not exist, or shows no attachment `id` and has no open
    ///   conflict on it;
    /// - `invalidValue` if the collection does not turn attachments on.
    pub(crate) fn remove_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: &str,
    ) -> Result<()> {
        let result = self.remove_attachment_unguarded(collection, key, id);
        self.guard(result)
    }

    fn remove_attachment_unguarded(&mut self, collection: &str, key: &str, id: &str) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let settings = settings(&view)?;
        self.must_exist(&view, key)?;
        let held = rows(db, &view, key)?;
        let present = held
            .get(id)
            .is_some_and(|rows| rows.shown().is_some() || rows.conflict());
        if !present {
            return err(
                ErrorKind::NotFound,
                format!("`{key}` has no attachment `{id}`"),
            );
        }
        let change = AttachmentChange {
            id: id.to_owned(),
            rule: settings.rule.clone(),
            value: NULL.to_vec(),
        };
        self.push_with_attachments(&view, kind::UPDATE, key, Vec::new(), vec![change])
    }

    /// Resolves an attachment's conflict (`spec/merge-rules.md` section 7) with one of its
    /// versions, a new attachment, or none.
    ///
    /// # Errors
    ///
    /// - `noConflict` if the attachment has no open conflict on this device;
    /// - `notFound` if the record does not exist, or a version names a write that is not one of
    ///   the conflict's versions;
    /// - `invalidValue` as [`Transaction::put_attachment`] for a new attachment.
    pub(crate) fn resolve_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: &str,
        choice: AttachmentChoice<'_>,
    ) -> Result<()> {
        let result = self.resolve_attachment_unguarded(collection, key, id, choice);
        self.guard(result)
    }

    fn resolve_attachment_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        id: &str,
        choice: AttachmentChoice<'_>,
    ) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let settings = settings(&view)?;
        self.must_exist(&view, key)?;
        let held = rows(db, &view, key)?;
        let Some(rows) = held.get(id).filter(|rows| rows.conflict()) else {
            return err(
                ErrorKind::NoConflict,
                format!("attachment `{id}` of `{key}` has no open conflict"),
            );
        };
        let value = match choice {
            AttachmentChoice::Version(write) => {
                let version = rows
                    .versions
                    .iter()
                    .find(|v| {
                        v.device == write.device
                            && u64::try_from(v.number).ok() == Some(write.number)
                    })
                    .ok_or_else(|| {
                        crate::error::Error::new(
                            ErrorKind::NotFound,
                            format!("that write is not a version of attachment `{id}`"),
                        )
                    })?;
                version
                    .value
                    .as_ref()
                    .map_or_else(|| NULL.to_vec(), AttachmentManifest::to_cbor)
            }
            AttachmentChoice::Put(manifest) => {
                check_put(settings, manifest)?;
                manifest.to_cbor()
            }
            AttachmentChoice::Remove => NULL.to_vec(),
        };
        let change = AttachmentChange {
            id: id.to_owned(),
            rule: settings.rule.clone(),
            value,
        };
        self.push_with_attachments(&view, kind::RESOLVE, key, Vec::new(), vec![change])
    }
}
