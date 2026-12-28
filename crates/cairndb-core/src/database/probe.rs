//! Telling a CairnDB database from another file before opening or deleting it: a file that
//! holds another app's data is refused and left as it is (`spec/data-model.md` section 2).

use std::path::Path;

use rusqlite::Connection;
use rusqlite::config::DbConfig;

use super::open::set_exclusive;
use super::path::{open_file, open_immutable};
use super::swap::suffixed;
use crate::error::{Error, ErrorKind, Result};
use crate::platform::Platform;

/// What a SQLite file holds, for opening and deleting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileKind {
    /// A CairnDB database: it has `cairn_meta`.
    CairnDb,
    /// Another app's database: tables, or an application id or user version, but no
    /// `cairn_meta`.
    Foreign,
    /// Nothing yet: a new file, which may become a CairnDB database.
    Empty,
}

/// What the database open on `conn` holds.
pub(super) fn file_kind(conn: &Connection) -> rusqlite::Result<FileKind> {
    let (exists, objects, application, version): (i64, i64, i64, i64) = conn.query_row(
        "SELECT (SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'cairn_meta'),
                (SELECT count(*) FROM sqlite_master),
                (SELECT application_id FROM pragma_application_id),
                (SELECT user_version FROM pragma_user_version)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(if exists > 0 {
        FileKind::CairnDb
    } else if objects > 0 || application != 0 || version != 0 {
        FileKind::Foreign
    } else {
        FileKind::Empty
    })
}

/// The error of reading a file to see what it holds: `invalidValue` if it is not SQLite,
/// `databaseLocked` if another connection holds it.
pub(super) fn kind_error(e: rusqlite::Error) -> Error {
    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) {
        return not_cairndb();
    }
    let e = Error::from(e);
    if e.kind() == ErrorKind::DatabaseLocked {
        Error::new(
            ErrorKind::DatabaseLocked,
            "the database is open in another connection",
        )
    } else {
        e
    }
}

/// Whether the database open on `conn` is a CairnDB database, or a new, empty file it may
/// become: refuses with `invalidValue` a file that is not SQLite, and another app's SQLite
/// database (`spec/data-model.md` section 2): adding CairnDB's tables to it would mix the
/// two, and deleting the database would then delete the other app's data too. Returns
/// whether `cairn_meta` is there.
pub(crate) fn check_is_cairndb(conn: &Connection) -> Result<bool> {
    match file_kind(conn).map_err(kind_error)? {
        FileKind::CairnDb => Ok(true),
        FileKind::Foreign => Err(not_cairndb()),
        FileKind::Empty => Ok(false),
    }
}

/// Checks the file at `path` as [`check_is_cairndb`] does, without changing it or adding a
/// file beside it, before a connection that may write opens it: closing that connection
/// would take another app's log into its file. A path with no file passes.
///
/// The file is read as immutable, which reads the main file only, takes no lock and makes
/// no file. CairnDB makes its tables before it turns WAL mode on, so its main file always
/// shows them. A main file that shows nothing while a WAL log with writes lies beside it
/// belongs to another app, whose tables are all in that log.
///
/// A stop can leave the main file part-way through a write that SQLite finishes or undoes
/// when it next opens the file: a checkpoint, which copies pages from the log into it, or one of
/// the commits that create a database, in rollback-journal mode. Read alone, such a main file may
/// not show CairnDB's tables, or not read at all. A journal ([`journal`]) that belongs to the
/// main file tells what SQLite makes of it ([`through_journal`]); with no journal to play
/// back, the log is read ([`read_through_log`]). Any other journal changes no verdict, and a
/// file it would change is refused: a connection that may write would play it back.
pub(crate) fn check_file_is_cairndb(path: &Path, platform: &dyn Platform) -> Result<Checked> {
    let probe = match read_immutable(path)? {
        Probe::Missing => return Ok(Checked::AsItIs),
        Probe::NotSqlite => return Err(not_sqlite()),
        probe => probe,
    };
    let journal = journal(path, platform)?;
    // A log with writes is no SQLite database.
    let log = matches!(read_immutable(&suffixed(path, "-wal"))?, Probe::NotSqlite);
    if let Some(checked) = through_journal(path, platform, &probe, &journal, log)? {
        return Ok(checked);
    }
    let refusal = match probe {
        // An empty main file beside a log with writes is another app's.
        Probe::Kind(FileKind::Empty) if log => return Err(not_sqlite()),
        Probe::Kind(FileKind::Empty) if has_journal(path, platform)? => {
            return Ok(Checked::EmptyWithJournal);
        }
        Probe::Kind(FileKind::CairnDb | FileKind::Empty) => return Ok(Checked::AsItIs),
        Probe::Damaged(e) => e,
        Probe::Kind(FileKind::Foreign) | Probe::Missing | Probe::NotSqlite => not_cairndb(),
    };
    // With no journal to play back, the log decides.
    if !matches!(journal, Journal::None) || !log {
        return Err(refusal);
    }
    match read_through_log(path) {
        Ok(FileKind::CairnDb) => Ok(Checked::AsItIs),
        Ok(_) => Err(not_cairndb()),
        // Another app that holds its database blocks the read of its log: its tables, in the
        // main file, already say it is not CairnDB's.
        Err(e)
            if e.kind() == ErrorKind::DatabaseLocked
                && refusal.kind() == ErrorKind::InvalidValue =>
        {
            Err(refusal)
        }
        Err(e) => Err(e),
    }
}

