//! The attachments add-on (`spec/data-model.md` section 4.1) through the facade's API:
//! preparing content, putting it, reading it back checked, what a record's attachments show,
//! and device stores whose files were changed behind CairnDB's back (wrong bytes, a wrong
//! length, a missing part). A property test plays random writes and checks every attachment
//! reads back as written, and that the device store keeps exactly the content in use.
//!
//! The number of property cases and the seed come from `CAIRNDB_ATTACHMENT_CASES` (default 20)
//! and `CAIRNDB_ATTACHMENT_SEED`.

#![cfg(feature = "attachments")]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cairndb::attachments::{
    AttachmentWrites, Attachments, ContentState, PrepareOptions, PreparedAttachment, Resolution,
    Unavailable,
};
use cairndb::{Database, Error, ErrorKind, Location, Schema, TestPlatform, Value};
use sha2::{Digest, Sha256};

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn schema() -> Schema {
    Schema::parse(
        r#"{"version": 1, "collections": {
            "notes": {"primaryKey": "id", "attachments": {"maxSize": 4000000},
                "fields": {"id": {"type": "string"}, "text": {"type": "string"}}},
            "plain": {"primaryKey": "id", "fields": {"id": {"type": "string"}}}
        }}"#,
    )
    .unwrap()
}

fn platform(device: u8) -> Arc<TestPlatform> {
    Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device))
}

fn open_at(location: Location<'_>, platform: &Arc<TestPlatform>) -> Database {
    Database::open(
        location,
        "test",
        &[schema()],
        Box::new(Arc::clone(platform)),
    )
    .unwrap()
}

fn memory(device: u8) -> Database {
    open_at(Location::Memory, &platform(device))
}

fn note(id: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("id".to_owned(), Value::from(id))])
}

