//! Tests of the device store (`spec/storage.md` section 15.2, "Content"): preparing, what is
//! kept while in use, what leaves the store when it leaves use, releasing, and the clean-up of
//! prepared content at open. Also the attachments of history entries and the provisional
//! attachment of a conflict.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::api::{self, ContentId};
use super::stream_length::stream_length;
use super::{AttachmentKey, AttachmentManifest};
use crate::merge::exchange::Entry;
use crate::{Database, ErrorKind, Location, Schema, TestPlatform, Value};

fn schema(local: bool) -> Schema {
    Schema::parse(&format!(
        r#"{{"version": 1, "collections": {{"notes": {{"primaryKey": "id", "local": {local},
            "attachments": true,
            "fields": {{"id": {{"type": "string"}}, "text": {{"type": "string"}}}}}}}}}}"#
    ))
    .unwrap()
}

fn open_at(location: Location<'_>, platform: &Arc<TestPlatform>, local: bool) -> Database {
    Database::open(
        location,
        "test",
        &[schema(local)],
        Box::new(Arc::clone(platform)),
    )
    .unwrap()
}

fn open(device: u8, local: bool) -> Database {
    let platform = Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
    open_at(Location::Memory, &platform, local)
}

fn note(id: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("id".to_owned(), Value::from(id))])
}

/// Prepares a "stream" of `length` bytes of `fill` (the core never decrypts it) and returns its
/// content id and an attachment that names it, of content `content`.
fn prepare(db: &Database, fill: u8, content: &str) -> (ContentId, AttachmentManifest) {
    let size = content.len() as u64;
    let length = stream_length(size, 4_096).unwrap();
    let id = api::prepare_begin(db, length).unwrap();
    let stream = vec![fill; usize::try_from(length).unwrap()];
    for part in stream.chunks(3_000) {
        api::prepare_part(db, id, part).unwrap();
    }
    let address: [u8; 32] = Sha256::digest(&stream).into();
    api::prepare_end(db, id, &address).unwrap();
    let manifest = AttachmentManifest {
        media_type: "image/png".to_owned(),
        size,
        hash: Sha256::digest(content.as_bytes()).into(),
        key: AttachmentKey::new([fill; 32]),
        address,
        length,
    };
    (id, manifest)
}

fn unused(db: &Database) -> BTreeSet<[u8; 32]> {
    let mut statement = db.conn.prepare("SELECT address FROM cairn_unused").unwrap();
    statement
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|a| a.unwrap().try_into().unwrap())
        .collect()
}

fn set_syncs(db: &Database) {
    db.conn
        .execute(
            "INSERT INTO cairn_meta (name, value) VALUES ('syncId', zeroblob(16))",
            [],
        )
        .unwrap();
}

fn set_remote(db: &Database, address: &[u8; 32]) {
    db.conn
        .execute(
            "UPDATE cairn_contents SET remote = 1 WHERE address = ?1",
            [&address[..]],
        )
        .unwrap();
}

fn put(db: &mut Database, key: &str, id: &str, manifest: &AttachmentManifest) {
    db.write(|tx| api::put(tx, "notes", key, Some(id), manifest))
        .unwrap();
}

#[test]
fn prepared_content_is_kept_and_read_back_in_parts() {
    let db = open(b'A', false);
    let (id, m) = prepare(&db, 7, "hello");
    let state = api::content(&db, &m.address).unwrap().unwrap();
    assert_eq!(
        (state.length, state.stored, state.own, state.remote),
        (m.length, m.length, true, false)
    );
    assert!(state.whole());
    let mut out = Vec::new();
    while (out.len() as u64) < m.length {
        let before = out.len();
        api::read(&db, &m.address, out.len() as u64, &mut out).unwrap();
        assert!(out.len() > before);
    }
    assert_eq!(out, vec![7; usize::try_from(m.length).unwrap()]);
    // Past the end: nothing.
    api::read(&db, &m.address, m.length, &mut out).unwrap();
    assert_eq!(out.len() as u64, m.length);
    // A part past the length, and one after the end, are refused.
    let other = api::prepare_begin(&db, 4).unwrap();
    let error = api::prepare_part(&db, other, &[1; 5]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert_eq!(
        api::prepare_part(&db, id, &[1]).unwrap_err().kind(),
        ErrorKind::InvalidValue
    );
    // A stream that is not whole cannot end.
    api::prepare_part(&db, other, &[1; 3]).unwrap();
    assert_eq!(
        api::prepare_end(&db, other, &[9; 32]).unwrap_err().kind(),
        ErrorKind::InvalidValue
    );
}

#[test]
fn discarding_removes_only_content_no_committed_write_names() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (unnamed, a) = prepare(&db, 1, "one");
    assert!(db.content_is_prepared(unnamed.0, &a.address).unwrap());
    // Another address under that number: content that took the number of removed content.
    api::discard(&db, unnamed, Some(&[7; 32])).unwrap();
    assert!(api::content(&db, &a.address).unwrap().is_some());
    api::discard(&db, unnamed, Some(&a.address)).unwrap();
    assert!(api::content(&db, &a.address).unwrap().is_none());
    assert!(!db.content_is_prepared(unnamed.0, &a.address).unwrap());
    let (named, b) = prepare(&db, 2, "two");
    put(&mut db, "n1", "photo", &b);
    api::discard(&db, named, Some(&b.address)).unwrap();
    assert!(api::content(&db, &b.address).unwrap().is_some());
}

