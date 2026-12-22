//! Runs the attachment test vectors of `spec/vectors/attachments/` (described in
//! `spec/vectors/README.md`, "Attachment vectors") on the core: the log's encoding of attachment
//! changes, their checks on receipt, and their merging.
//!
//! The core takes an attachment as the attachments add-on prepares it. This runner makes each
//! one itself: the hash of its content, the key and address the vector gives or unique ones, and
//! the stream length of the default padding minimum. The streams themselves are tested by the
//! encryption vectors `attachment-001` to `attachment-003`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use cairndb_core::attachments::{
    self, AttachmentChoice, AttachmentInfo, AttachmentKey, AttachmentManifest, stream_length,
};
use cairndb_core::{Database, Entry, Location, Schema, TestPlatform, Value};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors/attachments")
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn map(json: &JsonValue) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        other => panic!("expected an object, got {other:?}"),
    }
}

fn open(schemas: &[Schema], seed: u64, letter: u8) -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(0, seed).with_device_byte(letter));
    let db = Database::open(
        Location::Memory,
        "test",
        schemas,
        Box::new(Arc::clone(&platform)),
    )
    .expect("the database opens");
    (db, platform)
}

/// Makes attachments for the merge vectors, whose content is the UTF-8 of a string, and names
/// each one's content back from its hash.
#[derive(Default)]
struct Contents {
    by_hash: BTreeMap<[u8; 32], String>,
    next: Cell<u64>,
}

impl Contents {
    fn manifest(&mut self, media_type: &str, content: &str) -> AttachmentManifest {
        let hash: [u8; 32] = Sha256::digest(content.as_bytes()).into();
        self.by_hash.insert(hash, content.to_owned());
        // A key and an address of their own for every put, as a random one would be.
        let n = self.next.get() + 1;
        self.next.set(n);
        let mut key = [0u8; 32];
        key[..8].copy_from_slice(&n.to_be_bytes());
        let mut address = key;
        address[31] = 0xad;
        let size = u64::try_from(content.len()).expect("a small content");
        AttachmentManifest {
            media_type: media_type.to_owned(),
            size,
            hash,
            key: AttachmentKey::copy_from(&key),
            address,
            length: stream_length(size, 4_096).expect("a length"),
        }
    }

    fn json(&self, info: &AttachmentInfo) -> JsonValue {
        json!({
            "mediaType": info.media_type,
            "content": self.by_hash.get(&info.hash).expect("a content this runner made"),
        })
    }
}

fn letter(device: &[u8; 16]) -> String {
    char::from(device[0]).to_string()
}

/// Checks one record's attachments and attachment conflicts against an expected record.
fn check_attachments(
    at: &str,
    db: &Database,
    contents: &Contents,
    collection: &str,
    key: &str,
    record: &JsonValue,
) {
    let shown: serde_json::Map<String, JsonValue> = attachments::attachments(db, collection, key)
        .expect("reading attachments")
        .iter()
        .map(|a| (a.id.clone(), contents.json(a)))
        .collect();
    let expected = record.get("attachments").cloned().unwrap_or(json!({}));
    assert_eq!(
        JsonValue::Object(shown),
        expected,
        "{at}: `{key}`: attachments"
    );
    let conflicts: serde_json::Map<String, JsonValue> = attachments::conflicts(db, collection, key)
        .expect("reading attachment conflicts")
        .iter()
        .map(|(id, c)| {
            let versions: Vec<JsonValue> = c
                .versions
                .iter()
                .map(|v| {
                    json!({
                        "value": v.value.as_ref().map_or(JsonValue::Null, |a| contents.json(a)),
                        "device": letter(&v.device),
                        "time": v.time,
                    })
                })
                .collect();
            let base = c
                .base
                .as_ref()
                .map_or(JsonValue::Null, |a| contents.json(a));
            (id.clone(), json!({ "base": base, "versions": versions }))
        })
        .collect();
    let expected = record
        .get("attachmentConflicts")
        .cloned()
        .unwrap_or(json!({}));
    assert_eq!(
        JsonValue::Object(conflicts),
        expected,
        "{at}: `{key}`: attachment conflicts"
    );
}

