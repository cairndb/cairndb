//! Noticing a write-ahead log that is not the database file's own: a crash leaves the log
//! beside the file, and a backup put in the file's place is then read through it
//! (`spec/storage.md` section 4.5).

use std::collections::HashSet;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ffi};

use super::probe::kind_error;
use crate::error::{Error, ErrorKind, Result};

/// The length of the log's own header, and of the header before each page in it.
const LOG_HEADER: i64 = 32;
const FRAME_HEADER: i64 = 24;
/// SQLite never uses the page that holds this byte.
const LOCK_BYTE: i64 = 0x4000_0000;

/// Refuses with `storage` a database that counts a page which neither its file nor its log
/// holds. `conn` has the file open in exclusive locking mode, so neither changes meanwhile.
///
/// A stop never leaves this: SQLite logs every page it adds to a database, and starts a log
/// again only once the file holds every page of the one before. A database like this is
/// damaged however it came about, so this never refuses a healthy one. It does not notice a
/// wrong log whose missing changes added no page, nor one that does not hold page 1, where the
/// count of pages is.
pub(super) fn check_log_belongs(conn: &Connection) -> Result<()> {
    // For some connections this is the first read: the file may not be SQLite, or be open
    // elsewhere.
    let pages: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(kind_error)?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let Some(file) = OpenFile::of(conn, ffi::SQLITE_FCNTL_FILE_POINTER)? else {
        return Ok(());
    };
    let in_file = file.size()? / page_size;
    let lock_page = LOCK_BYTE / page_size + 1;
    let past_the_end = in_file + 1..=pages;
    let needed = pages - in_file - i64::from(past_the_end.contains(&lock_page));
    if needed <= 0 {
        return Ok(());
    }
    // Pages past the file's end: each must be in the log. Frames SQLite would not use, such as
    // those of a transaction that did not finish, count too, which can only let more through.
    let mut in_log = HashSet::new();
    if let Some(log) = OpenFile::of(conn, ffi::SQLITE_FCNTL_JOURNAL_POINTER)? {
        let mut salts = [0; 8];
        let mut at = LOG_HEADER;
        let mut frame = [0; 24];
        if log.read(&mut salts, 16)? {
            while log.read(&mut frame, at)? && frame[8..16] == salts {
                let page = i64::from(u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]));
                if past_the_end.contains(&page) && page != lock_page {
                    in_log.insert(page);
                }
                at += FRAME_HEADER + page_size;
            }
        }
    }
    if i64::try_from(in_log.len()).is_ok_and(|held| held >= needed) {
        return Ok(());
    }
    // Closing must not copy the log into the file, nor delete it.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    Err(Error::new(
        ErrorKind::Storage,
        "the database file and the write-ahead log beside it (the file with `-wal` added to its \
         name) do not belong together, or the file was cut short: the log counts on pages that \
         neither holds. Nothing was changed. Only if you put a backup in the place of the \
         database file, move the files with `-wal` and `-shm` added to its name away, and open \
         it again. Otherwise keep both files: the log may hold the latest changes",
    ))
}

/// A file SQLite has open for a connection, read through the connection's file layer.
struct OpenFile<'a> {
    file: *mut ffi::sqlite3_file,
    methods: &'a ffi::sqlite3_io_methods,
}