/// What [`check_file_is_cairndb`] found a file it lets through to be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checked {
    /// A CairnDB database, a new empty file, or no file.
    AsItIs,
    /// The create of a CairnDB database that a stop cut off while it committed: SQLite rolls it
    /// back to an empty file when it opens it.
    CutCreate,
    /// An empty file with a rollback journal beside it (a create's cut before anything that
    /// names its tables reached the file, or another app's), or a file such a journal makes
    /// empty: it cannot be told from another app's file. Opening makes a database in it, as in
    /// any empty file; deleting refuses it before a connection would play back or remove the
    /// journal.
    EmptyWithJournal,
    /// A whole CairnDB database in WAL mode beside a rollback journal that is not its own, such
    /// as that of the file a backup replaced: SQLite would play the journal back into it. Opening
    /// refuses it ([`journal_of_another`]); deleting removes the journal first.
    JournalOfAnother,
}

/// Whether a rollback journal is beside the database file at `path`, whatever it holds: SQLite
/// removes or plays back any journal beside an empty file. `false` where the platform cannot
/// say.
fn has_journal(path: &Path, platform: &dyn Platform) -> Result<bool> {
    match platform.file_exists(&suffixed(path, "-journal")) {
        Err(e) if e.kind() == ErrorKind::NotSupported => Ok(false),
        other => other,
    }
}

/// What the file at `path` is once SQLite has played back `journal`, the journal beside it;
/// `None` if the journal says nothing about it. `probe` is what the main file read alone shows,
/// and `log` whether a log with writes lies beside it.
///
/// Creating a database takes a few commits: SQLite writes an empty page 1 when incremental
/// vacuum is set, then the tables are made, then those of later formats, then WAL mode is turned
/// on. So the first commit's journal cuts the file to nothing, and no table has then reached the
/// file; the second's puts back the empty page 1; a later one's puts back a page 1 that names
/// CairnDB's tables. None has a log beside it.
///
/// A journal says nothing of a file by itself: it may be left from another file, and SQLite
/// plays it back all the same. So the main file's own bytes decide:
///
/// - One that reads whole as CairnDB's in WAL mode takes its writes through its log. Only a
///   change of the mode itself leaves a journal beside it, and playing that back changes nothing
///   else ([`PageOne::only_changes_the_mode_of`]). Any other journal is not its own.
/// - One that reads whole as CairnDB's in another mode is SQLite's to recover, as ever.
/// - One that does not read counts as CairnDB's only if its page 1 shows that both are of one
///   commit ([`PageOne::is_of_the_commit_of`]), and the file itself lists `cairn_meta`. SQLite
///   writes pages in order, so page 1, which holds the start of the list of tables, is there;
///   with small pages its rows may all be in other pages ([`PageOne::lists_cairn_meta_in`]).
fn through_journal(
    path: &Path,
    platform: &dyn Platform,
    probe: &Probe,
    journal: &Journal,
    log: bool,
) -> Result<Option<Checked>> {
    let before = match journal {
        Journal::None | Journal::Unread => return Ok(None),
        Journal::PutsBack(before) => Some(before),
        Journal::NoPages(_) | Journal::Other => None,
    };
    let start = start_of_file(path, platform, 65_536)?;
    let page = page_one(&start);
    match probe {
        Probe::Kind(FileKind::CairnDb) if page.get(18) == Some(&WAL_VERSION) => {
            let own = match journal {
                Journal::PutsBack(before) => before.only_changes_the_mode_of(&start),
                Journal::NoPages(pages) => pages.is_none_or(|n| word(page, 28) == Some(n)),
                _ => false,
            };
            Ok(Some(if own {
                Checked::AsItIs
            } else {
                Checked::JournalOfAnother
            }))
        }
        Probe::Kind(FileKind::CairnDb) => {
            let empties = matches!(journal, Journal::NoPages(Some(0)))
                || before.is_some_and(PageOne::is_empty_database);
            Ok(Some(if empties && !log {
                Checked::CutCreate
            } else {
                Checked::AsItIs
            }))
        }
        Probe::Damaged(_) if !log => {
            let Some(before) = before else {
                return Ok(None);
            };
            if !before.is_of_the_commit_of(page) {
                return Ok(None);
            }
            Ok(if before.is_empty_database() {
                if names_cairn_meta(page) {
                    Some(Checked::CutCreate)
                } else {
                    before
                        .next_was_cut_short(page)
                        .then_some(Checked::EmptyWithJournal)
                }
            } else {
                let both = names_cairn_meta(page) && names_cairn_meta(&before.page);
                // The check after opening reads the file whole.
                (both || before.lists_cairn_meta_in(&start_of_file(path, platform, MAX_READ)?))
                    .then_some(Checked::AsItIs)
            })
        }
        // SQLite removes the journal beside a file of no bytes. Any other file it puts back as
        // it was, which may be another app's with its tables. A journal that puts nothing
        // back, as a create's may while the file is still empty, changes nothing.
        Probe::Kind(FileKind::Empty) if !page.is_empty() => match (journal, before) {
            (Journal::NoPages(_), _) => Ok(None),
            (_, Some(before)) if before.is_empty_database() => {
                // SQLite was putting the empty page 1 back when it was stopped too.
                let ours = before.is_of_the_commit_of(page) && names_cairn_meta(page);
                Ok((ours && !log).then_some(Checked::CutCreate))
            }
            _ => Err(not_cairndb()),
        },
        _ => Ok(None),
    }
}