#[test]
fn while_a_transaction_is_quarantined_content_that_left_use_stays_until_it_is_empty() {
    let dir = std::env::temp_dir().join(format!("cairndb-quarantined-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("notes.db");
    let platform = Arc::new(TestPlatform::new(1_000, 3));
    let mut db = open_at(Location::File(&path), &platform, false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, removed) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &removed);
    // A quarantined transaction may name any address; its body is not read here.
    db.conn
        .execute(
            "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
             VALUES (1, 1, 'schemaTooNew', 2, x'00')",
            [],
        )
        .unwrap();
    db.write(|tx| api::remove(tx, "notes", "n1", "a")).unwrap();
    // It left use, and stays while the quarantine is not empty.
    assert_eq!(unused(&db), BTreeSet::from([removed.address]));
    assert!(api::content(&db, &removed.address).unwrap().is_some());
    let (_, ended) = prepare(&db, 2, "two");
    db.close().unwrap();
    let db = open_at(Location::File(&path), &platform, false);
    assert!(api::content(&db, &removed.address).unwrap().is_some());
    assert!(api::content(&db, &ended.address).unwrap().is_some());
    // Once the quarantine is empty, the next open removes both.
    db.conn.execute("DELETE FROM cairn_quarantine", []).unwrap();
    db.close().unwrap();
    let db = open_at(Location::File(&path), &platform, false);
    assert!(api::content(&db, &removed.address).unwrap().is_none());
    assert!(api::content(&db, &ended.address).unwrap().is_none());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn while_a_transaction_is_quarantined_discarding_keeps_ended_content() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (id, m) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &m);
    // The put's transaction goes into quarantine: its attachment changes leave the log, and
    // only the quarantined body, not read here, names the content.
    db.conn
        .execute_batch(
            "DELETE FROM cairn_attachment_changes;
             INSERT INTO cairn_quarantine (dev, first, reason, version, body)
             VALUES (1, 1, 'schemaTooNew', 2, x'00');",
        )
        .unwrap();
    api::discard(&db, id, Some(&m.address)).unwrap();
    // When the transaction is taken back, its content is still there.
    assert!(db.content_is_prepared(id.0, &m.address).unwrap());
    // Content that never ended is still removed.
    let unended = api::prepare_begin(&db, 4).unwrap();
    api::discard(&db, unended, None).unwrap();
    assert_eq!(
        api::prepare_part(&db, unended, &[1; 4]).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn content_that_leaves_use_leaves_a_store_no_other_device_can_refill() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, a) = prepare(&db, 1, "one");
    let (_, b) = prepare(&db, 2, "two");
    put(&mut db, "n1", "photo", &a);
    assert!(unused(&db).is_empty());
    // Replacing it takes the first out of use: the database does not sync, so it goes.
    put(&mut db, "n1", "photo", &b);
    assert_eq!(unused(&db), BTreeSet::from([a.address]));
    assert!(api::content(&db, &a.address).unwrap().is_none());
    assert!(api::content(&db, &b.address).unwrap().is_some());
    // Deleting the record takes the second out.
    db.delete("notes", "n1").unwrap();
    assert_eq!(unused(&db), BTreeSet::from([a.address, b.address]));
    assert!(api::content(&db, &b.address).unwrap().is_none());
}

#[test]
fn in_a_database_that_syncs_only_content_the_remote_store_holds_leaves() {
    let mut db = open(b'A', false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let (_, a) = prepare(&db, 1, "one");
    let (_, b) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &a);
    put(&mut db, "n1", "b", &b);
    set_remote(&db, &b.address);
    db.write(|tx| {
        api::remove(tx, "notes", "n1", "a")?;
        api::remove(tx, "notes", "n1", "b")
    })
    .unwrap();
    assert_eq!(unused(&db), BTreeSet::from([a.address, b.address]));
    // The only copy stays until sync drops it; the one the store holds goes.
    assert!(api::content(&db, &a.address).unwrap().is_some());
    assert!(api::content(&db, &b.address).unwrap().is_none());
}

#[test]
fn content_of_a_local_only_collection_leaves_at_once_even_when_the_database_syncs() {
    let mut db = open(b'A', true);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let (_, a) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &a);
    db.write(|tx| api::remove(tx, "notes", "n1", "a")).unwrap();
    assert!(api::content(&db, &a.address).unwrap().is_none());
}