/// Content of `size` bytes that depends on `seed`.
fn content(size: usize, seed: u8) -> Vec<u8> {
    (0..size)
        .map(|i| i.to_le_bytes()[0].wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn prepare(db: &Database, bytes: &[u8]) -> PreparedAttachment {
    db.prepare_attachment("notes", "image/png", bytes.len() as u64, bytes)
        .unwrap()
}

fn read_all(db: &Database, key: &str, id: &str) -> Result<Vec<u8>, Error> {
    let mut reader = db.read_attachment("notes", key, id)?;
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .map_err(|e| *e.into_inner().unwrap().downcast::<Error>().unwrap())?;
    Ok(out)
}

fn kind<T>(result: Result<T, Error>) -> ErrorKind {
    result.err().expect("an error").kind()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cairndb-att-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn content_put_on_a_record_reads_back_as_it_was() {
    let mut db = memory(b'A');
    db.insert("notes", &note("n1")).unwrap();
    // Empty, small, one chunk, several chunks, and more than one part (1 MiB) of the store.
    for (i, size) in [0_usize, 1, 100, 70_000, 1_500_000].into_iter().enumerate() {
        let bytes = content(size, u8::try_from(i).unwrap());
        let prepared = prepare(&db, &bytes);
        assert_eq!(prepared.size(), size as u64);
        assert_eq!(prepared.hash(), &sha256(&bytes));
        let id = format!("a{i}");
        db.write(|tx| tx.put_attachment("notes", "n1", Some(&id), &prepared))
            .unwrap();
        assert_eq!(read_all(&db, "n1", &id).unwrap(), bytes, "size {size}");
    }
    let shown = db.attachments("notes", "n1").unwrap();
    assert_eq!(shown.len(), 5);
    assert!(shown.iter().all(|a| a.content == ContentState::Local));
    assert_eq!(shown[4].info.size, 1_500_000);
    assert_eq!(shown[4].info.media_type, "image/png");
}

#[test]
fn an_insert_puts_attachments_with_the_record() {
    let mut db = memory(b'A');
    let a = prepare(&db, b"first");
    let b = prepare(&db, b"second");
    let key = db
        .write(|tx| {
            tx.insert_with_attachments(
                "notes",
                &note("n1"),
                &BTreeMap::from([("a".to_owned(), &a), ("b".to_owned(), &b)]),
            )
        })
        .unwrap();
    assert_eq!(read_all(&db, &key, "b").unwrap(), b"second");
    // One prepared attachment under two ids is refused.
    let c = prepare(&db, b"third");
    let twice = db.write(|tx| {
        tx.insert_with_attachments(
            "notes",
            &note("n2"),
            &BTreeMap::from([("a".to_owned(), &c), ("b".to_owned(), &c)]),
        )
    });
    assert_eq!(kind(twice), ErrorKind::InvalidValue);
}

#[test]
fn preparing_checks_the_size_the_media_type_and_the_collection() {
    let db = memory(b'A');
    let big = db.prepare_attachment("notes", "image/png", 4_000_001, std::io::empty());
    assert_eq!(kind(big), ErrorKind::InvalidValue);
    let short = db.prepare_attachment("notes", "image/png", 10, &b"12345"[..]);
    assert_eq!(kind(short), ErrorKind::InvalidValue);
    let long = db.prepare_attachment("notes", "image/png", 3, &b"12345"[..]);
    assert_eq!(kind(long), ErrorKind::InvalidValue);
    let media = db.prepare_attachment("notes", "png", 1, &b"1"[..]);
    assert_eq!(kind(media), ErrorKind::InvalidValue);
    let off = db.prepare_attachment("plain", "image/png", 1, &b"1"[..]);
    assert_eq!(kind(off), ErrorKind::InvalidValue);
    let padding = db.prepare_attachment_with(
        "notes",
        "image/png",
        1,
        &b"1"[..],
        PrepareOptions::new().padding_minimum(5_000),
    );
    assert_eq!(kind(padding), ErrorKind::InvalidValue);
    let padded = db
        .prepare_attachment_with(
            "notes",
            "image/png",
            1,
            &b"1"[..],
            PrepareOptions::new().padding_minimum(1 << 20),
        )
        .unwrap();
    assert_eq!(padded.size(), 1);
}

/// Content given in pieces is the same as content read whole; after an error, a preparer gives
/// that error again and never a prepared attachment.
#[test]
fn a_preparer_takes_pieces_and_keeps_its_error() {
    let mut db = memory(b'A');
    db.insert("notes", &note("n1")).unwrap();
    let bytes = content(1_500_000, 9);
    let begin = |size| db.begin_attachment("notes", "image/png", size, PrepareOptions::new());
    let mut pieces = begin(bytes.len() as u64).unwrap();
    for piece in bytes.chunks(70_001) {
        pieces.write(&db, piece).unwrap();
    }
    let prepared = pieces.finish(&db).unwrap();
    assert_eq!(prepared.hash(), &sha256(&bytes));
    let mut long = begin(3).unwrap();
    long.write(&db, b"abc").unwrap();
    assert_eq!(kind(long.write(&db, b"d")), ErrorKind::InvalidValue);
    assert_eq!(kind(long.write(&db, b"")), ErrorKind::InvalidValue);
    assert_eq!(kind(long.finish(&db)), ErrorKind::InvalidValue);
    let mut short = begin(3).unwrap();
    short.write(&db, b"ab").unwrap();
    assert_eq!(kind(short.finish(&db)), ErrorKind::InvalidValue);
    db.write(|tx| tx.put_attachment("notes", "n1", Some("a"), &prepared))
        .unwrap();
    assert_eq!(read_all(&db, "n1", "a").unwrap(), bytes);
}

#[test]
fn a_prepared_attachment_is_put_by_one_write_and_in_its_own_collection() {
    let mut db = memory(b'A');
    db.insert("notes", &note("n1")).unwrap();
    let prepared = prepare(&db, b"once");
    // A transaction that fails leaves it to put again.
    let failed = db.write(|tx| {
        tx.put_attachment("notes", "n1", Some("a"), &prepared)?;
        tx.update(
            "notes",
            "missing",
            &BTreeMap::from([("text".to_owned(), Value::from("x"))]),
        )
    });
    assert_eq!(kind(failed), ErrorKind::NotFound);
    db.write(|tx| tx.put_attachment("notes", "n1", Some("a"), &prepared))
        .unwrap();
    let again = db.write(|tx| tx.put_attachment("notes", "n1", Some("b"), &prepared));
    assert_eq!(kind(again), ErrorKind::InvalidValue);
    let other = prepare(&db, b"other");
    db.insert("plain", &note("p1")).unwrap();
    let elsewhere = db.write(|tx| tx.put_attachment("plain", "p1", None, &other));
    assert_eq!(kind(elsewhere), ErrorKind::InvalidValue);
}

#[test]
fn content_from_another_device_is_not_to_be_had_without_a_remote_store() {
    let mut a = memory(b'A');
    let mut b = memory(b'B');
    a.insert("notes", &note("n1")).unwrap();
    let prepared = prepare(&a, b"from a");
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &prepared))
        .unwrap();
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let shown = b.attachments("notes", "n1").unwrap();
    assert_eq!(
        shown[0].content,
        ContentState::Unavailable(Unavailable::NoStore)
    );
    let error = b.read_attachment("notes", "n1", "photo").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AttachmentUnavailable);
    assert!(error.message().starts_with("noStore"), "{error}");
    assert_eq!(
        a.attachments("notes", "n1").unwrap()[0].content,
        ContentState::Local
    );
    // Releasing content the remote store does not hold does nothing.
    assert!(!a.release_attachment("notes", "n1", "photo").unwrap());
    assert_eq!(read_all(&a, "n1", "photo").unwrap(), b"from a");
}