/// The first `limit` bytes of the file at `path`, or as many as are there; none if the platform
/// cannot read it. Page 1, and the other pages of its sector, are in the first 65,536.
fn start_of_file(path: &Path, platform: &dyn Platform, limit: usize) -> Result<Vec<u8>> {
    match platform.read_file(path, limit) {
        Err(e) if e.kind() == ErrorKind::NotSupported => Ok(Vec::new()),
        other => Ok(other?.unwrap_or_default()),
    }
}

/// Page 1 of a file that starts with `start`, or as much of it as is there.
fn page_one(start: &[u8]) -> &[u8] {
    // The page size is at byte 16; 1 means 65,536.
    let page_size = match start.get(16..18) {
        Some(&[0, 1]) => 65_536,
        Some(&[high, low]) => usize::from(u16::from_be_bytes([high, low])),
        _ => 0,
    };
    &start[..start.len().min(page_size)]
}

/// The version at bytes 18 and 19 of a file in WAL mode.
const WAL_VERSION: u8 = 2;

/// Whether `page`, a file's page 1, lists the table `cairn_meta`, as the page 1 a CairnDB create
/// writes does: as a leaf of the list of tables (pages of 8,192 bytes or more), or, when the
/// list takes more pages, in the bytes page 1 held before it split, which SQLite leaves in
/// place unless `secure_delete` is on (CairnDB never turns it on for a database file). A row of
/// the list holds the type, the name, the table's name, the number of its first page (1 to 4
/// bytes) and the statement, one right after the other.
fn names_cairn_meta(page: &[u8]) -> bool {
    const ROW: &[u8] = b"tablecairn_metacairn_meta";
    const STATEMENT: &[u8] = b"CREATE TABLE cairn_meta (";
    page.windows(ROW.len())
        .enumerate()
        .filter(|(_, bytes)| *bytes == ROW)
        .any(|(at, _)| {
            let rest = &page[at + ROW.len()..];
            (1..=4).any(|n| {
                rest.get(n..)
                    .is_some_and(|rest| rest.starts_with(STATEMENT))
            })
        })
}

/// Whether a row of the list of tables in `page`, whose end is still blank, names something that
/// is not CairnDB's: a row's type is followed by a name that does not start with `cairn_`, or
/// with SQLite's own name for an index of such a table. The last name may be cut short.
fn names_another(page: &[u8]) -> bool {
    [&b"table"[..], b"index", b"view", b"trigger"]
        .iter()
        .any(|kind| {
            page.windows(kind.len())
                .enumerate()
                // Not the `index` in `sqlite_autoindex_`, part of a name.
                .filter(|(at, bytes)| bytes == kind && !page[..*at].ends_with(b"sqlite_auto"))
                .any(|(at, _)| {
                    let name = &page[at + kind.len()..];
                    let is = |start: &[u8]| {
                        let same = start.iter().zip(name).take_while(|(a, b)| a == b).count();
                        same == start.len() || name[same..].iter().all(|&b| b == 0)
                    };
                    !is(b"cairn_") && !is(b"sqlite_autoindex_cairn_")
                })
        })
}