#[test]
fn a_put_removed_in_its_own_transaction_leaves_use_when_it_commits() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, a) = prepare(&db, 1, "one");
    db.write(|tx| {
        api::put(tx, "notes", "n1", Some("a"), &a)?;
        api::remove(tx, "notes", "n1", "a")
    })
    .unwrap();
    assert_eq!(unused(&db), BTreeSet::from([a.address]));
    assert!(api::content(&db, &a.address).unwrap().is_none());
}

#[test]
fn content_back_in_use_leaves_the_unused_list() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, a) = prepare(&db, 1, "one");
    db.conn
        .execute(
            "INSERT INTO cairn_unused (address) VALUES (?1)",
            [&a.address[..]],
        )
        .unwrap();
    put(&mut db, "n1", "a", &a);
    assert!(unused(&db).is_empty());
}

#[test]
fn equal_versions_keep_their_content_while_one_is_shown() {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    a.insert("notes", &note("n1")).unwrap();
    b.apply(&all(&a)).unwrap();
    // The same file put on two devices: equal versions, no conflict, both contents in use.
    let (_, ma) = prepare(&a, 1, "same");
    let (_, mb) = prepare(&b, 2, "same");
    put(&mut a, "n1", "photo", &ma);
    put(&mut b, "n1", "photo", &mb);
    b.apply(&all(&a)).unwrap();
    assert!(api::conflicts(&b, "notes", "n1").unwrap().is_empty());
    let read = api::manifests(&b, "notes", "n1", "photo").unwrap();
    assert_eq!(read.len(), 2);
    assert!(unused(&b).is_empty());
    assert!(api::content(&b, &mb.address).unwrap().is_some());
}

#[test]
fn releasing_removes_only_content_the_remote_store_holds() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, a) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &a);
    assert!(!api::release(&db, &a.address).unwrap());
    assert!(api::content(&db, &a.address).unwrap().unwrap().whole());
    set_remote(&db, &a.address);
    assert!(api::release(&db, &a.address).unwrap());
    let state = api::content(&db, &a.address).unwrap().unwrap();
    assert_eq!((state.stored, state.remote), (0, true));
    // Released again: nothing left to remove.
    assert!(!api::release(&db, &a.address).unwrap());
    let mut out = Vec::new();
    api::read(&db, &a.address, 0, &mut out).unwrap();
    assert_eq!(out, b"");
}

#[test]
fn opening_removes_prepared_content_no_committed_write_names() {
    let dir = std::env::temp_dir().join(format!("cairndb-contents-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("notes.db");
    let platform = Arc::new(TestPlatform::new(1_000, 3));
    let mut db = open_at(Location::File(&path), &platform, false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, kept) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &kept);
    let (_, ended) = prepare(&db, 2, "two");
    let half = api::prepare_begin(&db, 100).unwrap();
    api::prepare_part(&db, half, &[3; 10]).unwrap();
    db.close().unwrap();
    let db = open_at(Location::File(&path), &platform, false);
    assert!(api::content(&db, &kept.address).unwrap().is_some());
    assert!(api::content(&db, &ended.address).unwrap().is_none());
    let left: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM cairn_content_parts", [], |r| r.get(0))
        .unwrap();
    let kept_parts = kept.length.div_ceil(3_000);
    assert_eq!(u64::try_from(left).unwrap(), kept_parts);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_shows_puts_and_removals_and_a_conflict_its_provisional_attachment() {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    a.insert("notes", &note("n1")).unwrap();
    b.apply(&all(&a)).unwrap();
    let (_, ma) = prepare(&a, 1, "one");
    let (_, mb) = prepare(&b, 2, "two");
    put(&mut a, "n1", "photo", &ma);
    put(&mut b, "n1", "photo", &mb);
    b.apply(&all(&a)).unwrap();
    let conflicts = api::conflicts(&b, "notes", "n1").unwrap();
    let conflict = &conflicts["photo"];
    assert_eq!(
        conflict.provisional,
        conflict.versions.last().unwrap().value
    );
    assert!(conflict.provisional.is_some());
    a.write(|tx| api::remove(tx, "notes", "n1", "photo"))
        .unwrap();
    let history = a.history("notes", "n1").unwrap();
    let attachments: Vec<_> = history.iter().map(|e| e.attachments.clone()).collect();
    assert!(attachments[0].is_empty());
    let put = &attachments[1]["photo"];
    assert_eq!(
        put.as_ref().map(|i| (i.size, i.hash)),
        Some((ma.size, ma.hash))
    );
    assert_eq!(attachments[2]["photo"], None);
}

fn all(db: &Database) -> Vec<Entry> {
    db.entries_since(&BTreeMap::new()).unwrap()
}

#[test]
fn a_received_put_no_record_ever_showed_is_out_of_use_from_the_start() {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    a.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&a, 1, "one");
    a.write(|tx| {
        api::put(tx, "notes", "n1", Some("a"), &m)?;
        api::remove(tx, "notes", "n1", "a")
    })
    .unwrap();
    b.apply(&all(&a)).unwrap();
    assert_eq!(unused(&b), BTreeSet::from([m.address]));
    assert_eq!(unused(&a), BTreeSet::from([m.address]));
}