#[test]
fn equal_versions_read_from_whichever_content_is_on_the_device() {
    let mut a = memory(b'A');
    let mut b = memory(b'B');
    a.insert("notes", &note("n1")).unwrap();
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let on_a = prepare(&a, b"same file");
    let on_b = prepare(&b, b"same file");
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &on_a))
        .unwrap();
    b.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &on_b))
        .unwrap();
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    a.apply(&b.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    // Equal puts: no conflict, and each device reads its own content.
    assert!(a.attachment_conflicts("notes", "n1").unwrap().is_empty());
    assert_eq!(read_all(&a, "n1", "photo").unwrap(), b"same file");
    assert_eq!(read_all(&b, "n1", "photo").unwrap(), b"same file");
    assert_eq!(
        b.attachments("notes", "n1").unwrap()[0].content,
        ContentState::Local
    );
}

#[test]
fn a_conflict_resolves_with_a_version_or_a_prepared_attachment() {
    let mut a = memory(b'A');
    let mut b = memory(b'B');
    a.insert("notes", &note("n1")).unwrap();
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let on_a = prepare(&a, b"a's photo");
    let on_b = prepare(&b, b"b's photo");
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &on_a))
        .unwrap();
    b.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &on_b))
        .unwrap();
    a.apply(&b.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let conflicts = a.attachment_conflicts("notes", "n1").unwrap();
    let conflict = &conflicts["photo"];
    assert_eq!(conflict.versions.len(), 2);
    assert_eq!(conflict.provisional, conflict.versions[1].value);
    let mine = conflict
        .versions
        .iter()
        .find(|v| v.value.as_ref().map(|i| i.hash) == Some(sha256(b"a's photo")))
        .unwrap()
        .write;
    a.write(|tx| tx.resolve_attachment("notes", "n1", "photo", Resolution::Version(mine)))
        .unwrap();
    assert!(a.attachment_conflicts("notes", "n1").unwrap().is_empty());
    assert_eq!(read_all(&a, "n1", "photo").unwrap(), b"a's photo");
    // On B, a new file resolves it.
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let resolved = b.attachment_conflicts("notes", "n1").unwrap();
    assert!(resolved.is_empty(), "A's resolve saw both versions");
    let history = a.history("notes", "n1").unwrap();
    let last = history.last().unwrap();
    assert_eq!(
        last.attachments["photo"].as_ref().unwrap().hash,
        sha256(b"a's photo")
    );
    // A new conflict, resolved with a prepared attachment.
    let again_a = prepare(&a, b"third");
    let again_b = prepare(&b, b"fourth");
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &again_a))
        .unwrap();
    b.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &again_b))
        .unwrap();
    a.apply(&b.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let fresh = prepare(&a, b"fifth");
    a.write(|tx| tx.resolve_attachment("notes", "n1", "photo", Resolution::Put(&fresh)))
        .unwrap();
    assert_eq!(read_all(&a, "n1", "photo").unwrap(), b"fifth");
}