fn check_state(at: &str, db: &Database, contents: &Contents, expect: &JsonValue) {
    for (collection, records) in expect.as_object().expect("a state") {
        for (key, record) in records.as_object().expect("records") {
            let actual = db.get(collection, key).expect("reading a record");
            let exists = record.get("exists").and_then(JsonValue::as_bool) != Some(false);
            let Some(actual) = actual else {
                assert!(!exists, "{at}: `{key}` should exist");
                continue;
            };
            assert!(exists, "{at}: `{key}` should not exist");
            let values = JsonValue::Object(
                actual
                    .values
                    .iter()
                    .filter(|(_, v)| **v != Value::Null)
                    .map(|(k, v)| match v {
                        Value::String(s) => (k.clone(), JsonValue::String(s.clone())),
                        other => panic!("{at}: `{key}`: a value of another type, {other:?}"),
                    })
                    .collect(),
            );
            assert_eq!(&values, &record["values"], "{at}: `{key}`: values");
            check_attachments(at, db, contents, collection, key, record);
            let conflicts = db
                .conflicts(collection, key)
                .expect("conflicts")
                .expect("the record exists");
            let delete = conflicts.delete.as_ref().map_or(JsonValue::Null, |d| {
                let last = d.deletes.last().expect("a delete");
                json!({ "device": letter(&last.device), "time": last.time })
            });
            assert_eq!(
                delete,
                record
                    .get("deleteConflict")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
                "{at}: `{key}`: delete conflict"
            );
            let in_conflict = ["conflicts", "deleteConflict", "attachmentConflicts"]
                .iter()
                .any(|k| record.get(*k).is_some());
            assert_eq!(actual.in_conflict, in_conflict, "{at}: `{key}` in conflict");
        }
    }
}

fn sync(at: &str, devices: &mut BTreeMap<String, Database>, names: &[String]) {
    loop {
        let mut moved = false;
        for from in names {
            for to in names.iter().filter(|n| *n != from) {
                let vector = devices[to].version_vector().expect("a version vector");
                let entries = devices[from].entries_since(&vector).expect("entries");
                let target = devices.get_mut(to).expect("a device");
                let report = target.apply(&entries).expect("applying entries");
                assert!(
                    report.refused.is_empty() && report.held_back == 0,
                    "{at}: {from} to {to}: {report:?}"
                );
                moved |= report.applied > 0;
                target
                    .check_derived_tables()
                    .unwrap_or_else(|e| panic!("{at}: device {to} after sync: {e}"));
            }
        }
        if !moved {
            break;
        }
    }
}

fn merge_write(
    db: &mut Database,
    contents: &mut Contents,
    step: &JsonValue,
) -> cairndb_core::Result<()> {
    let s = |k: &str| step[k].as_str().unwrap_or_default().to_owned();
    let (collection, key, id) = (s("collection"), s("key"), s("id"));
    let mut put = |value: &JsonValue| {
        contents.manifest(
            value["mediaType"].as_str().expect("a media type"),
            value["content"].as_str().expect("a content"),
        )
    };
    match step["op"].as_str().expect("an op") {
        "insert" => {
            let attachments: BTreeMap<String, AttachmentManifest> = step
                .get("attachments")
                .and_then(JsonValue::as_object)
                .map(|a| a.iter().map(|(id, v)| (id.clone(), put(v))).collect())
                .unwrap_or_default();
            let values = map(&step["values"]);
            db.write(|tx| attachments::insert(tx, &collection, &values, &attachments))
                .map(|_| ())
        }
        "update" => db.update(&collection, &key, &map(&step["values"])),
        "delete" => db.delete(&collection, &key),
        "resolveDelete" => {
            db.resolve_delete(&collection, &key, step["keep"].as_bool().expect("keep"))
        }
        "putAttachment" => {
            let manifest = put(step);
            db.write(|tx| attachments::put(tx, &collection, &key, Some(&id), &manifest))
                .map(|_| ())
        }
        "removeAttachment" => db.write(|tx| attachments::remove(tx, &collection, &key, &id)),
        "resolveAttachment" => {
            if step["value"].is_null() {
                db.write(|tx| {
                    attachments::resolve(tx, &collection, &key, &id, AttachmentChoice::Remove)
                })
            } else {
                let manifest = put(&step["value"]);
                db.write(|tx| {
                    attachments::resolve(
                        tx,
                        &collection,
                        &key,
                        &id,
                        AttachmentChoice::Put(&manifest),
                    )
                })
            }
        }
        other => panic!("the step `{other}` is not a write"),
    }
}