/// What the file at `path`, whose main file read alone shows another app's tables or does not
/// read, holds once its log is read, the way SQLite reads it when it opens the file. The caller
/// has found no journal SQLite would play back, which this connection would otherwise play
/// back into the file. The connection writes nothing and adds no file: exclusive locking mode
/// keeps the log's index in memory instead of a shared-memory file; `query_only`; and closing
/// it does not copy the log into the file.
fn read_through_log(path: &Path) -> Result<FileKind> {
    let conn = open_file(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(open_error)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    set_exclusive(&conn)?;
    conn.execute_batch("PRAGMA query_only = ON")?;
    let kind = file_kind(&conn).map_err(kind_error)?;
    conn.close().map_err(|(_, e)| Error::from(e))?;
    Ok(kind)
}

/// The first bytes of a rollback journal that SQLite plays back.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// The rollback journal beside a database file, as SQLite reads it when it opens the file.
enum Journal {
    /// None, or one SQLite does not play back: empty, or with its first byte zero (the
    /// journal of a finished transaction, kept in exclusive locking mode).
    None,
    /// The journal of a transaction on a file that held pages, page 1 among those it puts back.
    PutsBack(PageOne),
    /// A journal that puts no page back: SQLite at most cuts the file to the number of pages
    /// given, if there is one. That of a transaction that began on an empty file cuts it to
    /// nothing. A stop also leaves one before the first write to the file, where SQLite does not
    /// wait for the device (`synchronous` off, or `SAFE_APPEND`); elsewhere it keeps the first
    /// bytes zero until the journal is on the disk ([`Journal::None`]).
    NoPages(Option<u32>),
    /// Any other that SQLite may play back: one that does not put page 1 back or names a
    /// super-journal, one SQLite may read otherwise, or one longer than [`MAX_READ`].
    Other,
    /// One there, or perhaps there, that the platform cannot read.
    Unread,
}

/// Page 1 of a database file as a rollback journal puts it back.
struct PageOne {
    page: Vec<u8>,
    /// How many pages the file then has.
    pages: u32,
    /// The other pages the journal puts back, by number.
    others: Vec<(u32, Vec<u8>)>,
}

impl PageOne {
    /// Whether the file put back is a SQLite database of one page that holds nothing: no table,
    /// application id or user version ([`FileKind::Empty`]).
    fn is_empty_database(&self) -> bool {
        self.pages == 1
            && self.page.starts_with(b"SQLite format 3\0")
            // The user version and the application id.
            && self.page[60..64] == [0; 4]
            && self.page[68..72] == [0; 4]
            // The list of tables: a leaf with no cell.
            && self.page[100] == 0x0d
            && self.page[103..105] == [0; 2]
    }

    /// The change counter (byte 24), which SQLite raises by one each time it writes page 1.
    fn counter(&self) -> Option<u32> {
        word(&self.page, 24)
    }

    /// Whether `page`, the main file's page 1, may be of the commit whose journal puts this page
    /// back: its change counter is the next, as the commit writes it, or the same, before the
    /// commit wrote it or once SQLite has put it back. The count of pages this page holds (byte
    /// 28) is the one the journal cuts the file to.
    fn is_of_the_commit_of(&self, page: &[u8]) -> bool {
        let next = self.counter().map(|counter| counter.wrapping_add(1));
        let counter = word(page, 24);
        page.len() == self.page.len()
            && word(&self.page, 28) == Some(self.pages)
            && (counter == self.counter() || counter == next)
    }

    /// Whether the list of tables that this page 1 begins has its first rows in another page, with
    /// `cairn_meta` among them once the journal is played back, and the file that starts with
    /// `file` holds rows of CairnDB's tables in that same page now: the commit cut off may have
    /// moved the row of `cairn_meta` itself to a page not written yet.
    fn lists_cairn_meta_in(&self, file: &[u8]) -> bool {
        let size = self.page.len();
        let (mut page, mut header) = (&self.page[..], 100);
        // SQLite's trees are at most 20 pages deep.
        for _ in 0..20 {
            // A page of page numbers: the first is at the start of its first cell.
            let cell = match page.get(header..header + 14) {
                Some(&[0x05, .., high, low]) => usize::from(u16::from_be_bytes([high, low])),
                _ => return false,
            };
            let Some(number) = word(page, cell).filter(|&n| n > 0) else {
                return false;
            };
            let held = usize::try_from(number - 1)
                .ok()
                .and_then(|n| n.checked_mul(size))
                .and_then(|at| file.get(at..at.checked_add(size)?));
            let Some(held) = held else { return false };
            let put_back = self.others.iter().find(|(n, _)| *n == number);
            page = put_back.map_or(held, |(_, page)| page);
            header = 0;
            if page[0] == 0x0d {
                const ROW: &[u8] = b"tablecairn_";
                return names_cairn_meta(page) && held.windows(ROW.len()).any(|w| w == ROW);
            }
        }
        false
    }

    /// Whether playing the journal back into the file that starts with `start` changes nothing but
    /// what a change of the journal mode writes to page 1: the mode (bytes 18 and 19), the change
    /// counter (24), and the counter and SQLite version of the last write (92 and 96). On a device
    /// whose sectors are larger than a page, SQLite also puts back the other pages of page 1's
    /// sector, unchanged.
    fn only_changes_the_mode_of(&self, start: &[u8]) -> bool {
        let page = page_one(start);
        let size = self.page.len();
        let same_page = |number: u32, other: &[u8]| {
            let at = usize::try_from(number - 1)
                .ok()
                .and_then(|n| n.checked_mul(size));
            at.and_then(|at| start.get(at..at.checked_add(size)?)) == Some(other)
        };
        page.len() == size
            && word(page, 28) == Some(self.pages)
            && (0..size)
                .all(|at| page[at] == self.page[at] || matches!(at, 18..=19 | 24..=27 | 92..=99))
            && self.others.iter().all(|(n, other)| same_page(*n, other))
    }

    /// Whether `page` is the page 1 the journal's own transaction wrote over this empty one, cut
    /// off part-way before it named another app's table: its change counter is the next, and its
    /// last sector is still blank. SQLite fills a page from its end, so a page 1 written whole
    /// that lists a table has bytes there.
    fn next_was_cut_short(&self, page: &[u8]) -> bool {
        const SECTOR: usize = 512;
        page.len() == self.page.len()
            && page.len() > SECTOR
            // No bytes are reserved at the page's end, which would be blank too.
            && page[20] == 0
            && word(page, 24) == self.counter().map(|counter| counter.wrapping_add(1))
            && page[page.len() - SECTOR..].iter().all(|&b| b == 0)
            && !names_another(page)
    }
}

/// The big-endian number of 4 bytes at `at`, if it is there.
fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    bytes.try_into().ok().map(u32::from_be_bytes)
}

