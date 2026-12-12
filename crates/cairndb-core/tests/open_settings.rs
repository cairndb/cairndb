//! The SQLite settings an app chooses when it opens a database: page size, durability,
//! checkpoints and cache (`OpenOptions`).

mod support;

use std::sync::Arc;

use cairndb_core::{
    Checkpoint, Database, Durability, ErrorKind, Location, OpenOptions, TestPlatform,
};
use serde_json::json;

use support::{kind, record, sql, temp_file};

fn open(path: &std::path::Path, platform: &Arc<TestPlatform>, options: OpenOptions) -> Database {
    Database::open_with(
        Location::File(path),
        "test",
        &[support::shop::v1()],
        Box::new(Arc::clone(platform)),
        options,
    )
    .unwrap()
}

#[test]
fn a_new_file_takes_the_page_size_and_an_existing_one_keeps_its_own() {
    let path = temp_file("page-size");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let mut db = open(
        &path,
        &platform,
        OpenOptions::default().with_page_size(16_384),
    );
    db.insert(
        "items",
        &record(&json!({ "id": "a", "name": "Tea", "stock": 1 })),
    )
    .unwrap();
    db.close().unwrap();
    let page_size = |path| -> i64 {
        sql(path)
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(page_size(&path), 16_384);

    let db = open(
        &path,
        &platform,
        OpenOptions::default().with_page_size(1024),
    );
    assert!(db.get("items", "a").unwrap().is_some());
    db.close().unwrap();
    assert_eq!(
        page_size(&path),
        16_384,
        "an existing file keeps its page size"
    );
}

#[test]
fn values_out_of_range_are_refused_before_anything_is_made() {
    let path = temp_file("refused-settings");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    for options in [
        OpenOptions::default().with_page_size(4000),
        OpenOptions::default().with_page_size(256),
        OpenOptions::default().with_page_size(131_072),
        OpenOptions::default().with_checkpoint(Checkpoint::new(u32::MAX, None)),
        OpenOptions::default().with_checkpoint(Checkpoint::new(10, Some(u64::MAX))),
        OpenOptions::default().with_cache_size(u32::MAX),
    ] {
        let debug = format!("{options:?}");
        let result = Database::open_with(
            Location::File(&path),
            "test",
            &[support::shop::v1()],
            Box::new(Arc::clone(&platform)),
            options,
        );
        assert_eq!(kind(result), ErrorKind::InvalidValue, "{debug}");
        assert!(!path.exists(), "{debug}");
    }
}

#[test]
fn a_commit_lost_with_normal_durability_opens_as_an_earlier_copy_with_a_new_device_id() {
    // A power cut with `Durability::Normal` may lose the last commits but not the write-number
    // record, which is on the disk before each commit. The file is then as an earlier copy of
    // itself: here, a copy made before the last write.
    let path = temp_file("normal-durability");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let normal = || OpenOptions::default().with_durability(Durability::Normal);
    let mut db = open(&path, &platform, normal());
    let device = db.device_id();
    db.insert(
        "items",
        &record(&json!({ "id": "a", "name": "Tea", "stock": 1 })),
    )
    .unwrap();
    db.close().unwrap();
    let earlier = path.with_extension("earlier");
    std::fs::copy(&path, &earlier).unwrap();
    let mut db = open(&path, &platform, normal());
    db.insert(
        "items",
        &record(&json!({ "id": "b", "name": "Jam", "stock": 2 })),
    )
    .unwrap();
    db.close().unwrap();
    std::fs::copy(&earlier, &path).unwrap();

    let mut db = open(&path, &platform, normal());
    assert_ne!(
        db.device_id(),
        device,
        "the lost write's number is never used again"
    );
    assert!(db.get("items", "a").unwrap().is_some());
    assert!(db.get("items", "b").unwrap().is_none());
    db.insert(
        "items",
        &record(&json!({ "id": "c", "name": "Oil", "stock": 3 })),
    )
    .unwrap();
    db.check_derived_tables().unwrap();
    db.close().unwrap();
}

#[test]
fn checkpoints_follow_the_pages_and_size_limit_given() {
    // The log's size after the same writes: never copied back, or copied back every 4 pages
    // and cut to nothing each time.
    let mut sizes = Vec::new();
    for (name, checkpoint) in [
        ("never", Checkpoint::new(0, None)),
        ("often", Checkpoint::new(4, Some(0))),
    ] {
        let path = temp_file(&format!("checkpoint-{name}"));
        let platform = Arc::new(TestPlatform::new(1_000, 1));
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let mut db = open(
            &path,
            &platform,
            OpenOptions::default().with_checkpoint(checkpoint),
        );
        for n in 0..50 {
            db.insert(
                "items",
                &record(&json!({ "id": format!("r{n}"), "name": "x".repeat(2000), "stock": n })),
            )
            .unwrap();
        }
        sizes.push(std::fs::metadata(&wal).map_or(0, |m| m.len()));
        db.close().unwrap();
    }
    let [never, often] = sizes[..] else {
        unreachable!()
    };
    assert!(
        never > 4 * often,
        "never {never} bytes, often {often} bytes"
    );
}