#[test]
fn discarding_a_prepared_attachment_removes_its_content() {
    let mut db = memory(b'A');
    db.insert("notes", &note("n1")).unwrap();
    let prepared = prepare(&db, b"never put");
    db.discard_attachment(prepared).unwrap();
    // A put attachment is not discarded.
    let put = prepare(&db, b"put");
    db.write(|tx| tx.put_attachment("notes", "n1", Some("a"), &put))
        .unwrap();
    db.discard_attachment(put).unwrap();
    assert_eq!(read_all(&db, "n1", "a").unwrap(), b"put");
}

// --- Device stores changed behind CairnDB's back ---------------------------------------------

/// A file database with one record whose attachment `a` holds `bytes`; closed. Returns the
/// database's path.
fn file_with(dir: &Path, platform: &Arc<TestPlatform>, bytes: &[u8]) -> PathBuf {
    let path = dir.join("notes.db");
    let mut db = open_at(Location::File(&path), platform);
    db.insert("notes", &note("n1")).unwrap();
    let prepared = prepare(&db, bytes);
    db.write(|tx| tx.put_attachment("notes", "n1", Some("a"), &prepared))
        .unwrap();
    db.close().unwrap();
    path
}

fn change_file(path: &Path, sql: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(sql).unwrap();
}

#[test]
fn a_changed_byte_of_content_fails_the_read_before_its_end_and_every_later_read() {
    let dir = TempDir::new("byte");
    let platform = platform(b'A');
    let bytes = content(200_000, 9);
    let path = file_with(&dir.0, &platform, &bytes);
    // A byte in the second chunk: the first chunk's content comes, then the read fails.
    change_file(
        &path,
        "UPDATE cairn_content_parts SET bytes = CAST(
            substr(bytes, 1, 70000)
            || CASE substr(bytes, 70001, 1) WHEN x'00' THEN x'01' ELSE x'00' END
            || substr(bytes, 70002) AS BLOB) WHERE offset = 0",
    );
    let db = open_at(Location::File(&path), &platform);
    let mut reader = db.read_attachment("notes", "n1", "a").unwrap();
    let mut out = Vec::new();
    let error = reader.read_to_end(&mut out).unwrap_err();
    let error = error.into_inner().unwrap().downcast::<Error>().unwrap();
    assert_eq!(error.kind(), ErrorKind::Tampered);
    assert!(out.len() < bytes.len());
    assert_eq!(out[..], bytes[..out.len()]);
    // Reading on after the error gives it again, never an end of content.
    for _ in 0..2 {
        let again = reader.read(&mut [0; 16]).unwrap_err();
        let again = again.into_inner().unwrap().downcast::<Error>().unwrap();
        assert_eq!(again.kind(), ErrorKind::Tampered);
    }
    assert_eq!(
        kind(db.read_attachment("notes", "n1", "a")),
        ErrorKind::Tampered
    );
    assert_eq!(
        db.attachments("notes", "n1").unwrap()[0].content,
        ContentState::Unavailable(Unavailable::Tampered)
    );
}

#[test]
fn a_changed_last_byte_gives_no_end_of_content() {
    let dir = TempDir::new("last");
    let platform = platform(b'A');
    let bytes = content(5_000, 3);
    let path = file_with(&dir.0, &platform, &bytes);
    // The padding's last bytes, in the only chunk: nothing at all comes.
    change_file(
        &path,
        "UPDATE cairn_content_parts SET bytes = CAST(substr(bytes, 1, length(bytes) - 1)
            || iif(substr(bytes, -1) = x'ff', x'00', x'ff') AS BLOB) WHERE offset = 0",
    );
    let db = open_at(Location::File(&path), &platform);
    let mut out = Vec::new();
    let mut reader = db.read_attachment("notes", "n1", "a").unwrap();
    assert!(reader.read_to_end(&mut out).is_err());
    assert_eq!(out, b"");
}

