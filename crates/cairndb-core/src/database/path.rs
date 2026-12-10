//! Database paths as SQLite is given them: always file paths, never URIs the app wrote. SQLite
//! is built to read a file name that starts with `file:` as a URI, so that a `#` or `?` in it
//! would cut the path short and open another file; such a path is given to SQLite as
//! `./file:…`, the same file. (On Windows, the file system itself reads a `:` after the
//! drive as naming a data stream of a file, for any path.) The one URI is built here, from
//! the path, to check a file without changing it.

use std::borrow::Cow;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use super::Database;
use crate::error::{ErrorKind, Result, err};

/// `path` as SQLite must be given it to open exactly that file.
pub(super) fn sqlite_path(path: &Path) -> Cow<'_, Path> {
    if path.as_os_str().as_encoded_bytes().starts_with(b"file:") {
        Cow::Owned(Path::new(".").join(path))
    } else {
        Cow::Borrowed(path)
    }
}

impl Database {
    /// Checks a database path as Windows reads it: a `:` after the drive names a data stream
    /// inside another file (`report.txt:db`, or `file:shop`), so such a path is refused. Opening
    /// and deleting a file check it when the core is built for Windows; a binding that runs on
    /// Windows through WebAssembly, where the core cannot tell, checks it first with this.
    ///
    /// # Errors
    ///
    /// `invalidValue` if the path has a `:` after its drive.
    pub fn check_windows_path(path: &str) -> Result<()> {
        if names_a_stream(path) {
            err(
                ErrorKind::InvalidValue,
                format!(
                    "`{path}` has a `:` other than the one after its drive letter, which Windows reads as a data stream inside another file: choose a file name without `:`"
                ),
            )
        } else {
            Ok(())
        }
    }
}

/// On Windows, refuses a path with a `:` after its drive ([`Database::check_windows_path`]).
/// Elsewhere a `:` is an ordinary character of a file name.
pub(super) fn check_path(path: &Path) -> Result<()> {
    if cfg!(windows) {
        Database::check_windows_path(&path.to_string_lossy())
    } else {
        Ok(())
    }
}

/// Whether a Windows path names a data stream: it has a `:` after its drive. The drive is a
/// letter and `:` at the start, after a `\\?\` or `\\.\` prefix if there is one.
fn names_a_stream(path: &str) -> bool {
    let rest = ["\\\\?\\", "\\\\.\\", "//?/", "//./"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .unwrap_or(path);
    let bytes = rest.as_bytes();
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &rest[2..]
    } else {
        rest
    };
    rest.contains(':')
}

/// Opens the file at `path` with `flags`, as a file path, never as a URI.
pub(super) fn open_file(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(sqlite_path(path), flags - OpenFlags::SQLITE_OPEN_URI)
}

/// Opens the file at `path` read-only and immutable: the file only, with no lock and no file
/// made beside it. `None` if the path is not UTF-8, which a URI cannot hold.
pub(super) fn open_immutable(path: &Path) -> Option<rusqlite::Result<Connection>> {
    let uri = immutable_uri(path)?;
    Some(Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    ))
}

/// `path` as a SQLite URI that opens it immutable, or `None` if it is not UTF-8. The path is
/// kept as it is, every character but the plainest percent-encoded, so that SQLite gives the
/// file system the same path as a plain open would: `file:C:%5Cdata%5Ca.sqlite` on Windows,
/// `file:///home/a.sqlite` for an absolute path (an empty authority, so that a path starting
/// with `//` is not read as one).
fn immutable_uri(path: &Path) -> Option<String> {
    use std::fmt::Write as _;

    let text = path.to_str()?;
    let mut uri = String::from("file:");
    if text.starts_with('/') {
        uri.push_str("//");
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?immutable=1");
    Some(uri)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{names_a_stream, sqlite_path};

    #[test]
    fn a_path_starting_with_file_is_given_as_a_relative_path() {
        assert_eq!(
            sqlite_path(Path::new("file:shop#1?mode=ro")),
            Path::new(".").join("file:shop#1?mode=ro")
        );
        assert_eq!(
            sqlite_path(Path::new("shop.sqlite")),
            Path::new("shop.sqlite")
        );
        assert_eq!(
            sqlite_path(Path::new("data/file:shop")),
            Path::new("data/file:shop")
        );
    }

    #[test]
    fn a_colon_after_the_drive_names_a_stream() {
        for path in [
            "report.txt:db",
            "file:shop",
            r"C:\data\report.txt:db",
            r"\\?\C:\data\a:b",
            r"\\server\share\a:b",
            "C:report:db",
        ] {
            assert!(names_a_stream(path), "{path}");
        }
        for path in [
            r"C:\data\shop.sqlite",
            "C:shop.sqlite",
            r"\\?\C:\data\shop.sqlite",
            r"\\.\D:\shop",
            "data/shop",
            r"\\server\share\shop",
        ] {
            assert!(!names_a_stream(path), "{path}");
        }
    }
}
