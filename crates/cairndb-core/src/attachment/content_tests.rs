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

/// An attachment of `content` at a made-up address, with no content prepared: the core's
/// accounting needs only the address.
fn made_up(n: u32) -> AttachmentManifest {
    let mut address = [0; 32];
    address[..4].copy_from_slice(&n.to_be_bytes());
    AttachmentManifest {
        media_type: "image/png".to_owned(),
        size: 1,
        hash: [1; 32],
        key: AttachmentKey::new([2; 32]),
        address,
        length: stream_length(1, 4_096).unwrap(),
    }
}

#[test]
fn many_attachments_and_many_changes_are_counted_by_lookup_not_by_scan() {
    // 4,000 records each with an attachment, put by one transaction, then one transaction
    // removing them all; another device takes both in. Each address taken in or removed is
    // asked whether it is still in use. Scanning every row for that, as the accounting once
    // did, grows with the square of the attachments: the rest took some 16 times as long as
    // the puts here (and minutes at a few times this size). A lookup per address keeps it to
    // about 3 times.
    const RECORDS: u32 = 4_000;
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    let started = std::time::Instant::now();
    a.write(|tx| {
        for n in 0..RECORDS {
            let attachments = BTreeMap::from([("a".to_owned(), made_up(n))]);
            api::insert(tx, "notes", &note(&format!("n{n}")), &attachments)?;
        }
        Ok(())
    })
    .unwrap();
    let puts = started.elapsed();
    let started = std::time::Instant::now();
    b.apply(&all(&a)).unwrap();
    a.write(|tx| {
        for n in 0..RECORDS {
            api::remove(tx, "notes", &format!("n{n}"), "a")?;
        }
        Ok(())
    })
    .unwrap();
    let removals = a.entries_since(&b.version_vector().unwrap()).unwrap();
    b.apply(&removals).unwrap();
    let took = started.elapsed();
    assert_eq!(unused(&a).len(), RECORDS as usize);
    assert_eq!(unused(&b).len(), RECORDS as usize);
    assert!(
        took < puts * 8,
        "the puts took {puts:?}; taking them in and the removals took {took:?}"
    );
}

#[test]
fn a_put_only_a_quarantined_transaction_names_is_named() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&db, 1, "one");
    let (_, other) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &m);
    // The put's transaction goes into quarantine: its attachment changes leave the log, and
    // only its body, which holds the attachment value, names the address.
    let mut body = vec![0x86, 0x69];
    body.extend_from_slice(b"image/png");
    body.extend_from_slice(&[0x58, 0x20]);
    body.extend_from_slice(&m.address);
    db.conn
        .execute("DELETE FROM cairn_attachment_changes", [])
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
             VALUES (1, 1, 'schemaTooNew', 2, ?1)",
            [&body],
        )
        .unwrap();
    db.write(|tx| {
        assert!(api::is_named(tx, &m.address)?);
        assert!(!api::is_named(tx, &other.address)?);
        Ok(())
    })
    .unwrap();
    // Once the quarantine is empty, the address is named by the log or by nothing.
    db.conn.execute("DELETE FROM cairn_quarantine", []).unwrap();
    db.write(|tx| {
        assert!(!api::is_named(tx, &m.address)?);
        Ok(())
    })
    .unwrap();
}

/// Device `b` takes in `a`'s put of `m` (content `a` prepared): `b` shows the attachment and
/// holds none of its content.
fn received(m_fill: u8) -> (Database, Vec<u8>, AttachmentManifest) {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    a.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&a, m_fill, "one");
    put(&mut a, "n1", "a", &m);
    b.apply(&all(&a)).unwrap();
    let stream = vec![m_fill; usize::try_from(m.length).unwrap()];
    (b, stream, m)
}

#[test]
fn a_download_is_whole_only_once_its_bytes_match_its_address() {
    let (b, stream, m) = received(5);
    assert!(api::content(&b, &m.address).unwrap().is_none());
    assert_eq!(api::download_begin(&b, &m.address, m.length).unwrap(), 0);
    let (first, rest) = stream.split_at(1_000);
    assert_eq!(
        api::download_part(&b, &m.address, 0, first).unwrap(),
        api::Downloaded::More(1_000)
    );
    let held = api::content(&b, &m.address).unwrap().unwrap();
    assert!(!held.whole() && !held.own && held.remote);
    // A broken download goes on from the bytes held.
    assert_eq!(
        api::download_begin(&b, &m.address, m.length).unwrap(),
        1_000
    );
    // Bytes that do not start where the held ones end, or go past the length, are refused.
    for (offset, bytes) in [(0, rest), (1_001, &rest[1..]), (1_000, &stream[..])] {
        assert_eq!(
            api::download_part(&b, &m.address, offset, bytes)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidValue
        );
    }
    assert_eq!(
        api::download_part(&b, &m.address, 1_000, rest).unwrap(),
        api::Downloaded::Whole
    );
    assert!(api::content(&b, &m.address).unwrap().unwrap().whole());
    let mut out = Vec::new();
    while (out.len() as u64) < m.length {
        api::read(&b, &m.address, out.len() as u64, &mut out).unwrap();
    }
    assert_eq!(out, stream);
}