#[test]
fn content_whose_last_padding_chunk_was_changed_gives_none_of_its_bytes() {
    let dir = TempDir::new("padding");
    let platform = platform(b'A');
    let path = dir.0.join("notes.db");
    let mut db = open_at(Location::File(&path), &platform);
    db.insert("notes", &note("n1")).unwrap();
    // 5,000 bytes padded to 1 MiB: the content is all in the first chunk, and the stream has
    // many chunks of padding after it.
    let bytes = content(5_000, 4);
    let options = PrepareOptions::new().padding_minimum(1 << 20);
    let prepared = db
        .prepare_attachment_with("notes", "image/png", 5_000, &bytes[..], options)
        .unwrap();
    db.write(|tx| tx.put_attachment("notes", "n1", Some("a"), &prepared))
        .unwrap();
    db.close().unwrap();
    change_file(
        &path,
        "UPDATE cairn_content_parts SET bytes = CAST(
            substr(bytes, 1, length(bytes) - 1) || x'ff' AS BLOB)
         WHERE offset = (SELECT MAX(offset) FROM cairn_content_parts)",
    );
    let db = open_at(Location::File(&path), &platform);
    let mut reader = db.read_attachment("notes", "n1", "a").unwrap();
    let mut out = Vec::new();
    let error = reader.read_to_end(&mut out).unwrap_err();
    let error = error.into_inner().unwrap().downcast::<Error>().unwrap();
    assert_eq!(error.kind(), ErrorKind::Tampered);
    assert_eq!(out, b"", "content came before the stream was checked whole");
}

