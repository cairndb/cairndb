//! Reading a record's attachments and their conflicts from `cairn_attachments`
//! (`spec/storage.md` section 15.2, `spec/data-model.md` section 4.1).
//!
//! What the app reads is an attachment's id, media type, size and hash. The key, the address
//! and the stream length stay in the core and the attachments add-on.

use std::collections::BTreeMap;

use rusqlite::params;

use super::AttachmentManifest;
use crate::database::{Database, View};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::WriteId;
use crate::platform::DeviceId;
use crate::sort::sort_by_key;
use crate::storage::derived::attachment_role;

/// An attachment as the app sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentInfo {
    /// The attachment id.
    pub id: String,
    /// The media type, as the app gave it.
    pub media_type: String,
    /// The content's length in bytes.
    pub size: u64,
    /// The SHA-256 of the content.
    pub hash: [u8; 32],
}

/// One attachment id's open conflict (`spec/merge-rules.md` section 5.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentConflict {
    /// The attachment before the competing changes; `None` if there was none.
    pub base: Option<AttachmentInfo>,
    /// The competing versions, one per distinct value, in write order, latest last. The record
    /// shows the latest.
    pub versions: Vec<AttachmentVersion>,
    /// The attachment the record shows meanwhile: the latest version's; `None` when that is a
    /// removal (`spec/merge-rules.md` section 5.7).
    pub provisional: Option<AttachmentInfo>,
}

/// One version of an attachment conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentVersion {
    /// The attachment it puts; `None` for a removal.
    pub value: Option<AttachmentInfo>,
    /// The person who wrote it. Always `None` until the shared spaces add-on.
    pub author: Option<String>,
    /// The device that wrote it.
    pub device: DeviceId,
    /// When: the wall part of the write's clock reading.
    pub time: i64,
    /// The write: give it to [`resolve`](super::api::resolve) to keep this version.
    pub write: WriteId,
}

/// One `cairn_attachments` row with the write and change it names.
pub(super) struct Row {
    pub role: i64,
    pub wall: i64,
    pub count: i64,
    pub device: DeviceId,
    pub number: i64,
    pub value: Option<AttachmentManifest>,
}

impl Row {
    fn order_key(&self) -> (i64, i64, DeviceId, i64) {
        (self.wall, self.count, self.device, self.number)
    }

    fn equal(&self, other: &Self) -> bool {
        super::same_change(self.value.as_ref(), other.value.as_ref())
    }

    fn write(&self) -> WriteId {
        WriteId {
            device: self.device,
            number: u64::try_from(self.number).unwrap_or(0),
        }
    }
}

/// One attachment id's rows: its base, if any, and its versions in write order.
pub(super) struct Rows {
    pub base: Option<Row>,
    pub versions: Vec<Row>,
}

impl Rows {
    /// Whether the id has an open conflict: versions that are not all equal.
    pub fn conflict(&self) -> bool {
        self.versions
            .last()
            .is_some_and(|latest| self.versions.iter().any(|v| !v.equal(latest)))
    }

    /// The attachment the record shows: the latest version's, if it is a put.
    pub fn shown(&self) -> Option<&AttachmentManifest> {
        self.versions.last()?.value.as_ref()
    }