/// The most bytes a journal's header sector has (SQLite's largest sector size).
const MAX_SECTOR: u32 = 65_536;

/// The longest journal that is read, and the most of a file it lies beside: a create's put back a
/// few pages, of 65,536 bytes at most.
const MAX_READ: usize = 1 << 20;

/// Reads the rollback journal beside the database file at `path`. A header is one that SQLite
/// reads: the journal's magic, and sector and page sizes it accepts (bytes 20 and 24; a sector of
/// at least 512 bytes, the least SQLite reads a journal header from), in a whole sector. What the
/// journal then puts back, [`played_back`] tells.
fn journal(path: &Path, platform: &dyn Platform) -> Result<Journal> {
    let file = suffixed(path, "-journal");
    let bytes = match platform.read_file(&file, MAX_READ + 1) {
        // A platform that reads no file may still say whether one is there.
        Err(e) if e.kind() == ErrorKind::NotSupported => {
            return Ok(match platform.file_exists(&file) {
                Ok(false) => Journal::None,
                Ok(true) => Journal::Unread,
                Err(e) if e.kind() == ErrorKind::NotSupported => Journal::Unread,
                Err(e) => return Err(e),
            });
        }
        other => other?,
    };
    let Some(bytes) = bytes else {
        return Ok(Journal::None);
    };
    if bytes.first().copied().unwrap_or(0) == 0 {
        return Ok(Journal::None);
    }
    // SQLite reads a header only from a whole sector, and nothing without its magic.
    if bytes.len() < 512 || !bytes.starts_with(&JOURNAL_MAGIC) {
        return Ok(Journal::NoPages(None));
    }
    if bytes.len() > MAX_READ {
        return Ok(Journal::Other);
    }
    let (Some(records), Some(pages), Some(sector), Some(page_size)) = (
        word(&bytes, 8),
        word(&bytes, 16),
        word(&bytes, 20),
        word(&bytes, 24),
    ) else {
        return Ok(Journal::Other);
    };
    let valid = sector.is_power_of_two()
        && (512..=MAX_SECTOR).contains(&sector)
        && page_size.is_power_of_two()
        && (512..=65_536).contains(&page_size);
    let (Ok(sector), Ok(page_size)) = (usize::try_from(sector), usize::try_from(page_size)) else {
        return Ok(Journal::Other);
    };
    if !valid {
        return Ok(Journal::Other);
    }
    if bytes.len() < sector {
        return Ok(Journal::NoPages(Some(pages)));
    }
    Ok(played_back(&bytes, records, pages, sector, page_size))
}