#[test]
fn an_attachment_naming_good_content_with_a_wrong_key_leaves_the_good_one_readable() {
    let dir = TempDir::new("wrongkey");
    let platform = platform(b'A');
    let path = dir.0.join("notes.db");
    let mut db = open_at(Location::File(&path), &platform);
    db.insert("notes", &note("n1")).unwrap();
    db.insert("notes", &note("n2")).unwrap();
    let good = prepare(&db, &content(3_000, 5));
    let other = prepare(&db, &content(10, 6));
    let hash = *good.hash();
    db.write(|tx| {
        tx.put_attachment("notes", "n1", Some("a"), &good)?;
        tx.put_attachment("notes", "n2", Some("b"), &other)
    })
    .unwrap();
    db.close().unwrap();
    // n2's attachment becomes n1's with one byte of the key changed: the same stream, the
    // same address, a key that does not open it.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut value: Vec<u8> = conn
        .query_row(
            "SELECT value FROM cairn_attachment_changes WHERE id = 'a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let at = value.windows(32).position(|w| w == hash).unwrap();
    // After the hash: the key's 2-byte head, then its 32 bytes.
    value[at + 32 + 2] ^= 1;
    conn.execute(
        "UPDATE cairn_attachment_changes SET value = ?1 WHERE id = 'b'",
        [&value],
    )
    .unwrap();
    drop(conn);
    let db = open_at(Location::File(&path), &platform);
    assert_eq!(
        kind(db.read_attachment("notes", "n2", "b")),
        ErrorKind::Tampered
    );
    assert_eq!(read_all(&db, "n1", "a").unwrap(), content(3_000, 5));
    assert_eq!(
        db.attachments("notes", "n1").unwrap()[0].content,
        ContentState::Local
    );
    assert_eq!(
        db.attachments("notes", "n2").unwrap()[0].content,
        ContentState::Unavailable(Unavailable::Tampered)
    );
}

#[test]
fn a_prepared_attachment_whose_content_is_gone_or_elsewhere_is_refused() {
    let dir = TempDir::new("stale");
    let platform = platform(b'A');
    let path = dir.0.join("notes.db");
    let db = open_at(Location::File(&path), &platform);
    let stale = prepare(&db, b"prepared, never put");
    db.close().unwrap();
    // The open removed its content.
    let mut db = open_at(Location::File(&path), &platform);
    db.insert("notes", &note("n1")).unwrap();
    let put = db.write(|tx| tx.put_attachment("notes", "n1", None, &stale));
    assert_eq!(kind(put), ErrorKind::InvalidValue);
    // A new prepared attachment may take the stale one's number: discarding the stale one
    // leaves it.
    let fresh = prepare(&db, b"fresh");
    db.discard_attachment(stale).unwrap();
    db.write(|tx| tx.put_attachment("notes", "n1", Some("f"), &fresh))
        .unwrap();
    assert_eq!(read_all(&db, "n1", "f").unwrap(), b"fresh");
    // Content prepared in another database.
    let mut other = memory(b'B');
    other.insert("notes", &note("n1")).unwrap();
    let elsewhere = prepare(&db, b"elsewhere");
    let put = other.write(|tx| tx.put_attachment("notes", "n1", None, &elsewhere));
    assert_eq!(kind(put), ErrorKind::InvalidValue);
}

#[test]
fn a_stream_of_another_length_is_tampered() {
    let dir = TempDir::new("length");
    let platform = platform(b'A');
    let path = file_with(&dir.0, &platform, &content(1_000, 1));
    change_file(
        &path,
        "UPDATE cairn_contents SET length = length - 1, stored = stored - 1;
         UPDATE cairn_content_parts SET bytes = substr(bytes, 1, length(bytes) - 1)",
    );
    let db = open_at(Location::File(&path), &platform);
    assert_eq!(
        kind(db.read_attachment("notes", "n1", "a")),
        ErrorKind::Tampered
    );
}

#[test]
fn a_missing_part_makes_the_content_unavailable() {
    let dir = TempDir::new("part");
    let platform = platform(b'A');
    let path = file_with(&dir.0, &platform, &content(1_500_000, 2));
    change_file(&path, "DELETE FROM cairn_content_parts WHERE offset > 0");
    let db = open_at(Location::File(&path), &platform);
    let mut reader = db.read_attachment("notes", "n1", "a").unwrap();
    let error = reader.read_to_end(&mut Vec::new()).unwrap_err();
    let error = error.into_inner().unwrap().downcast::<Error>().unwrap();
    assert_eq!(error.kind(), ErrorKind::AttachmentUnavailable);
}

#[test]
fn a_part_over_1_mib_is_refused_as_damage() {
    let dir = TempDir::new("oversized");
    let platform = platform(b'A');
    let path = file_with(&dir.0, &platform, &content(1_500_000, 4));
    // The two parts joined into one of about 1.5 MiB; then one of 8 MiB in its place.
    change_file(
        &path,
        "UPDATE cairn_content_parts SET bytes = CAST(bytes || (SELECT bytes FROM
            cairn_content_parts WHERE offset > 0) AS BLOB) WHERE offset = 0;
         DELETE FROM cairn_content_parts WHERE offset > 0;",
    );
    let db = open_at(Location::File(&path), &platform);
    assert_eq!(
        kind(db.read_attachment("notes", "n1", "a")),
        ErrorKind::Storage
    );
    db.close().unwrap();
    change_file(
        &path,
        "UPDATE cairn_content_parts SET bytes = zeroblob(8388608) WHERE offset = 0",
    );
    let db = open_at(Location::File(&path), &platform);
    assert_eq!(
        kind(db.read_attachment("notes", "n1", "a")),
        ErrorKind::Storage
    );
}

#[test]
fn content_swapped_with_another_attachments_is_tampered() {
    let dir = TempDir::new("swap");
    let platform = platform(b'A');
    let path = dir.0.join("notes.db");
    let mut db = open_at(Location::File(&path), &platform);
    db.insert("notes", &note("n1")).unwrap();
    let one = prepare(&db, &content(3_000, 1));
    let two = prepare(&db, &content(3_000, 2));
    db.write(|tx| {
        tx.put_attachment("notes", "n1", Some("a"), &one)?;
        tx.put_attachment("notes", "n1", Some("b"), &two)
    })
    .unwrap();
    db.close().unwrap();
    // Same lengths, other keys: each stream is whole, and fits neither attachment.
    change_file(
        &path,
        "UPDATE cairn_content_parts SET content = content + 10;
         UPDATE cairn_content_parts SET content = 2 WHERE content = 11;
         UPDATE cairn_content_parts SET content = 1 WHERE content = 12;",
    );
    let db = open_at(Location::File(&path), &platform);
    assert_eq!(
        kind(db.read_attachment("notes", "n1", "a")),
        ErrorKind::Tampered
    );
    assert_eq!(
        kind(db.read_attachment("notes", "n1", "b")),
        ErrorKind::Tampered
    );
}