#[test]
fn a_download_of_wrong_bytes_is_never_whole_and_leaves_nothing() {
    let (b, mut stream, m) = received(5);
    let last = stream.len() - 1;
    stream[last] ^= 1;
    api::download_begin(&b, &m.address, m.length).unwrap();
    assert_eq!(
        api::download_part(&b, &m.address, 0, &stream).unwrap(),
        api::Downloaded::Mismatch
    );
    assert!(api::content(&b, &m.address).unwrap().is_none());
    let parts: i64 = b
        .conn
        .query_row("SELECT COUNT(*) FROM cairn_content_parts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(parts, 0);
    // A download of content no record shows is refused, and so is one at another length.
    assert_eq!(
        api::download_begin(&b, &[9; 32], 4_096).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    api::download_drop(&b, &m.address).unwrap();
    assert!(api::content(&b, &m.address).unwrap().is_none());
}

#[test]
fn a_download_at_another_length_is_begun_again_until_a_checked_stream_is_held() {
    let (b, stream, m) = received(6);
    let (first, rest) = stream.split_at(1_000);
    // Another attachment names the address with another length: its unchecked download,
    // parts and all, is dropped and begun again at the length asked, in either order.
    for (before, after) in [(m.length + 16, m.length), (m.length, m.length + 16)] {
        api::download_begin(&b, &m.address, before).unwrap();
        api::download_part(&b, &m.address, 0, first).unwrap();
        assert!(!api::content(&b, &m.address).unwrap().unwrap().checked());
        assert_eq!(api::download_begin(&b, &m.address, after).unwrap(), 0);
        assert_eq!(api::content(&b, &m.address).unwrap().unwrap().length, after);
        let parts: i64 = b
            .conn
            .query_row("SELECT COUNT(*) FROM cairn_content_parts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(parts, 0);
    }
    api::download_begin(&b, &m.address, m.length).unwrap();
    api::download_part(&b, &m.address, 0, first).unwrap();
    assert_eq!(
        api::download_begin(&b, &m.address, m.length).unwrap(),
        1_000
    );
    assert_eq!(
        api::download_part(&b, &m.address, 1_000, rest).unwrap(),
        api::Downloaded::Whole
    );
    // A checked stream is kept: an attachment at another length does not replace it.
    assert_eq!(
        api::download_begin(&b, &m.address, m.length + 16)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidValue
    );
    assert!(api::content(&b, &m.address).unwrap().unwrap().whole());
}

#[test]
fn only_own_content_that_syncs_and_is_not_uploaded_is_to_upload() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, first) = prepare(&db, 1, "one");
    let (_, second) = prepare(&db, 2, "two");
    let (_, unput) = prepare(&db, 3, "three");
    put(&mut db, "n1", "b", &second);
    put(&mut db, "n1", "a", &first);
    // Oldest prepared first; content no write names is not uploaded.
    assert_eq!(
        api::to_upload(&db, 10).unwrap(),
        vec![
            (first.address, first.length),
            (second.address, second.length)
        ]
    );
    api::uploaded(&db, &first.address).unwrap();
    assert_eq!(
        api::to_upload(&db, 10).unwrap(),
        vec![(second.address, second.length)]
    );
    let _ = unput;
    // Content of a local-only collection never leaves the device.
    let mut local = open(b'L', true);
    local.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&local, 1, "one");
    put(&mut local, "n1", "a", &m);
    assert_eq!(api::to_upload(&local, 10).unwrap().len(), 0);
}

#[test]
fn a_released_stream_downloaded_again_is_read_only_once_whole() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&db, 4, "four");
    put(&mut db, "n1", "a", &m);
    set_remote(&db, &m.address);
    assert!(api::release(&db, &m.address).unwrap());
    let stream = vec![4; usize::try_from(m.length).unwrap()];
    assert_eq!(api::download_begin(&db, &m.address, m.length).unwrap(), 0);
    api::download_part(&db, &m.address, 0, &stream[..100]).unwrap();
    // Its own content, but not checked: nothing is read of it.
    let mut out = Vec::new();
    api::read(&db, &m.address, 0, &mut out).unwrap();
    assert_eq!(out.len(), 0);
    assert_eq!(
        api::download_part(&db, &m.address, 100, &stream[100..]).unwrap(),
        api::Downloaded::Whole
    );
    api::read(&db, &m.address, 0, &mut out).unwrap();
    assert_ne!(out.len(), 0);
}

#[test]
fn a_file_whose_attachment_tables_lack_addresses_gains_them_when_opened() {
    let dir = std::env::temp_dir().join(format!("cairndb-addresses-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("notes.db");
    let platform = Arc::new(TestPlatform::new(1_000, 5));
    let mut db = open_at(Location::File(&path), &platform, false);
    db.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &m);
    db.close().unwrap();
    // The tables as files made before the addresses were kept hold them.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP INDEX cairn_attachment_changes_address;
         DROP INDEX cairn_attachments_address;
         ALTER TABLE cairn_attachment_changes DROP COLUMN address;
         ALTER TABLE cairn_attachments DROP COLUMN address;",
    )
    .unwrap();
    drop(conn);
    let db = open_at(Location::File(&path), &platform, false);
    let filled: (i64, i64) = db
        .conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM cairn_attachment_changes WHERE address = ?1),
                    (SELECT COUNT(*) FROM cairn_attachments WHERE address = ?1)",
            [&m.address[..]],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(filled, (1, 1));
    let indexes: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN
               ('cairn_attachment_changes_address', 'cairn_attachments_address')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 2);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Content that left use is dropped only once every write of the record that named it is in