/// What SQLite does with the journal `bytes`, whose valid header counts `records` page records of
/// a file of `pages` pages. Each is a page number, the page, and a checksum: the header's number
/// at byte 12 and every 200th byte of the page added up.
///
/// It is told only for the plain journal of one commit cut off. If the header counts the records,
/// every one is there and holds, for a page the file had. If it does not (`0xffffffff`), SQLite
/// takes the records there are, up to one that does not hold, such as what an older, longer
/// transaction left; it passes over one past the file's end. Page 1 comes once.
///
/// Anything else is [`Journal::Other`]: also a journal that goes on at a further header in the next
/// sector, and one that ends as one that names a super-journal does, since whether that file is
/// there decides whether SQLite plays the journal back.
fn played_back(bytes: &[u8], records: u32, pages: u32, sector: usize, page_size: usize) -> Journal {
    if bytes.ends_with(&JOURNAL_MAGIC) {
        return Journal::Other;
    }
    let counted = records != u32::MAX;
    let start = word(bytes, 12).unwrap_or(0);
    let length = page_size + 8;
    let there = (bytes.len() - sector) / length;
    let count = match usize::try_from(records) {
        _ if !counted => there,
        Ok(count) if count <= there => count,
        _ => return Journal::Other,
    };
    let end = sector + count * length;
    if bytes
        .get(end.next_multiple_of(sector)..)
        .is_some_and(|rest| rest.starts_with(&JOURNAL_MAGIC))
    {
        return Journal::Other;
    }
    // SQLite never uses the page that holds this byte, and its number ends a journal's records.
    let unused = 0x4000_0000 / page_size + 1;
    let mut page_one = None;
    let mut others = Vec::new();
    for record in bytes[sector..end].chunks_exact(length) {
        let number = word(record, 0).unwrap_or(0);
        let page = &record[4..4 + page_size];
        let sum = (1..page_size.div_ceil(200))
            .map(|n| u32::from(page[page_size - 200 * n]))
            .fold(start, u32::wrapping_add);
        let past = number > pages;
        let ends = number == 0 || usize::try_from(number) == Ok(unused);
        if counted && (past || ends) || number == 1 && !past && page_one.is_some() {
            return Journal::Other;
        }
        if past && !ends {
            continue;
        }
        if ends || word(record, 4 + page_size) != Some(sum) {
            if counted {
                return Journal::Other;
            }
            break;
        }
        if number == 1 {
            page_one = Some(page.to_vec());
        } else {
            others.push((number, page.to_vec()));
        }
    }
    match page_one {
        Some(page) => Journal::PutsBack(PageOne {
            page,
            pages,
            others,
        }),
        None if others.is_empty() => Journal::NoPages(Some(pages)),
        None => Journal::Other,
    }
}

/// What reading a file as immutable found.
pub(super) enum Probe {
    /// No file.
    Missing,
    /// A file that is not a SQLite database.
    NotSqlite,
    /// A SQLite database whose pages do not read whole (SQLite's "malformed"), with the error.
    Damaged(Error),
    /// A SQLite database.
    Kind(FileKind),
}

/// Reads the file at `path` as immutable: the file only, with no lock and no file made
/// beside it. A path that is not UTF-8 cannot be written as a URI, so it is read read-only
/// instead, which in WAL mode may make the shared-memory file beside it.
pub(super) fn read_immutable(path: &Path) -> Result<Probe> {
    let opened = match open_immutable(path) {
        Some(opened) => opened,
        None => open_read_only(path),
    };
    let conn = match opened {
        Ok(conn) => conn,
        Err(e) if cannot_open(&e) => return missing(path),
        Err(e) => return Err(open_error(e)),
    };
    let probe = match file_kind(&conn) {
        Ok(kind) => Probe::Kind(kind),
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
            Probe::NotSqlite
        }
        Err(e) if not_read(&e) => return Err(cannot_be_opened(&e)),
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt) => {
            Probe::Damaged(kind_error(e))
        }
        Err(e) => return Err(kind_error(e)),
    };
    conn.close().map_err(|(_, e)| Error::from(e))?;
    Ok(probe)
}

/// Whether SQLite opened a file but could not read it, as with a folder on some systems,
/// which it reads at once or at the first query.
pub(super) fn not_read(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.extended_code == rusqlite::ffi::SQLITE_IOERR_READ
                || f.extended_code == rusqlite::ffi::SQLITE_IOERR_SHORT_READ
    )
}