fn merge_vector(vector: &JsonValue) {
    let id = vector["id"].as_str().expect("an id");
    let schema = Schema::from_json(&vector["schema"]).expect("the schema");
    let mut devices = BTreeMap::new();
    let mut platforms = BTreeMap::new();
    for (index, name) in vector["devices"]
        .as_array()
        .expect("devices")
        .iter()
        .enumerate()
    {
        let name = name.as_str().expect("a name");
        let (db, platform) = open(
            std::slice::from_ref(&schema),
            index as u64 + 1,
            name.as_bytes()[0],
        );
        devices.insert(name.to_owned(), db);
        platforms.insert(name.to_owned(), platform);
    }
    let mut contents = Contents::default();
    for (index, step) in vector["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .enumerate()
    {
        let at = format!("{id}: step {index}");
        if let Some(names) = step.get("sync") {
            let names: Vec<String> = names
                .as_array()
                .expect("devices")
                .iter()
                .map(|n| n.as_str().expect("a device").to_owned())
                .collect();
            sync(&at, &mut devices, &names);
            continue;
        }
        if let Some(names) = step.get("check") {
            for name in names.as_array().expect("devices") {
                let name = name.as_str().expect("a device");
                check_state(
                    &format!("{at}: {name}"),
                    &devices[name],
                    &contents,
                    &step["expect"],
                );
            }
            continue;
        }
        let name = step["device"].as_str().expect("a device");
        platforms[name].set_time(step["time"].as_i64().expect("a time"));
        let db = devices.get_mut(name).expect("a device");
        let result = merge_write(db, &mut contents, step);
        match (step.get("expectError").and_then(JsonValue::as_str), result) {
            (None, Ok(())) => {}
            (Some(error), Err(e)) => assert_eq!(e.name(), error, "{at}: {e}"),
            (None, Err(e)) => panic!("{at}: fails: {e}"),
            (Some(error), Ok(())) => panic!("{at}: should fail with {error}"),
        }
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("{at}: derived tables differ from the log: {e}"));
    }
    for (name, db) in &devices {
        check_state(&format!("{id}: {name}"), db, &contents, &vector["expect"]);
    }
}

fn received_vector(vector: &JsonValue) {
    let id = vector["id"].as_str().expect("an id");
    let schemas: Vec<Schema> = vector["schemas"]
        .as_array()
        .expect("schemas")
        .iter()
        .map(|s| Schema::from_json(s).expect("a schema"))
        .collect();
    for step in vector["steps"].as_array().expect("steps") {
        // Each step on a fresh device, so refusals never depend on what came before.
        let (mut db, _) = open(&schemas, 1, b'A');
        let note = step["note"].as_str().unwrap_or_default();
        let entries: Vec<Entry> = step["receive"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|e| Entry::from_bytes(unhex(e.as_str().expect("hex"))))
            .collect();
        let report = db.apply(&entries).expect("applying entries");
        let expect = &step["expect"];
        let got: Vec<(u64, String)> = report
            .refused
            .iter()
            .map(|(i, e)| (*i as u64, e.name().to_owned()))
            .collect();
        let want: Vec<(u64, String)> = expect["refused"]
            .as_array()
            .expect("refused")
            .iter()
            .map(|r| {
                (
                    r["index"].as_u64().expect("an index"),
                    r["error"].as_str().expect("an error").to_owned(),
                )
            })
            .collect();
        assert_eq!(got, want, "{id}: {note}: {:?}", report.refused);
        assert_eq!(
            (report.applied, report.already_held, report.held_back),
            (
                usize::try_from(expect["applied"].as_u64().expect("applied")).expect("usize"),
                usize::try_from(expect["alreadyHeld"].as_u64().expect("held")).expect("usize"),
                usize::try_from(expect["heldBack"].as_u64().expect("back")).expect("usize"),
            ),
            "{id}: {note}"
        );
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("{id}: {note}: {e}"));
    }
}

/// The bytes of a content of the encoding vectors: byte i is i mod 251.
fn pattern(length: u64) -> Vec<u8> {
    (0..length)
        .map(|i| u8::try_from(i % 251).expect("a byte"))
        .collect()
}

/// The encoding vector's contents, as manifests without a media type, by name.
fn encoding_contents(id: &str, vector: &JsonValue) -> BTreeMap<String, AttachmentManifest> {
    let mut manifests: BTreeMap<String, AttachmentManifest> = BTreeMap::new();
    for (name, c) in vector["contents"].as_object().expect("contents") {
        assert_eq!(c["pattern"], "byte i is i mod 251", "{id}: a known pattern");
        let content = pattern(c["length"].as_u64().expect("a length"));
        let to32 = |k: &str| -> [u8; 32] {
            unhex(c[k].as_str().expect("hex"))
                .try_into()
                .expect("32 bytes")
        };
        let size = u64::try_from(content.len()).expect("a size");
        manifests.insert(
            name.clone(),
            AttachmentManifest {
                media_type: String::new(),
                size,
                hash: Sha256::digest(&content).into(),
                key: AttachmentKey::copy_from(&to32("attachmentKey")),
                address: to32("address"),
                length: stream_length(size, 4_096).expect("a length"),
            },
        );
    }
    manifests
}