    /// The attachment the record shows, then every version equal to it, the latest first;
    /// nothing if it shows none.
    fn into_manifests(self) -> Vec<AttachmentManifest> {
        if self.shown().is_none() {
            return Vec::new();
        }
        let mut out: Vec<AttachmentManifest> = Vec::with_capacity(self.versions.len());
        for m in self.versions.into_iter().rev().filter_map(|v| v.value) {
            if out.first().is_none_or(|shown| m.same_content(shown)) {
                out.push(m);
            }
        }
        out
    }
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

pub(crate) fn info(id: &str, manifest: &AttachmentManifest) -> AttachmentInfo {
    AttachmentInfo {
        id: id.to_owned(),
        media_type: manifest.media_type.clone(),
        size: manifest.size,
        hash: manifest.hash,
    }
}

#[cfg(test)]
thread_local! {
    /// How many rows [`rows`] and [`rows_of`] read on this thread, for the tests of their cost.
    pub(super) static ROWS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The rows of a record's attachments, without their order or their record.
const ROWS: &str = "SELECT a.id, a.role, w.wall, w.count, d.id, a.number, c.value
     FROM cairn_attachments a
     JOIN cairn_writes w ON w.dev = a.dev AND w.number = a.number
     JOIN cairn_devices d ON d.dev = a.dev
     JOIN cairn_attachment_changes c ON c.dev = a.dev AND c.number = a.number AND c.id = a.id
     WHERE a.collection = ?1 AND a.key = ?2";

/// A record's attachment rows, by id.
fn rows(db: &Database, view: &View<'_>, key: &str) -> Result<BTreeMap<String, Rows>> {
    let mut statement = db.conn.prepare_cached(ROWS)?;
    by_id(statement.query(params![view.id, key])?)
}

/// The rows of the attachment `id` of a record, if it has any. It reads those only, so that a
/// step for each attachment of a record costs no more for each when there are many.
pub(super) fn rows_of(db: &Database, view: &View<'_>, key: &str, id: &str) -> Result<Option<Rows>> {
    let mut statement = db.conn.prepare_cached(&format!("{ROWS} AND a.id = ?3"))?;
    Ok(by_id(statement.query(params![view.id, key, id])?)?.remove(id))
}

fn by_id(mut found: rusqlite::Rows<'_>) -> Result<BTreeMap<String, Rows>> {
    let mut out: BTreeMap<String, Rows> = BTreeMap::new();
    while let Some(r) = found.next()? {
        #[cfg(test)]
        ROWS_READ.set(ROWS_READ.get() + 1);
        let id: String = r.get(0)?;
        let device: Vec<u8> = r.get(4)?;
        let value: Vec<u8> = r.get(6)?;
        let row = Row {
            role: r.get(1)?,
            wall: r.get(2)?,
            count: r.get(3)?,
            device: device
                .try_into()
                .map_err(|_| corrupt("a device id that is not 16 bytes"))?,
            number: r.get(5)?,
            value: AttachmentManifest::from_stored(&value)?,
        };
        let rows = out.entry(id).or_insert(Rows {
            base: None,
            versions: Vec::new(),
        });
        if row.role == attachment_role::BASE {
            rows.base = Some(row);
        } else {
            rows.versions.push(row);
        }
    }
    for rows in out.values_mut() {
        sort_by_key(&mut rows.versions, Row::order_key);
    }
    Ok(out)
}

/// Whether one of a record's attachment ids has an open conflict: versions whose media type,
/// size and hash are not all those of the latest (as [`Rows::conflict`]). It compares the
/// first three items of each stored value and never decodes keys or addresses.
pub(crate) fn any_conflict(db: &Database, view: &View<'_>, key: &str) -> Result<bool> {
    let mut statement = db.conn.prepare_cached(
        "SELECT a.id, c.value
         FROM cairn_attachments a
         JOIN cairn_writes w ON w.dev = a.dev AND w.number = a.number
         JOIN cairn_devices d ON d.dev = a.dev
         JOIN cairn_attachment_changes c ON c.dev = a.dev AND c.number = a.number AND c.id = a.id
         WHERE a.collection = ?1 AND a.key = ?2 AND a.role = ?3
         ORDER BY a.id, w.wall, w.count, d.id, a.number",
    )?;
    let mut found = statement.query(params![view.id, key, attachment_role::VERSION])?;
    // Each id's versions in write order: the content of each, then of the latest.
    let mut id: Option<String> = None;
    let mut contents: Vec<Option<Vec<u8>>> = Vec::new();
    let differ = |contents: &[Option<Vec<u8>>]| {
        contents
            .last()
            .is_some_and(|latest| contents.iter().any(|c| c != latest))
    };
    while let Some(r) = found.next()? {
        let this: String = r.get(0)?;
        if id.as_deref() != Some(this.as_str()) {
            if differ(&contents) {
                return Ok(true);
            }
            contents.clear();
            id = Some(this);
        }
        let value = r
            .get_ref(1)?
            .as_blob()
            .map_err(|_| corrupt("an attachment value that is not bytes"))?;
        contents.push(content_of(value)?.map(<[u8]>::to_vec));
    }
    Ok(differ(&contents))
}

/// The CBOR of a stored value's media type, size and hash, or `None` for a removal. The log
/// holds deterministic CBOR, so two puts have the same content exactly when these bytes are
/// equal.
fn content_of(value: &[u8]) -> Result<Option<&[u8]>> {
    if value == super::NULL {
        return Ok(None);
    }
    let mut walker = crate::encoding::cbor::Walker::new(value);
    let read = (|| {
        let (major, items) = walker.head()?;
        let start = value.len() - walker.rest();
        for _ in 0..3 {
            walker.skip()?;
        }
        Ok::<_, crate::encoding::cbor::DecodeError>((major == 4 && items == 6, start))
    })();
    match read {
        Ok((true, start)) => Ok(Some(&value[start..value.len() - walker.rest()])),
        _ => Err(corrupt("an attachment that does not fit its form")),
    }
}

impl Database {
    /// The attachments a record shows, in order of id: each one's id, media type, size and
    /// hash (`spec/data-model.md` section 4.1). An attachment in conflict shows its latest
    /// version, or nothing when that is a removal.
    ///
    /// # Errors
    ///
    /// `notFound` if the record does not exist; `invalidValue` if there is no such collection.
    pub(crate) fn attachments(&self, collection: &str, key: &str) -> Result<Vec<AttachmentInfo>> {
        let view = self.view(collection)?;
        self.must_have_record(&view, key)?;
        Ok(rows(self, &view, key)?
            .iter()
            .filter_map(|(id, rows)| rows.shown().map(|m| info(id, m)))
            .collect())
    }

    /// A record's open attachment conflicts, by attachment id (`spec/merge-rules.md`
    /// section 5.7). Apart from its field conflicts, so a field and an attachment of one name
    /// never mix.
    ///
    /// # Errors
    ///
    /// As [`attachments`](super::api::attachments).
    pub(crate) fn attachment_conflicts(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<BTreeMap<String, AttachmentConflict>> {
        let view = self.view(collection)?;
        self.must_have_record(&view, key)?;
        let mut out = BTreeMap::new();
        for (id, rows) in rows(self, &view, key)? {
            if !rows.conflict() {
                continue;
            }
            // Equal versions count as one: the latest of them stands for them all.
            let mut versions: Vec<&Row> = Vec::new();
            for v in rows.versions.iter().rev() {
                if !versions.iter().any(|o| o.equal(v)) {
                    versions.push(v);
                }
            }
            versions.reverse();
            let versions: Vec<AttachmentVersion> = versions
                .into_iter()
                .map(|v| AttachmentVersion {
                    value: v.value.as_ref().map(|m| info(&id, m)),
                    author: None,
                    device: v.device,
                    time: v.wall,
                    write: v.write(),
                })
                .collect();
            let base = rows
                .base
                .as_ref()
                .and_then(|b| b.value.as_ref())
                .map(|m| info(&id, m));
            let provisional = versions.last().and_then(|v| v.value.clone());
            out.insert(
                id,
                AttachmentConflict {
                    base,
                    versions,
                    provisional,
                },
            );
        }
        Ok(out)
    }

    /// The attachment a record shows under `id`, then every current version equal to it, the
    /// latest first: the contents a read may use, in the order it tries them
    /// (`spec/storage.md` section 15.2).
    ///
    /// **For the attachments add-on only.** The result holds the attachment key, address and
    /// stream length, which never reach the app.
    ///
    /// # Errors
    ///
    /// `notFound` if the record does not exist or shows no attachment of that id;
    /// `invalidValue` if there is no such collection.
    pub(crate) fn attachment_manifests(
        &self,
        collection: &str,
        key: &str,
        id: &str,
    ) -> Result<Vec<AttachmentManifest>> {
        let view = self.view(collection)?;
        self.must_have_record(&view, key)?;
        let manifests = rows_of(self, &view, key, id)?.map_or_else(Vec::new, Rows::into_manifests);
        if manifests.is_empty() {
            return err(
                ErrorKind::NotFound,
                format!("`{key}` shows no attachment `{id}`"),
            );
        }
        Ok(manifests)
    }

    /// What [`Database::attachment_manifests`] gives for each attachment a record shows, in
    /// order of id, from one read of the record's rows.
    ///
    /// **For the attachments add-on only**, as that is.
    ///
    /// # Errors
    ///
    /// As [`attachments`](super::api::attachments).
    pub(crate) fn all_attachment_manifests(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<Vec<(String, Vec<AttachmentManifest>)>> {
        let view = self.view(collection)?;
        self.must_have_record(&view, key)?;
        Ok(rows(self, &view, key)?
            .into_iter()
            .map(|(id, rows)| (id, rows.into_manifests()))
            .filter(|(_, manifests)| !manifests.is_empty())
            .collect())
    }

    /// Fails with `notFound` if the record does not exist.
    pub(super) fn must_have_record(&self, view: &View<'_>, key: &str) -> Result<()> {
        let sql = format!(
            "SELECT 1 FROM {} WHERE key = ?1",
            crate::storage::table(view.id)
        );
        let exists = self.conn.prepare_cached(&sql)?.exists([key])?;
        if exists {
            Ok(())
        } else {
            err(
                ErrorKind::NotFound,
                format!("collection `{}` has no record `{key}`", view.name),
            )
        }
    }
}
