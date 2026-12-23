//! Turning encryption on or off, and changing the file key (`spec/encryption.md` section 5.8):
//! a closed database is copied into a new file with SQLite's `VACUUM INTO`, the copy is checked,
//! and the core swaps the files in an order that a stop can always finish.

use std::fmt::Write as _;
use std::path::Path;

use cairndb_core::{Database, Error, ErrorKind, FileChange, LogLevel, Platform, Result};
use cairndb_crypto::PageKey;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use super::{Encryption, key_file, vfs};

/// Turns encryption on for the plain database at `path`: copies it into a new file encrypted
/// with `encryption`, whose key file has a slot for each of its ways, and swaps the files.
/// The database must be closed; opening it afterwards needs `encryption`'s ways.
///
/// A key file already beside the plain database is not its own: a database moved elsewhere may
/// need it. It is kept aside under a new name before the files are swapped, and
/// `keyFileReplaced` is logged through `platform`'s logger, about the database `name`.
///
/// # Errors
///
/// - `databaseLocked` if the database is open, in this process or another;
/// - `invalidValue` if there is no CairnDB database at `path` (also when the file is empty and a
///   write-ahead log beside it holds writes, which is left as it is), `name` is not a
///   database name, or the passphrase cost is outside its limits;
/// - `storage` if SQLite or the platform fails, or if the write-ahead log beside the file is not
///   its own, as when a backup was put in its place after a crash (`spec/storage.md` section
///   4.5). Until the files are swapped, the database is left as it was.
pub fn encrypt_database_file(
    path: &Path,
    name: &str,
    platform: &dyn Platform,
    encryption: &Encryption,
) -> Result<()> {
    Database::check_name(name)?;
    // Held until the files are swapped: no open makes a key file beside the plain one meanwhile.
    let _lock = make_checked_copy(path, platform, None, Some(encryption))?;
    if let Some(message) = key_file::keep_another_databases(platform, &key_file::key_path(path))?
        && let Some(logger) = platform.logger()
    {
        logger.send(LogLevel::Warn, name, "keyFileReplaced", |_| message);
    }
    FileChange::EncryptionOn.swap(path, platform)
}

/// Turns encryption off for the encrypted database at `path`, unlocked by `encryption`: copies
/// it into a plain file and swaps the files, removing the key file.
///
/// # Errors
///
/// As [`encrypt_database_file`], and `wrongKey`, `keyUnavailable` or `storage` as opening the
/// database would fail with `encryption`.
pub fn decrypt_database_file(
    path: &Path,
    platform: &dyn Platform,
    encryption: &Encryption,
) -> Result<()> {
    let _lock = make_checked_copy(path, platform, Some(encryption), None)?;
    FileChange::EncryptionOff.swap(path, platform)
}

/// Changes the file key of the encrypted database at `path`, unlocked by `current`: copies it
/// into a new file under a new file key, with a new key file whose slots are `new`'s ways, and
/// swaps the files. Whoever kept the old key file and an old secret can no longer open the new
/// file; the old file's bytes may stay on the disk after it is deleted.
///
/// # Errors
///
/// As [`decrypt_database_file`].
pub fn change_file_key(
    path: &Path,
    platform: &dyn Platform,
    current: &Encryption,
    new: &Encryption,
) -> Result<()> {
    let _lock = make_checked_copy(path, platform, Some(current), Some(new))?;
    FileChange::NewFileKey.swap(path, platform)
}