impl<'a> OpenFile<'a> {
    /// The file that `operation` (`SQLITE_FCNTL_FILE_POINTER` or `_JOURNAL_POINTER`) names, or
    /// `None` if it is not open.
    #[allow(
        unsafe_code,
        reason = "SQLite gives its open files only through sqlite3_file_control"
    )]
    fn of(conn: &'a Connection, operation: std::ffi::c_int) -> Result<Option<Self>> {
        let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
        // SAFETY: `conn.handle()` is the open connection's handle. Both operations write one
        // pointer to the address given, which lives on this stack frame for the call.
        let code = unsafe {
            ffi::sqlite3_file_control(
                conn.handle(),
                c"main".as_ptr(),
                operation,
                std::ptr::from_mut(&mut file).cast(),
            )
        };
        if code != ffi::SQLITE_OK {
            return Err(Error::new(
                ErrorKind::Storage,
                format!("SQLite did not give its open file (code {code})"),
            ));
        }
        // SAFETY: a pointer that is not null is to a file object of the connection's pager,
        // which keeps it while the connection is open and does not move it; the log's is
        // closed only when the journal mode changes, which nothing does while an `OpenFile`
        // lives. `pMethods` is null for a file that is not open, and otherwise points to its
        // file layer's table, which outlives the file.
        let methods = unsafe { file.as_ref().and_then(|f| f.pMethods.as_ref()) };
        Ok(methods.map(|methods| Self { file, methods }))
    }

    /// The file's length in bytes.
    #[allow(unsafe_code, reason = "a call of SQLite's file layer")]
    fn size(&self) -> Result<i64> {
        let mut size = 0;
        let code = self.methods.xFileSize.map_or(ffi::SQLITE_ERROR, |call| {
            // SAFETY: `file` is open (see `of`), the method is its own, and `size` lives on
            // this stack frame for the call.
            unsafe { call(self.file, &raw mut size) }
        });
        if code == ffi::SQLITE_OK {
            Ok(size)
        } else {
            Err(Error::new(
                ErrorKind::Storage,
                format!("the size of the database file could not be read (code {code})"),
            ))
        }
    }

    /// Fills `bytes` from `offset`; `false` past the end of the file, or at an encrypted frame
    /// that does not open, which ends the log for SQLite too. Any other failure is an error, so
    /// that a disk that does not read is not taken for a log that does not belong.
    #[allow(unsafe_code, reason = "a call of SQLite's file layer")]
    fn read(&self, bytes: &mut [u8], offset: i64) -> Result<bool> {
        let length = std::ffi::c_int::try_from(bytes.len()).unwrap_or(0);
        let code = self.methods.xRead.map_or(ffi::SQLITE_ERROR, |call| {
            // SAFETY: `file` is open (see `of`), the method is its own, and it writes at most
            // `length` bytes to `bytes`, which is that long.
            unsafe { call(self.file, bytes.as_mut_ptr().cast(), length, offset) }
        });
        match code {
            ffi::SQLITE_OK => Ok(true),
            ffi::SQLITE_IOERR_SHORT_READ | ffi::SQLITE_IOERR_DATA => Ok(false),
            code => Err(Error::new(
                ErrorKind::Storage,
                format!("the write-ahead log could not be read (code {code})"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::database::open::set_exclusive;

    const PAGE: usize = 512;
    const FRAME: usize = PAGE + 24;

    /// splitmix64, seeded, so that a run can be repeated.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            usize::try_from((z ^ (z >> 31)) % n as u64).unwrap()
        }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cairndb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn connect(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        set_exclusive(&conn).unwrap();
        conn
    }

    /// Checks the database made of `file` and `log`, which must be whole if the check passes.
    fn check(dir: &Path, file: &[u8], log: &[u8]) -> Result<()> {
        let path = dir.join("stopped");
        std::fs::write(&path, file).unwrap();
        std::fs::write(dir.join("stopped-wal"), log).unwrap();
        let conn = connect(&path);
        let checked = check_log_belongs(&conn);
        if checked.is_ok() {
            let whole: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(whole, "ok");
        }
        checked
    }

    /// The pages of `log` up to its last commit, in page order, as a checkpoint copies them, and
    /// how many pages the database then has.
    fn committed(log: &[u8]) -> (BTreeMap<usize, &[u8]>, usize) {
        let word = |at: usize| u32::from_be_bytes(log[at..at + 4].try_into().unwrap()) as usize;
        let (mut pages, mut open, mut size) = (BTreeMap::new(), BTreeMap::new(), 0);
        let mut at = 32;
        while at + FRAME <= log.len() && log[at + 8..at + 16] == log[16..24] {
            open.insert(word(at), &log[at + 24..at + FRAME]);
            if word(at + 4) != 0 {
                size = word(at + 4);
                pages.append(&mut open);
            }
            at += FRAME;
        }
        pages.retain(|page, _| *page <= size);
        (pages, size)
    }

    /// One transaction or more: rows that take many pages, rows that go, savepoints rolled
    /// back, a cache too small for the transaction, pages given back to the file system.
    fn change(conn: &Connection, random: &mut Random) {
        let n = random.below(60);
        let bytes = random.below(3000);
        let sql = match random.below(8) {
            0..=2 => format!("INSERT INTO t (x) VALUES (zeroblob({bytes}))"),
            3 => format!(
                "INSERT INTO t (x) WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c
                 WHERE i < {n}) SELECT randomblob({bytes}) FROM c"
            ),
            4 => format!("DELETE FROM t WHERE id % 7 = {}", n % 7),
            5 => format!("DELETE FROM t WHERE id > {n}; PRAGMA incremental_vacuum"),
            6 => format!("UPDATE t SET x = randomblob({bytes}) WHERE id = {n}"),
            _ => format!(
                "BEGIN; INSERT INTO t (x) VALUES (randomblob(9000)); SAVEPOINT s;
                 INSERT INTO t (x) VALUES (randomblob(90000)); DELETE FROM t WHERE id % 2 = 0;
                 ROLLBACK TO s; INSERT INTO t (x) VALUES (zeroblob({bytes})); COMMIT"
            ),
        };
        conn.execute_batch(&sql).unwrap();
    }

    /// A database just over 1 GiB, whose last pages are still in the log: the page SQLite never
    /// uses is in neither the file nor the log. The file is mostly a hole.
    #[test]
    fn the_page_sqlite_never_uses_is_not_missed() {
        let dir = folder("lock-page");
        let path = dir.join("db");
        let conn = connect(&path);
        conn.execute_batch("PRAGMA page_size = 65536").unwrap();
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        conn.execute_batch("CREATE TABLE t (x BLOB)").unwrap();
        conn.close().unwrap();
        // The page count in the header, and the file's length: every page before that one.
        let pages = u32::try_from(LOCK_BYTE / 65_536).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[28..32].copy_from_slice(&pages.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(u64::try_from(LOCK_BYTE).unwrap()).unwrap();
        drop(file);

        let conn = connect(&path);
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        conn.execute_batch("INSERT INTO t VALUES (zeroblob(200000))")
            .unwrap();
        conn.close().unwrap();
        let length = std::fs::metadata(&path).unwrap().len();
        assert_eq!(i64::try_from(length).unwrap(), LOCK_BYTE);
        let conn = connect(&path);
        let count: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        assert!(count > i64::from(pages) + 1, "{count}");
        check_log_belongs(&conn).unwrap();
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        conn.close().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every state a stop can leave, after each of many commits: the files as they are; the
    /// log cut short anywhere, as a power cut leaves it; and a checkpoint cut off after any
    /// number of its pages. None is refused. The same log beside an older file whose
    /// missing changes added pages is.
    #[test]
    fn no_stop_is_taken_for_a_log_that_does_not_belong() {
        let dir = folder("missing-pages");
        let path = dir.join("db");
        let mut random = Random(7);
        let conn = connect(&path);
        conn.execute_batch(&format!(
            "PRAGMA page_size = {PAGE}; PRAGMA auto_vacuum = INCREMENTAL"
        ))
        .unwrap();
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        let mut base = std::fs::read(&path).unwrap();
        let first = base.clone();
        conn.query_row("PRAGMA wal_autocheckpoint = 0", [], |_| Ok(()))
            .unwrap();
        conn.execute_batch(
            "PRAGMA cache_size = 10; CREATE TABLE t (id INTEGER PRIMARY KEY, x BLOB)",
        )
        .unwrap();
        let (mut salts, mut before) = (Vec::new(), base.clone());
        let (mut cut_short, mut refused) = (0, 0);
        for _ in 0..100 {
            change(&conn, &mut random);
            let file = std::fs::read(&path).unwrap();
            let log = std::fs::read(dir.join("db-wal")).unwrap();
            assert_eq!(file, before, "only the checkpoint below changes the file");
            if log[16..24] != salts[..] {
                // The log began again: the file it began on is the one the checkpoint left.
                salts = log[16..24].to_vec();
                base.clone_from(&before);
            }
            check(&dir, &file, &log).unwrap();
            let (pages, size) = committed(&log);
            for _ in 0..2 {
                check(&dir, &base, &log[..random.below(log.len())]).unwrap();
                let mut part = base.clone();
                for (page, bytes) in pages.iter().take(random.below(pages.len() + 1)) {
                    part.resize(part.len().max(page * PAGE), 0);
                    part[(page - 1) * PAGE..page * PAGE].copy_from_slice(bytes);
                }
                cut_short += usize::from(part.len() > base.len());
                check(&dir, &part, &log).unwrap();
            }
            // The file as it was made, before any checkpoint.
            // Frames left after the last commit, of a savepoint rolled back, count as held.
            let held: HashSet<usize> = log[32..]
                .as_chunks::<FRAME>()
                .0
                .iter()
                .filter(|frame| frame[8..16] == log[16..24])
                .map(|frame| u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize)
                .collect();
            // The page count is in page 1: a log without it does not tell.
            let missing = (first.len() / PAGE + 1..=size).any(|page| !held.contains(&page));
            if missing && held.contains(&1) {
                let error = check(&dir, &first, &log).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Storage);
                assert_eq!(std::fs::read(dir.join("stopped")).unwrap(), first);
                assert_eq!(std::fs::read(dir.join("stopped-wal")).unwrap(), log);
                refused += 1;
            }
            if random.below(4) == 0 {
                conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
                    .unwrap();
                before = std::fs::read(&path).unwrap();
                check(&dir, &before, &log).unwrap();
            }
        }
        assert!(cut_short > 20 && refused > 5, "{cut_short} {refused}");
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