fn encoding_vector(vector: &JsonValue) {
    let id = vector["id"].as_str().expect("an id");
    let schemas: Vec<Schema> = vector["schemas"]
        .as_array()
        .expect("schemas")
        .iter()
        .map(|s| Schema::from_json(s).expect("a schema"))
        .collect();
    let (mut db, platform) = open(&schemas, 1, b'A');
    let own = unhex(vector["device"].as_str().expect("a device"));
    let manifests = encoding_contents(id, vector);
    let with_type = |content: &str, media_type: &str| {
        let m = &manifests[content];
        AttachmentManifest {
            media_type: media_type.to_owned(),
            size: m.size,
            hash: m.hash,
            key: AttachmentKey::copy_from(m.key.as_bytes()),
            address: m.address,
            length: m.length,
        }
    };
    for m in vector["manifests"].as_array().expect("manifests") {
        let manifest = with_type(
            m["content"].as_str().expect("a content"),
            m["mediaType"].as_str().expect("a media type"),
        );
        assert_eq!(
            hex(&manifest.to_cbor()),
            m["cbor"].as_str().expect("cbor"),
            "{id}: the manifest of {}",
            m["content"]
        );
    }
    for (index, step) in vector["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .enumerate()
    {
        platform.set_time(step["time"].as_i64().expect("a time"));
        let before = db.entries_since(&BTreeMap::new()).expect("entries").len();
        db.write(|tx| {
            for w in step["transaction"].as_array().expect("writes") {
                let s = |k: &str| w[k].as_str().unwrap_or_default().to_owned();
                let put = |v: &JsonValue| {
                    with_type(
                        v["content"].as_str().expect("a content"),
                        v["mediaType"].as_str().expect("a media type"),
                    )
                };
                match s("op").as_str() {
                    "insert" => {
                        let attachments: BTreeMap<String, AttachmentManifest> = w
                            .get("attachments")
                            .and_then(JsonValue::as_object)
                            .map(|a| a.iter().map(|(id, v)| (id.clone(), put(v))).collect())
                            .unwrap_or_default();
                        attachments::insert(
                            tx,
                            &s("collection"),
                            &map(&w["values"]),
                            &attachments,
                        )?;
                    }
                    "putAttachment" => {
                        attachments::put(tx, &s("collection"), &s("key"), Some(&s("id")), &put(w))?;
                    }
                    "removeAttachment" => {
                        attachments::remove(tx, &s("collection"), &s("key"), &s("id"))?;
                    }
                    other => panic!("{id}: unknown write {other}"),
                }
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{id}: step {index}: {e}"));
        let entries = db.entries_since(&BTreeMap::new()).expect("entries");
        assert_eq!(entries.len(), before + 1, "{id}: step {index}: one entry");
        let mut entry = entries.last().expect("an entry").as_bytes().to_vec();
        assert_eq!(entry[2..18], db.device_id(), "{id}: the device id");
        entry[2..18].copy_from_slice(&own);
        assert_eq!(
            hex(&entry),
            step["expect"]["entry"].as_str().expect("an entry"),
            "{id}: step {index}: the entry"
        );
        assert_eq!(
            hex(&Sha256::digest(&entry)),
            step["expect"]["digest"].as_str().expect("a digest"),
            "{id}: step {index}: the digest"
        );
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("{id}: step {index}: {e}"));
    }
}

#[test]
fn attachment_vectors() {
    let mut files: Vec<PathBuf> = std::fs::read_dir(vectors_dir())
        .expect("spec/vectors/attachments exists")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    let mut ran = 0;
    for file in &files {
        let vector: JsonValue =
            serde_json::from_str(&std::fs::read_to_string(file).expect("readable")).expect("JSON");
        let id = vector["id"].as_str().expect("an id");
        match id.split('-').next() {
            Some("merge") => merge_vector(&vector),
            Some("received") => received_vector(&vector),
            Some("encoding") => encoding_vector(&vector),
            _ => panic!("{id}: an attachment vector of an unknown form"),
        }
        ran += 1;
    }
    assert_eq!(ran, files.len());
    assert!(ran >= 12, "every attachment vector runs");
    println!("attachment vectors: {ran} files");
}