// --- Property test ---------------------------------------------------------------------------

/// splitmix64, seeded, so that a run can be repeated.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// The device store's streams, by number, and the parts each holds, read beside CairnDB.
fn stored(path: &Path) -> (usize, Vec<(i64, i64, i64)>) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let contents: i64 = conn
        .query_row("SELECT COUNT(*) FROM cairn_contents", [], |r| r.get(0))
        .unwrap();
    let mut statement = conn
        .prepare(
            "SELECT c.stored, (SELECT COALESCE(SUM(length(bytes)), 0) FROM cairn_content_parts p
                WHERE p.content = c.content), c.length FROM cairn_contents c",
        )
        .unwrap();
    let rows = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (usize::try_from(contents).unwrap(), rows)
}

#[test]
fn random_writes_keep_every_attachment_readable_and_only_content_in_use() {
    let cases = setting("CAIRNDB_ATTACHMENT_CASES", 20);
    let seed = setting("CAIRNDB_ATTACHMENT_SEED", 0x00a7_7ac4);
    let dir = TempDir::new("property");
    for case in 0..cases {
        let mut random = Random(seed.wrapping_add(case));
        let path = dir.0.join(format!("case{case}.db"));
        let platform = platform(b'A');
        let mut db = open_at(Location::File(&path), &platform);
        // What each record shows: attachment id to content.
        let mut model: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
        let mut prepared_left = 0;
        for step in 0..30 {
            let key = format!("n{}", random.below(3));
            let id = format!("a{}", random.below(3));
            match random.below(6) {
                0 => {
                    if let std::collections::btree_map::Entry::Vacant(e) = model.entry(key) {
                        db.insert("notes", &note(e.key())).unwrap();
                        e.insert(BTreeMap::new());
                    }
                }
                1 | 2 => {
                    if let Some(shown) = model.get_mut(&key) {
                        let size = usize::try_from(random.below(150_000)).unwrap();
                        let bytes = content(size, u8::try_from(step).unwrap());
                        let prepared = prepare(&db, &bytes);
                        db.write(|tx| tx.put_attachment("notes", &key, Some(&id), &prepared))
                            .unwrap();
                        shown.insert(id, bytes);
                    }
                }
                3 => {
                    if let Some(shown) = model.get_mut(&key)
                        && shown.remove(&id).is_some()
                    {
                        db.write(|tx| tx.remove_attachment("notes", &key, &id))
                            .unwrap();
                    }
                }
                4 => {
                    if model.remove(&key).is_some() {
                        db.delete("notes", &key).unwrap();
                    }
                }
                _ => {
                    // Prepared and never put: it stays until the database opens again.
                    let _ = prepare(&db, b"left");
                    prepared_left += 1;
                }
            }
        }
        let in_use: usize = model.values().map(BTreeMap::len).sum();
        for (key, shown) in &model {
            let ids: BTreeSet<String> = db
                .attachments("notes", key)
                .unwrap()
                .into_iter()
                .map(|a| a.info.id)
                .collect();
            assert_eq!(ids, shown.keys().cloned().collect(), "case {case}");
            for (id, bytes) in shown {
                assert_eq!(&read_all(&db, key, id).unwrap(), bytes, "case {case}");
            }
        }
        db.close().unwrap();
        // The database holds its file to itself while open: look at the store once closed.
        assert_eq!(stored(&path).0, in_use + prepared_left, "case {case}");
        // Opening again drops what was prepared and never put.
        let db = open_at(Location::File(&path), &platform);
        db.close().unwrap();
        let (contents, rows) = stored(&path);
        assert_eq!(contents, in_use, "case {case}");
        for (stored, parts, length) in rows {
            assert_eq!((stored, parts), (length, length), "case {case}");
        }
    }
}