/// The error for a failed open of a file being checked.
pub(super) fn open_error(e: rusqlite::Error) -> Error {
    if not_read(&e) {
        cannot_be_opened(&e)
    } else {
        e.into()
    }
}

/// Whether SQLite could not open a file, as it says for one that does not exist.
pub(super) fn cannot_open(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
}

/// What to make of a file the immutable read could not open. It is missing only if a plain
/// open of the same path fails too; a file there that the URI did not reach (a path the URI
/// changed, or one a file system reads otherwise) cannot be checked, and is refused.
///
/// Opening without a query changes nothing: SQLite reads only the file's header, and takes
/// no lock and makes no file beside it until it is queried (though a file system may open it
/// for writing). A file that neither open reaches may also be one this device may not read
/// and write: deleting asks the platform whether anything is there (`delete.rs`).
pub(super) fn missing(path: &Path) -> Result<Probe> {
    match open_read_only(path) {
        Ok(conn) => {
            drop(conn);
            Err(Error::new(
                ErrorKind::InvalidValue,
                "the file could not be checked to be a CairnDB database, and was left as it \
                 is; give a path without unusual characters",
            ))
        }
        Err(e) if cannot_open(&e) => Ok(Probe::Missing),
        Err(e) => Err(open_error(e)),
    }
}

pub(super) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    open_file(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// The error for something at a database's path that SQLite cannot open or read: a file this
/// device may not read and write, or a folder. Opening and deleting leave it as it is.
pub(crate) fn cannot_be_opened(cause: &dyn std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!(
            "a file of the database could not be opened ({cause}), and was left as it is; check \
             that it is a file this device may read and write"
        ),
    )
}

/// The error for a whole CairnDB database beside a rollback journal that is not its own.
pub(crate) fn journal_of_another() -> Error {
    Error::new(
        ErrorKind::Storage,
        "the database is whole, but the file beside it with `-journal` added to its name holds \
         pages that do not match it, and opening would write them into it; the journal may be of \
         another database, such as one that a backup replaced. Nothing was changed. Keep both \
         files, and copy them somewhere safe before you try anything",
    )
}

/// The error for a file that is not SQLite to the core: another app's file, or an encrypted
/// database, whose pages open only with its key file and its key (`spec/encryption.md` section
/// 5.7). Opening and deleting leave it as they find it.
pub(crate) fn not_sqlite() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "the file is not a CairnDB database, and was left as it is; it may be an encrypted \
         database, which opens only with its encryption options and its key file (one whose key \
         file is lost cannot be opened)",
    )
}

