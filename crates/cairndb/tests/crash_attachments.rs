//! Crash test of attachments: a child process prepares content, puts it on records, replaces
//! and removes attachments and deletes records, in a loop, and is killed at a random moment:
//! often while it prepares content, which takes many SQLite transactions. After each kill the
//! parent opens the database again and checks it:
//!
//! - it opens, and its derived tables equal what its change log gives;
//! - when the child's last line reports a put committed, with no write begun after it, the
//!   record shows that attachment;
//! - every attachment a record shows reads back whole, its content checked against its hash;
//! - the device store holds exactly the content in use: content prepared and never put is gone
//!   once the database opened, and each stream's parts are whole.
//!
//! The child is this test binary again, run with `CAIRNDB_ATTACHMENT_CRASH_CHILD` set. The
//! number of kills comes from `CAIRNDB_ATTACHMENT_CRASH_KILLS` (default 10) and the seed from
//! `CAIRNDB_ATTACHMENT_CRASH_SEED`. It runs on the native platform, as apps do.

#![cfg(feature = "attachments")]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use cairndb::attachments::{AttachmentWrites, Attachments};
use cairndb::{Database, Location, Schema, SystemPlatform, Value};

fn schema() -> Schema {
    Schema::parse(
        r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
            "attachments": true, "fields": {"id": {"type": "string"}}}}}"#,
    )
    .expect("a schema")
}

fn open(dir: &Path) -> cairndb::Result<Database> {
    Database::open(
        Location::File(&dir.join("db.sqlite")),
        "crash",
        &[schema()],
        Box::new(SystemPlatform::new(dir.join("devices"))?),
    )
}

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

fn print(out: &mut impl Write, line: &str) {
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .expect("prints");
}

// --- The child ------------------------------------------------------------------------------

/// The child's loop. Runs only in the child process; in a normal test run it returns at once.
#[test]
fn attachment_crash_child() {
    let Ok(dir) = std::env::var("CAIRNDB_ATTACHMENT_CRASH_CHILD") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let mut random = Random(setting("CAIRNDB_ATTACHMENT_CRASH_CHILD_SEED", 1));
    let mut out = std::io::stdout().lock();
    let mut db = open(&dir).expect("opens");
    print(&mut out, "opened");
    let mut step = 0_u64;
    loop {
        step += 1;
        let key = format!("n{}", random.below(4));
        let id = format!("a{}", random.below(3));
        let exists = db.get("notes", &key).expect("reads").is_some();
        match random.below(8) {
            0 if exists => {
                print(&mut out, "begin");
                db.delete("notes", &key).expect("deletes");
            }
            1 if exists => {
                print(&mut out, "begin");
                // It may show no attachment of that id: that is fine here.
                let _ = db.write(|tx| tx.remove_attachment("notes", &key, &id));
            }
            _ => {
                let size = random.below(300_000);
                let content: Vec<u8> = (0..size).map(|i| (i ^ step).to_le_bytes()[0]).collect();
                let prepared = db
                    .prepare_attachment("notes", "application/octet-stream", size, &content[..])
                    .expect("prepares");
                if random.below(5) == 0 {
                    // Prepared and never put.
                    continue;
                }
                print(&mut out, "begin");
                db.write(|tx| {
                    if !exists {
                        let record = BTreeMap::from([("id".to_owned(), Value::from(key.as_str()))]);
                        tx.insert("notes", &record)?;
                    }
                    tx.put_attachment("notes", &key, Some(&id), &prepared)
                })
                .expect("puts");
                print(&mut out, &format!("committed {key} {id} {size}"));
            }
        }
    }
}

// --- The parent -----------------------------------------------------------------------------

/// How long the parent waits for the child to open: far more than it needs.
const CHILD_LINE_WAIT: Duration = Duration::from_secs(60);