/// Section 5.8, steps 1 to 4: the checked copy, and the database's lock, which the caller holds
/// until it has swapped the files (steps 5 to 7).
fn make_checked_copy(
    path: &Path,
    platform: &dyn Platform,
    from: Option<&Encryption>,
    to: Option<&Encryption>,
) -> Result<Box<dyn std::any::Any + Send>> {
    Database::check_windows_path(&path.to_string_lossy())?;
    if let Some(to) = to {
        to.passphrase_cost
            .check()
            .map_err(|e| Error::new(ErrorKind::InvalidValue, format!("passphraseCost: {e}")))?;
    }
    // Held to the end: no open of the database, in this process or another, finishes or
    // cleans up a change, or creates a key file, while this one is made.
    let lock = platform.lock_file(&FileChange::lock_file(path))?;
    let finished = FileChange::finish_interrupted(path, platform)?;
    let (source, source_registration) = open_source(path, platform, from).map_err(|e| {
        if !finished {
            return e;
        }
        // The same change made again, perhaps: it is made already.
        Error::new(
            e.kind(),
            format!(
                "a change of the database's encryption that had stopped part way was finished \
                 now, and no other was made: {}",
                e.message()
            ),
        )
    })?;
    // Step 1: the old WAL holds nothing once the copy is made.
    let busy: i64 = source.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(Error::new(
            ErrorKind::DatabaseLocked,
            "the database is open in another connection",
        ));
    }
    let page_size: i64 = source.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let page_size = u32::try_from(page_size)
        .map_err(|_| Error::new(ErrorKind::Storage, "a page size beyond 32 bits"))?;

    let next = FileChange::next_file(path);
    let next_key = FileChange::next_key_file(path);
    let made = make_copy(platform, &source, &next, &next_key, to, page_size);
    let made = made.and_then(|()| {
        // Step 4: the old database is closed, so its WAL file is removed, and the copy synced.
        source
            .close()
            .map_err(|(_, e)| Error::from(e))
            .and_then(|()| platform.sync_file(&next))
            // Its owner's only before it takes the database's place: a plain copy holds the
            // records in the clear.
            .and_then(|()| platform.protect_files(&next))
    });
    drop(source_registration);
    if let Err(e) = made {
        // The copy's error is the one that matters; a copy left behind is removed at the next
        // open or copy.
        let _ = platform.remove_file(&next);
        let _ = platform.remove_file(&next_key);
        return Err(e);
    }
    Ok(lock)
}

/// Opens the database at `path` for a copy, through the layer if `from` is given, on a
/// connection with URI handling on (so that `VACUUM INTO` takes a URI) whose own file is named
/// by a URI built from the path, never by the app's text read as a URI.
fn open_source(
    path: &Path,
    platform: &dyn Platform,
    from: Option<&Encryption>,
) -> Result<(Connection, Option<vfs::Registration>)> {
    // Before SQLite sees them: it deletes the log beside an empty file at its first read, and
    // that log may be the only copy of the data.
    key_file::no_database(platform, path)?;
    let (uri, registration) = match from {
        Some(from) => {
            let key_path = key_file::key_path(path);
            let read = key_file::read(platform, &key_path)?.ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidValue,
                    "the database file has no key file beside it: it is not encrypted, or its \
                     key file is lost",
                )
            })?;
            let unlocked = key_file::unlock(&read, &from.ways)?;
            let page_key = PageKey::new(unlocked.file_key(), unlocked.file_id());
            let registration = vfs::register(path, page_key, unlocked.page_size(), false)?;
            (
                format!("{}?vfs={}", file_uri(path)?, vfs::NAME),
                Some(registration),
            )
        }
        None => (file_uri(path)?, None),
    };
    let source = Connection::open_with_flags(&uri, uri_flags())?;
    // Until the file is known to be CairnDB's and the log beside it its own: closing a
    // connection that refuses them must not copy the log into the file.
    source.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    source.busy_timeout(std::time::Duration::ZERO)?;
    source.execute_batch(
        "PRAGMA locking_mode = EXCLUSIVE; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 0",
    )?;
    FileChange::check_log_belongs(&source).map_err(|e| match e.kind() {
        ErrorKind::InvalidValue => not_a_database(),
        _ => e,
    })?;
    let is_cairndb: i64 = source
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'cairn_meta'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::NotADatabase) => not_a_database(),
            _ => Error::from(e),
        })?;
    if is_cairndb == 0 {
        return Err(not_a_database());
    }
    source.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok((source, registration))
}