/// The error for a file that is not a CairnDB database, which opening and deleting leave as
/// they find it.
pub(crate) fn not_cairndb() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "the file is not a CairnDB database, and was left as it is; give the path of a CairnDB \
         database, or of a file that does not exist yet",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A journal with a header sector of 512 bytes and these pages of 1,024, each a number and
    /// the byte that fills it.
    fn journal_of(pages: &[(u32, u8)]) -> Vec<u8> {
        let start = 0xffff_fff0_u32;
        let mut bytes = JOURNAL_MAGIC.to_vec();
        let count = u32::try_from(pages.len()).unwrap();
        for word in [count, start, 3, 512, 1024] {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        bytes.resize(512, 0);
        for &(number, fill) in pages {
            bytes.extend_from_slice(&number.to_be_bytes());
            bytes.extend_from_slice(&[fill; 1024]);
            // Bytes 824, 624, 424, 224 and 24 of the page.
            let sum = start.wrapping_add(5 * u32::from(fill));
            bytes.extend_from_slice(&sum.to_be_bytes());
        }
        bytes
    }

    /// Page 1 is taken only from the plain journal of one commit. Where SQLite would stop early
    /// or go on past the records counted, nothing is.
    #[test]
    fn page_one_is_taken_only_from_a_journal_sqlite_plays_back_plainly() {
        let page = |bytes: &[u8], records| match played_back(bytes, records, 3, 512, 1024) {
            Journal::PutsBack(before) => Some(before.page),
            _ => None,
        };
        let nothing = |bytes: &[u8], records| {
            matches!(
                played_back(bytes, records, 3, 512, 1024),
                Journal::NoPages(Some(3))
            )
        };
        let journal = journal_of(&[(2, 7), (1, 9)]);
        assert_eq!(page(&journal, 2), Some(vec![9; 1024]));
        assert_eq!(page(&journal, u32::MAX), Some(vec![9; 1024]));
        assert_eq!(page(&journal, 1), None, "the record is not counted");
        assert_eq!(page(&journal, 3), None, "a record is missing");
        assert_eq!(page(&journal[..journal.len() - 1], 2), None, "cut short");
        for (pages, why) in [
            (&[(2, 7)][..], "no page 1"),
            (&[(1, 9), (1, 8)], "a later record of page 1 wins"),
            (&[(1, 9), (0, 8)], "page 0"),
            (&[(1, 9), (4, 8)], "a page past the file's end"),
            (&[(1, 9), (0x10_0001, 8)], "the page SQLite never uses"),
        ] {
            let count = u32::try_from(pages.len()).unwrap();
            assert_eq!(page(&journal_of(pages), count), None, "{why}");
        }
        for record in 0..2 {
            let mut damaged = journal.clone();
            damaged[512 + 1032 * record + 4 + 824] ^= 1;
            assert_eq!(page(&damaged, 2), None, "record {record} does not hold");
            // Not counted, it ends the records.
            assert_eq!(page(&damaged, u32::MAX), None);
            assert_eq!(nothing(&damaged, u32::MAX), record == 0);
        }
        assert!(nothing(&journal[..512 + 1031], u32::MAX) && nothing(&journal, 0));
        let mut rest = journal_of(&[(1, 9), (2, 7), (4, 7), (1, 8)]);
        rest[512 + 1032 + 4 + 824] ^= 1;
        assert_eq!(page(&rest, u32::MAX), Some(vec![9; 1024]), "an older rest");
        let mut named = journal.clone();
        named.extend_from_slice(&JOURNAL_MAGIC);
        assert_eq!(page(&named, 2), None, "a super-journal is named");
        // What an older, longer transaction left after the records is not read, but for a
        // header at the next sector.
        let mut longer = journal;
        longer.resize(3072, 5);
        assert_eq!(page(&longer, 2), Some(vec![9; 1024]));
        let mut next = longer;
        next.extend_from_slice(&journal_of(&[(1, 8)]));
        assert_eq!(page(&next, 2), None, "a further header");
    }

    /// A journal of a change of the mode puts back what the file holds, but for the bytes that
    /// change writes; with larger sectors, more pages than page 1.
    #[test]
    fn only_a_change_of_the_mode_leaves_every_other_byte() {
        let mut file: Vec<u8> = (0..3 * 1024_u32).map(|n| n.to_le_bytes()[0]).collect();
        file[16..18].copy_from_slice(&1024_u16.to_be_bytes());
        file[28..32].copy_from_slice(&3_u32.to_be_bytes());
        let before = |change: &dyn Fn(&mut PageOne)| {
            let mut before = PageOne {
                page: file[..1024].to_vec(),
                pages: 3,
                others: vec![(2, file[1024..2048].to_vec())],
            };
            change(&mut before);
            before.only_changes_the_mode_of(&file)
        };
        assert!(before(&|_| {}));
        for at in 0..1024 {
            let written = [18, 19, 24, 25, 26, 27].contains(&at) || (92..100).contains(&at);
            assert_eq!(before(&|b| b.page[at] ^= 1), written, "byte {at}");
        }
        assert!(!before(&|b| b.others[0].1[500] ^= 1), "another page");
        assert!(!before(&|b| b.others[0].0 = 4), "a page past the end");
        assert!(!before(&|b| b.pages = 2), "fewer pages");
    }

    /// The exact row of `cairn_meta` counts, not its name in another app's table, column or view.
    #[test]
    fn only_the_row_of_cairn_meta_names_it() {
        let row = b"\x07tablecairn_metacairn_meta\x03CREATE TABLE cairn_meta (name";
        assert!(names_cairn_meta(row));
        for other in [
            &b"tablecairn_metadatacairn_metadata\x03CREATE TABLE cairn_metadata (x)"[..],
            b"tablenotesnotes\x03CREATE TABLE notes (cairn_meta TEXT)",
            b"viewcairn_metacairn_meta\x00CREATE VIEW cairn_meta AS SELECT 1",
        ] {
            assert!(!names_cairn_meta(other));
        }
        let blank = |text: &[u8]| [text, &[0; 512]].concat();
        for ours in [
            &b""[..],
            row,
            b"indexsqlite_autoindex_cairn_rules_1cairn_rules\x05",
            b"tablecai",
            b"indexsqlite_auto",
        ] {
            assert!(!names_another(&blank(ours)));
        }
        for other in [
            &b"tablenotesnotes\x03CREATE TABLE notes (cairn_meta TEXT)"[..],
            b"tablecairn_metacairn_meta\x03CREATE TABLE cairn_meta (x)\x07indexby_namenotes",
            b"tableno",
        ] {
            assert!(names_another(&blank(other)));
        }
    }
}