/// Starts the child, kills it `delay` after it opened, or without one once it committed a put, and
/// returns the put its last line reports committed, if it is one.
fn run_child(dir: &Path, seed: u64, delay: Option<Duration>) -> Option<String> {
    let mut child = Command::new(std::env::current_exe().expect("the test binary"))
        .args([
            "--exact",
            "attachment_crash_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CAIRNDB_ATTACHMENT_CRASH_CHILD", dir)
        .env("CAIRNDB_ATTACHMENT_CRASH_CHILD_SEED", seed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the child starts");
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let (lines, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let mut lines_seen = Vec::new();
    let until = std::time::Instant::now() + CHILD_LINE_WAIT;
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        let Ok(line) = received.recv_timeout(left) else {
            break;
        };
        let reached = match delay {
            Some(_) => line.ends_with("opened"),
            None => line.contains("committed "),
        };
        lines_seen.push(line);
        if reached {
            std::thread::sleep(delay.unwrap_or_default());
            break;
        }
    }
    let _ = child.kill();
    child.wait().expect("the child ends");
    reader.join().expect("the reader ends");
    let errors = errors.join().expect("the reader ends");
    lines_seen.extend(received.try_iter());
    assert!(!errors.contains("panicked"), "the child failed: {errors}");
    assert!(
        lines_seen.iter().any(|l| l.ends_with("opened")),
        "the child never opened: {errors}"
    );
    lines_seen
        .last()
        .and_then(|l| l.split_once("committed "))
        .map(|(_, put)| put.to_owned())
}

/// Opens the database after a kill and checks it whole.
fn check(dir: &Path, last: Option<&str>) {
    let db = open(dir).expect("opens after a kill");
    db.check_derived_tables()
        .expect("derived tables as the log gives");
    let mut in_use = 0;
    let mut shown = BTreeSet::new();
    for record in db
        .find("notes", &cairndb::Query::parse("{}").expect("a query"))
        .expect("finds")
        .records
    {
        for attachment in db.attachments("notes", &record.key).expect("lists") {
            let mut content = Vec::new();
            db.read_attachment("notes", &record.key, &attachment.info.id)
                .expect("opens the content")
                .read_to_end(&mut content)
                .expect("content that checks");
            assert_eq!(content.len() as u64, attachment.info.size);
            shown.insert((
                record.key.clone(),
                attachment.info.id.clone(),
                attachment.info.size,
            ));
            in_use += 1;
        }
    }
    if let Some(last) = last {
        let mut parts = last.split(' ');
        let put = (
            parts.next().expect("a key").to_owned(),
            parts.next().expect("an id").to_owned(),
            parts
                .next()
                .expect("a size")
                .parse::<u64>()
                .expect("a size"),
        );
        assert!(
            shown.contains(&put),
            "the last put committed is not there: {last}"
        );
    }
    db.close().expect("closes");
    let conn = rusqlite::Connection::open(dir.join("db.sqlite")).expect("opens with SQLite");
    let contents: i64 = conn
        .query_row("SELECT COUNT(*) FROM cairn_contents", [], |r| r.get(0))
        .expect("counts");
    assert_eq!(
        contents, in_use,
        "the device store holds content not in use"
    );
    let broken: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cairn_contents c WHERE c.stored != c.length
                OR c.length != (SELECT COALESCE(SUM(length(bytes)), 0)
                    FROM cairn_content_parts p WHERE p.content = c.content)",
            [],
            |r| r.get(0),
        )
        .expect("counts");
    assert_eq!(broken, 0, "a stream is not whole");
}

#[test]
fn a_database_killed_while_it_prepares_and_puts_attachments_opens_whole() {
    let kills = setting("CAIRNDB_ATTACHMENT_CRASH_KILLS", 10);
    let mut random = Random(setting("CAIRNDB_ATTACHMENT_CRASH_SEED", 0xa77a));
    let dir = std::env::temp_dir().join(format!("cairndb-attachment-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    let mut commits = 0;
    for _ in 0..kills {
        let seed = random.next();
        let delay = Duration::from_millis(random.below(400));
        let last = run_child(&dir, seed, Some(delay));
        commits += usize::from(last.is_some());
        check(&dir, last.as_deref());
    }
    if commits == 0 {
        // On a slow machine every kill may land before the first put: one more waits for it.
        let last = run_child(&dir, random.next(), None);
        assert!(last.is_some(), "the last child never put an attachment");
        check(&dir, last.as_deref());
    }
    let _ = std::fs::remove_dir_all(&dir);
}