/// Steps 2 to 4: the new key file, the copy with `VACUUM INTO`, and the copy checked.
fn make_copy(
    platform: &dyn Platform,
    source: &Connection,
    next: &Path,
    next_key: &Path,
    to: Option<&Encryption>,
    page_size: u32,
) -> Result<()> {
    // Its owner's only from the first byte: a plain copy holds the records in the clear.
    // `VACUUM INTO` writes into an empty file.
    platform.make_private_file(next)?;
    let Some(to) = to else {
        let uri = format!("{}?reserve=0&vfs={}", file_uri(next)?, vfs::base_name()?);
        source.execute("VACUUM INTO ?1", [uri])?;
        let copy = Connection::open_with_flags(file_uri(next)?, uri_flags())?;
        return check_integrity(copy);
    };
    // Step 2: a new file key and file id, and the new key file.
    let unlocked = key_file::create(
        platform,
        next_key,
        &to.ways,
        to.passphrase_cost,
        to.new_file.as_ref(),
        page_size,
        key_file::Database::Copied,
    )?;
    let page_key = || PageKey::new(unlocked.file_key(), unlocked.file_id());
    // Step 3: the copy's rollback journal is kept in memory, for this target only.
    let target = vfs::register(next, page_key(), page_size, true)?;
    let uri = format!(
        "{}?reserve={}&vfs={}",
        file_uri(next)?,
        key_file::reserved_bytes(),
        vfs::NAME
    );
    source.execute("VACUUM INTO ?1", [uri])?;
    drop(target);
    // Step 4: in WAL mode by way of an in-memory journal, then checked.
    let _target = vfs::register(next, page_key(), page_size, false)?;
    let copy = Connection::open_with_flags(
        format!("{}?vfs={}", file_uri(next)?, vfs::NAME),
        uri_flags(),
    )?;
    copy.execute_batch(
        "PRAGMA locking_mode = EXCLUSIVE; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 0",
    )?;
    copy.query_row("PRAGMA journal_mode = MEMORY", [], |_| Ok(()))?;
    let mode: String = copy.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::new(
            ErrorKind::Storage,
            format!("the encrypted copy went to journal mode {mode}, not WAL"),
        ));
    }
    check_integrity(copy)
}

/// Checks the copy with `PRAGMA integrity_check`, and closes it.
fn check_integrity(copy: Connection) -> Result<()> {
    let result: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    copy.close().map_err(|(_, e)| Error::from(e))?;
    if result == "ok" {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::Storage,
            format!("the copy of the database failed its integrity check: {result}"),
        ))
    }
}

/// `path` as a SQLite URI naming its absolute path: `file:///home/…`, `file:///C:/…` on Windows.
/// Every character but the plainest is percent-encoded, at least `%`, `?` and `#` (section 5.8).
///
/// In WebAssembly the binding gives absolute paths already (`/<name>` in the browser's file
/// pool, a resolved path in Node), and SQLite there reads a URI's path as it is: a Windows path
/// is given as `file:C:%5C…`, every backslash encoded, so that it reaches the file system
/// unchanged and never as a host.
pub(super) fn file_uri(path: &Path) -> Result<String> {
    #[cfg(not(target_family = "wasm"))]
    let absolute = std::path::absolute(path).map_err(|e| {
        Error::new(
            ErrorKind::Storage,
            format!("{}: the path cannot be made absolute: {e}", path.display()),
        )
    })?;
    #[cfg(target_family = "wasm")]
    let absolute = path.to_path_buf();
    let text = absolute.to_str().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidValue,
            "an encrypted database's path must be valid UTF-8",
        )
    })?;
    let text = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    };
    let mut uri = String::from("file:");
    if text.starts_with('/') {
        uri.push_str("//");
    } else if cfg!(not(target_family = "wasm")) {
        uri.push_str("///");
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    Ok(uri)
}

/// Read and write, an existing file only, with the name read as a URI.
fn uri_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

fn not_a_database() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "there is no CairnDB database at the path, or the encryption options do not fit it",
    )
}

#[cfg(test)]
mod tests {
    use super::file_uri;
    use std::path::Path;

    #[test]
    fn a_uri_names_the_absolute_path_with_its_specials_encoded() {
        let uri = file_uri(Path::new("data/a?b#c%d e.db")).unwrap();
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(uri.ends_with("/data/a%3Fb%23c%25d%20e.db"), "{uri}");
        assert!(!uri[8..].contains("//"), "{uri}");
    }
}
