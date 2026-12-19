//! The attachment writes of a transaction: each checks the prepared attachment it puts, then
//! makes the core's write.

use std::collections::BTreeMap;

use cairndb_core::attachments::{self as core, AttachmentManifest};

use super::{AttachmentWrites, PreparedAttachment, Resolution, invalid};
use crate::{Result, Transaction, Value};

/// The prepared attachment's manifest, if it may be put in `collection` by this write.
fn to_put<'a>(
    tx: &Transaction<'_>,
    collection: &str,
    attachment: &'a PreparedAttachment,
) -> Result<&'a AttachmentManifest> {
    if attachment.collection != collection {
        return Err(invalid(format!(
            "the attachment was prepared for collection `{}`, not `{collection}`",
            attachment.collection
        )));
    }
    if core::is_named(tx, &attachment.manifest.address)? {
        return Err(invalid("a write already put this prepared attachment"));
    }
    if !core::is_prepared(tx, attachment.content, &attachment.manifest.address)? {
        return Err(invalid(
            "the prepared attachment's content is not in this database: it was prepared in \
             another one, discarded, or removed when the database opened again",
        ));
    }
    Ok(&attachment.manifest)
}

impl AttachmentWrites for Transaction<'_> {
    fn insert_with_attachments(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
        attachments: &BTreeMap<String, &PreparedAttachment>,
    ) -> Result<String> {
        let mut manifests = BTreeMap::new();
        for (id, attachment) in attachments {
            let manifest = to_put(self, collection, attachment)?;
            if manifests
                .values()
                .any(|m: &&AttachmentManifest| m.address == manifest.address)
            {
                return Err(invalid("one prepared attachment is put under two ids"));
            }
            manifests.insert(id.clone(), manifest);
        }
        core::insert(self, collection, record, &manifests)
    }

    fn put_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: Option<&str>,
        attachment: &PreparedAttachment,
    ) -> Result<String> {
        let manifest = to_put(self, collection, attachment)?;
        core::put(self, collection, key, id, manifest)
    }

    fn remove_attachment(&mut self, collection: &str, key: &str, id: &str) -> Result<()> {
        core::remove(self, collection, key, id)
    }

    fn resolve_attachment(
        &mut self,
        collection: &str,
        key: &str,
        id: &str,
        resolution: Resolution<'_>,
    ) -> Result<()> {
        let choice = match resolution {
            Resolution::Version(write) => core::AttachmentChoice::Version(write),
            Resolution::Put(attachment) => {
                core::AttachmentChoice::Put(to_put(self, collection, attachment)?)
            }
            Resolution::Remove => core::AttachmentChoice::Remove,
        };
        core::resolve(self, collection, key, id, choice)
    }
}