/// a stable batch, and never while a transaction is quarantined (`spec/sync.md` section 7.10,
/// "Deleting content"); once the remote store deleted it, it leaves `cairn_unused` and the
/// device store, unless it is in use again.
#[test]
fn content_is_dropped_once_every_write_of_its_record_is_stable() {
    let mut db = open(b'A', false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    db.insert("notes", &note("n2")).unwrap();
    let (_, old) = prepare(&db, 1, "one");
    let (_, new) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &old);
    put(&mut db, "n1", "a", &new);
    // Another record's later write does not hold it back.
    db.update(
        "notes",
        "n2",
        &BTreeMap::from([("text".to_owned(), Value::from("x"))]),
    )
    .unwrap();
    let id = db.device_id();
    let last_of_n1: i64 = db
        .conn
        .query_row(
            "SELECT MAX(number) FROM cairn_writes WHERE key = 'n1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let last_of_n1 = u64::try_from(last_of_n1).unwrap();
    assert_eq!(unused(&db), BTreeSet::from([old.address]));
    let stable = |last: u64| BTreeMap::from([(id, last)]);
    assert_eq!(
        api::dropped(&db, &stable(last_of_n1 - 1), 10).unwrap(),
        Vec::<[u8; 32]>::new()
    );
    assert_eq!(
        api::dropped(&db, &BTreeMap::new(), 10).unwrap(),
        Vec::<[u8; 32]>::new()
    );
    assert_eq!(
        api::dropped(&db, &stable(last_of_n1), 10).unwrap(),
        [old.address]
    );
    assert_eq!(
        api::dropped(&db, &stable(last_of_n1), 0).unwrap(),
        Vec::<[u8; 32]>::new()
    );
    // Not while a transaction is quarantined.
    db.conn
        .execute(
            "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
             VALUES (1, 1, 'schemaTooNew', 2, x'00')",
            [],
        )
        .unwrap();
    assert_eq!(
        api::dropped(&db, &stable(u64::MAX), 10).unwrap(),
        Vec::<[u8; 32]>::new()
    );
    // Found before, it is checked again before its deletion is asked for.
    assert!(!api::still_dropped(&db, &old.address).unwrap());
    db.conn.execute("DELETE FROM cairn_quarantine", []).unwrap();
    assert!(api::still_dropped(&db, &old.address).unwrap());
    assert!(!api::still_dropped(&db, &new.address).unwrap());
    // Deleted: out of the unused list and the device store.
    assert!(api::content(&db, &old.address).unwrap().is_some());
    assert!(api::deleted(&db, &old.address).unwrap());
    assert_eq!(unused(&db), BTreeSet::new());
    assert!(!api::still_dropped(&db, &old.address).unwrap());
    assert!(api::content(&db, &old.address).unwrap().is_none());
    // Content in use is never deleted this way.
    assert!(!api::deleted(&db, &new.address).unwrap());
    assert!(api::content(&db, &new.address).unwrap().is_some());
}

/// A tampered attachment is told to sync once per opening of the database, however many
/// reads find it.
#[test]
fn a_tampered_attachment_is_told_once_per_opening() {
    let db = open(b'A', false);
    let (_, manifest) = prepare(&db, 1, "one");
    assert_eq!(api::take_tampered(&db), Vec::<[u8; 32]>::new());
    api::mark_tampered(&db, &manifest);
    api::mark_tampered(&db, &manifest);
    assert_eq!(api::take_tampered(&db), [manifest.address]);
    api::mark_tampered(&db, &manifest);
    assert_eq!(api::take_tampered(&db), Vec::<[u8; 32]>::new());
}

/// The attachments told as tampered are those whose own version was found so, not every one
/// that names the same stream.
#[test]
fn only_the_attachment_found_tampered_is_named() {
    let mut db = open(b'A', false);
    db.insert("notes", &note("n1")).unwrap();
    db.insert("notes", &note("n2")).unwrap();
    let (_, good) = prepare(&db, 1, "one");
    let bad = AttachmentManifest {
        media_type: good.media_type.clone(),
        size: good.size,
        hash: [9; 32],
        key: AttachmentKey::new(*good.key.as_bytes()),
        address: good.address,
        length: good.length,
    };
    put(&mut db, "n1", "a", &good);
    put(&mut db, "n2", "a", &bad);
    assert_eq!(api::tampered_at(&db, &good.address).unwrap(), []);
    api::mark_tampered(&db, &bad);
    assert_eq!(
        api::tampered_at(&db, &good.address).unwrap(),
        [("notes".to_owned(), "n2".to_owned(), "a".to_owned())]
    );
}
