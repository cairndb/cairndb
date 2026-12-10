//! Database size on disk for 100,000 records: plain SQLite, CairnDB with one write per record,
//! and CairnDB with five writes per record (an insert and four updates) under the history
//! settings `forever` and `off`. Storage format 2 keeps the whole log whatever the setting
//! (ADR 0009), so the two should match.
//!
//! Run: `cargo bench -p cairndb --bench size`. It prints a table; it is not a criterion
//! benchmark, as each case is one long run.

mod workload;

use std::path::Path;
use std::time::Instant;

use cairndb::Database;

use workload::{
    FILL_BATCH, TempDir, fill, items_v1, key, open_file, plain_fill, plain_open, price,
    price_update,
};

const RECORDS: usize = 100_000;

/// Updates each record's price `times` times, [`FILL_BATCH`] updates per transaction.
fn update_all(db: &mut Database, times: usize) {
    for round in 1..=times {
        for start in (0..RECORDS).step_by(FILL_BATCH) {
            db.write(|tx| {
                for i in start..start + FILL_BATCH {
                    tx.update("items", &key(i), &price_update(price(i + round)))?;
                }
                Ok(())
            })
            .expect("updates");
        }
    }
}

/// The bytes of a database file and its WAL file, if any.
fn size_of(path: &Path) -> u64 {
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().expect("a file").to_string_lossy()
    ));
    [path, wal.as_path()]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

fn megabytes(bytes: u64) -> String {
    let tenths = bytes * 10 / 1_000_000;
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn ratio(bytes: u64, base: u64) -> String {
    let tenths = (bytes * 10 + base / 2) / base;
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn cairndb(history: &str, updates: usize) -> (u64, f64) {
    let dir = TempDir::new("size");
    let start = Instant::now();
    let mut db = open_file(&dir, &[items_v1(history)]);
    fill(&mut db, 0, RECORDS);
    update_all(&mut db, updates);
    db.close().expect("closes");
    (
        size_of(&dir.file("bench.cairn")),
        start.elapsed().as_secs_f64(),
    )
}

fn main() {
    // `cargo bench` passes its filter on: run only when it names this benchmark, or none.
    // A word after an option (`--save-baseline base`) is the option's value, not a filter.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let filters: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| {
            !a.starts_with('-')
                && (*i == 0 || !args[i - 1].starts_with("--") || args[i - 1] == "--bench")
        })
        .map(|(_, a)| a)
        .collect();
    if !filters.is_empty() && !filters.iter().any(|f| "size".contains(f.as_str())) {
        return;
    }

    let dir = TempDir::new("size-sqlite");
    let path = dir.file("plain.sqlite");
    let start = Instant::now();
    let mut conn = plain_open(&path);
    plain_fill(&mut conn, 0, RECORDS);
    for round in 1..=4 {
        for start in (0..RECORDS).step_by(FILL_BATCH) {
            let tx = conn.transaction().expect("begins");
            for i in start..start + FILL_BATCH {
                tx.prepare_cached("UPDATE items SET price = ?1 WHERE key = ?2")
                    .expect("prepares")
                    .execute(rusqlite::params![price(i + round), key(i)])
                    .expect("updates");
            }
            tx.commit().expect("commits");
        }
    }
    drop(conn);
    let plain = (size_of(&path), start.elapsed().as_secs_f64());

    let cases = [
        ("plain SQLite, 5 writes per record", plain),
        ("CairnDB, 1 write per record", cairndb("forever", 0)),
        (
            "CairnDB, 5 writes per record, history forever",
            cairndb("forever", 4),
        ),
        (
            "CairnDB, 5 writes per record, history off",
            cairndb("off", 4),
        ),
    ];
    println!("Size on disk of {RECORDS} records (main file and WAL, after closing)");
    println!();
    println!("| Case | MB | Times plain SQLite | Seconds to write |");
    println!("|---|---|---|---|");
    for (name, (bytes, seconds)) in cases {
        println!(
            "| {name} | {} | {} | {seconds:.1} |",
            megabytes(bytes),
            ratio(bytes, plain.0)
        );
    }
}
