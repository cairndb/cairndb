//! Every state a kill can leave a new database's files in, made exactly instead of by random
//! kills: a SQLite file system that passes everything on to the system's own records the files
//! before and after each change SQLite makes to them, from the first open to a few committed
//! writes. A kill keeps each finished write, and may keep the start of the one it cut off. Each
//! state must open, whole, with every write reported committed by then (`spec/data-model.md`
//! section 2).
//!
//! `CAIRNDB_EVERY_CUT=1` makes many more states: other sector sizes and page sizes, and writes
//! cut off part-way.

#![allow(
    unsafe_code,
    reason = "a SQLite file system is called through C function pointers"
)]

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use cairndb::encryption::{Encryption, Key, Unlock};
use cairndb::serde_json::json;
use cairndb::{Database, ErrorKind, Location, OpenOptions, Schema, SystemPlatform, Value};
use rusqlite::ffi;

/// The files of a folder and the folders in it, by path relative to it.
type Files = BTreeMap<String, Vec<u8>>;

/// The files as a kill leaves them, and how.
struct State {
    after: String,
    files: Files,
    /// How many writes the app was told are committed.
    committed: usize,
}

/// The writes that are also cut off part-way, at every multiple of a number of bytes.
#[derive(Clone, Copy)]
enum Parts {
    None,
    /// Those of the database file's page 1, by which a cut create is told from another file.
    PageOne(usize),
    Every(usize),
}

/// What is recorded, while a recording runs.
struct Recording {
    folder: PathBuf,
    /// The sector size and device characteristics SQLite is told, or the system's own.
    device: Option<(c_int, c_int)>,
    /// Which writes are also cut off part-way.
    parts: Parts,
    committed: usize,
    states: Vec<State>,
}

static RECORDING: Mutex<Option<Recording>> = Mutex::new(None);

fn recording() -> MutexGuard<'static, Option<Recording>> {
    RECORDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_folder(folder: &Path, under: &str, files: &mut Files) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = format!("{under}{}", entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            read_folder(&entry.path(), &format!("{name}/"), files);
        } else if !name.ends_with("lock") {
            files.insert(name, std::fs::read(entry.path()).unwrap());
        }
    }
}

fn files_in(folder: &Path) -> Files {
    let mut files = Files::new();
    read_folder(folder, "", &mut files);
    files
}

fn write_folder(folder: &Path, files: &Files) {
    let _ = std::fs::remove_dir_all(folder);
    std::fs::create_dir_all(folder).unwrap();
    for (name, bytes) in files {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

impl Recording {
    fn add(&mut self, after: String, files: Files) {
        if self
            .states
            .last()
            .is_none_or(|s| s.files != files || s.committed != self.committed)
        {
            let committed = self.committed;
            self.states.push(State {
                after,
                files,
                committed,
            });
        } else if let Some(last) = self.states.last_mut()
            && last.after.contains(" bytes of ")
        {
            // The rest of the write changed nothing: this is the state of the whole write.
            last.after = after;
        }
    }
}

/// Runs `change`, a change SQLite makes to the file `name`, and records the files before and
/// after it, and for a write (its bytes and offset) with only its start.
fn change(
    name: &str,
    what: &str,
    write: Option<(&[u8], usize)>,
    change: impl FnOnce() -> c_int,
) -> c_int {
    let mut recording = recording();
    let Some(recording) = recording
        .as_mut()
        .filter(|r| Path::new(name).starts_with(&r.folder) && !name.ends_with("-lock"))
    else {
        return change();
    };
    let before = files_in(&recording.folder);
    recording.add(format!("before {what}"), before.clone());
    let code = change();
    let file = Path::new(name)
        .strip_prefix(&recording.folder)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let part = match (recording.parts, write) {
        (Parts::PageOne(part), Some((_, 0))) if file == "db.sqlite" => Some(part),
        (Parts::Every(part), _) => Some(part),
        _ => None,
    };
    if let (Some((bytes, offset)), Some(part)) = (write, part) {
        for length in (part..bytes.len()).step_by(part) {
            let mut files = before.clone();
            let held = files.entry(file.clone()).or_default();
            held.resize(held.len().max(offset + length), 0);
            held[offset..offset + length].copy_from_slice(&bytes[..length]);
            recording.add(format!("{length} bytes of {what}"), files);
        }
    }
    let after = files_in(&recording.folder);
    recording.add(what.to_owned(), after);
    code
}

// --- The file system ------------------------------------------------------------------------

/// An open file: SQLite's part, the file's name, and right after it the system's own file.
#[repr(C)]
struct File {
    base: ffi::sqlite3_file,
    name: *const c_char,
}

struct System(*mut ffi::sqlite3_vfs);
// SAFETY: a registered VFS is a table that SQLite shares between threads.
unsafe impl Send for System {}
// SAFETY: as above.
unsafe impl Sync for System {}

fn system() -> *mut ffi::sqlite3_vfs {
    static SYSTEM: OnceLock<System> = OnceLock::new();
    // SAFETY: finds the default VFS, which is the system's: it is first asked for before the
    // recording one is made the default.
    SYSTEM
        .get_or_init(|| System(unsafe { ffi::sqlite3_vfs_find(std::ptr::null()) }))
        .0
}

/// The system's file behind `file`, and its methods.
unsafe fn inner(
    file: *mut ffi::sqlite3_file,
) -> (*mut ffi::sqlite3_file, &'static ffi::sqlite3_io_methods) {
    // SAFETY: `szOsFile` gives room for the system's file after ours, and `x_open` opened it.
    unsafe {
        let inner = file.cast::<File>().add(1).cast::<ffi::sqlite3_file>();
        (inner, &*(*inner).pMethods)
    }
}

unsafe fn name_of(file: *mut ffi::sqlite3_file) -> String {
    // SAFETY: SQLite keeps the name it opened a file with until it closes it.
    unsafe {
        let name = (*file.cast::<File>()).name;
        if name.is_null() {
            String::new()
        } else {
            CStr::from_ptr(name).to_string_lossy().into_owned()
        }
    }
}

fn last_part(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

macro_rules! pass_on {
    ($name:ident, $method:ident $(, $arg:ident: $type:ty)*) => {
        unsafe extern "C" fn $name(file: *mut ffi::sqlite3_file $(, $arg: $type)*) -> c_int {
            // SAFETY: SQLite's own arguments, for the file `x_open` opened.
            unsafe {
                let (inner, methods) = inner(file);
                methods.$method.unwrap()(inner $(, $arg)*)
            }
        }
    };
}
pass_on!(x_read, xRead, to: *mut c_void, length: c_int, offset: ffi::sqlite3_int64);
pass_on!(x_sync, xSync, flags: c_int);
pass_on!(x_file_size, xFileSize, size: *mut ffi::sqlite3_int64);
pass_on!(x_lock, xLock, level: c_int);
pass_on!(x_unlock, xUnlock, level: c_int);
pass_on!(x_check_reserved_lock, xCheckReservedLock, held: *mut c_int);
pass_on!(x_file_control, xFileControl, operation: c_int, argument: *mut c_void);

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: as in `pass_on`.
    unsafe {
        let (inner, methods) = inner(file);
        methods.xClose.unwrap()(inner)
    }
}

unsafe extern "C" fn x_write(
    file: *mut ffi::sqlite3_file,
    bytes: *const c_void,
    length: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: SQLite gives `length` bytes; the rest as in `pass_on`.
    unsafe {
        let name = name_of(file);
        let (inner, methods) = inner(file);
        let written =
            std::slice::from_raw_parts(bytes.cast::<u8>(), usize::try_from(length).unwrap());
        change(
            &name,
            &format!("write {} {length} at {offset}", last_part(&name)),
            Some((written, usize::try_from(offset).unwrap())),
            || methods.xWrite.unwrap()(inner, bytes, length, offset),
        )
    }
}

unsafe extern "C" fn x_truncate(file: *mut ffi::sqlite3_file, size: ffi::sqlite3_int64) -> c_int {
    // SAFETY: as in `pass_on`.
    unsafe {
        let name = name_of(file);
        let (inner, methods) = inner(file);
        change(
            &name,
            &format!("cut {} to {size}", last_part(&name)),
            None,
            || methods.xTruncate.unwrap()(inner, size),
        )
    }
}

unsafe extern "C" fn x_sector_size(file: *mut ffi::sqlite3_file) -> c_int {
    if let Some((sector, _)) = recording().as_ref().and_then(|r| r.device) {
        return sector;
    }
    // SAFETY: as in `pass_on`.
    unsafe {
        let (inner, methods) = inner(file);
        methods.xSectorSize.unwrap()(inner)
    }
}

unsafe extern "C" fn x_device_characteristics(file: *mut ffi::sqlite3_file) -> c_int {
    if let Some((_, characteristics)) = recording().as_ref().and_then(|r| r.device) {
        return characteristics;
    }
    // SAFETY: as in `pass_on`.
    unsafe {
        let (inner, methods) = inner(file);
        methods.xDeviceCharacteristics.unwrap()(inner)
    }
}

/// Version 1: no shared memory, which a database in exclusive locking mode does not use.
static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(x_close),
    xRead: Some(x_read),
    xWrite: Some(x_write),
    xTruncate: Some(x_truncate),
    xSync: Some(x_sync),
    xFileSize: Some(x_file_size),
    xLock: Some(x_lock),
    xUnlock: Some(x_unlock),
    xCheckReservedLock: Some(x_check_reserved_lock),
    xFileControl: Some(x_file_control),
    xSectorSize: Some(x_sector_size),
    xDeviceCharacteristics: Some(x_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

unsafe extern "C" fn x_open(
    _: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: SQLite gives room for `szOsFile` bytes, and a name that lives while it is open.
    unsafe {
        (*file).pMethods = std::ptr::null();
        (*file.cast::<File>()).name = name;
        let inner = file.cast::<File>().add(1).cast::<ffi::sqlite3_file>();
        (*inner).pMethods = std::ptr::null();
        let text = name_of(file);
        let code = change(&text, &format!("open {}", last_part(&text)), None, || {
            (*system()).xOpen.unwrap()(system(), name, inner, flags, out_flags)
        });
        if !(*inner).pMethods.is_null() {
            (*file).pMethods = &raw const METHODS;
        }
        code
    }
}

unsafe extern "C" fn x_delete(_: *mut ffi::sqlite3_vfs, name: *const c_char, sync: c_int) -> c_int {
    // SAFETY: SQLite's own arguments.
    unsafe {
        let text = CStr::from_ptr(name).to_string_lossy().into_owned();
        change(&text, &format!("delete {}", last_part(&text)), None, || {
            (*system()).xDelete.unwrap()(system(), name, sync)
        })
    }
}

/// Records what `run` makes SQLite change in `folder`. `run` is given a call for each write
/// the app was told is committed.
fn record(
    folder: &Path,
    device: Option<(c_int, c_int)>,
    parts: Parts,
    run: impl FnOnce(&dyn Fn()),
) -> Vec<State> {
    static RECORDER: OnceLock<System> = OnceLock::new();
    let recorder = RECORDER.get_or_init(|| {
        // SAFETY: the system's VFS is never unregistered. Its functions but for opening and
        // deleting are used as they are: they use only the parts of it copied here.
        unsafe {
            let mut vfs = *system();
            vfs.zName = c"cairndb-test-recorder".as_ptr();
            vfs.pNext = std::ptr::null_mut();
            vfs.szOsFile += c_int::try_from(size_of::<File>()).unwrap();
            vfs.xOpen = Some(x_open);
            vfs.xDelete = Some(x_delete);
            System(Box::leak(Box::new(vfs)))
        }
    });
    *recording() = Some(Recording {
        folder: folder.to_owned(),
        device,
        parts,
        committed: 0,
        states: Vec::new(),
    });
    // SAFETY: both tables live for the rest of the process.
    unsafe { assert_eq!(ffi::sqlite3_vfs_register(recorder.0, 1), ffi::SQLITE_OK) };
    run(&|| recording().as_mut().unwrap().committed += 1);
    // SAFETY: as above.
    unsafe { assert_eq!(ffi::sqlite3_vfs_register(system(), 1), ffi::SQLITE_OK) };
    let mut done = recording().take().unwrap();
    // What the app was told after the last change.
    done.add("the end".to_owned(), files_in(folder));
    done.states
}

// --- The databases --------------------------------------------------------------------------

/// SQLite's file system is one for the process, so one test records at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Whether to make every state of every page size and device, which takes minutes, not only
/// those of the settings most in use.
fn all_states() -> bool {
    std::env::var_os("CAIRNDB_EVERY_CUT").is_some()
}

fn schema() -> Schema {
    Schema::from_json(&json!({ "version": 1, "collections": { "notes": {
        "primaryKey": "id", "fields": { "id": { "type": "string" } }
    } } }))
    .unwrap()
}

/// Opens the database in `folder`, encrypted if `encrypted`.
fn open(folder: &Path, page_size: u32, encrypted: bool) -> cairndb::Result<Database> {
    let mut options = OpenOptions::default().with_page_size(page_size);
    if encrypted {
        let key = Unlock::app_key("key", Key::from_bytes([7; 32]));
        options = options.with_file_layer(Box::new(Encryption::new(key)));
    }
    Database::open_with(
        Location::File(&folder.join("db.sqlite")),
        "cuts",
        &[schema()],
        Box::new(SystemPlatform::new(folder.join("devices"))?),
        options,
    )
}

/// Opens a new database in `folder` and writes three notes.
fn create_and_write(folder: &Path, page_size: u32, encrypted: bool, committed: &dyn Fn()) {
    let mut db = open(folder, page_size, encrypted).unwrap();
    for n in 0..3 {
        let note = BTreeMap::from([("id".to_owned(), Value::from(format!("n{n}")))]);
        db.insert("notes", &note).unwrap();
        committed();
    }
    db.close().unwrap();
}

/// Whether the database file of `state` holds `text` anywhere.
fn holds(state: &State, text: &str) -> bool {
    state.files.get("db.sqlite").is_some_and(|file| {
        file.windows(text.len())
            .any(|bytes| bytes == text.as_bytes())
    })
}

/// What is wrong with how the database of `state` opens and is deleted in `folder`, if anything.
fn fault(folder: &Path, state: &State, page_size: u32, encrypted: bool) -> Option<String> {
    write_folder(folder, &state.files);
    let db = match open(folder, page_size, encrypted) {
        Ok(db) => db,
        Err(e) => return Some(format!("opening: {e}")),
    };
    db.check_derived_tables().unwrap();
    let held = (0..3)
        .filter(|n| db.get("notes", &format!("n{n}")).unwrap().is_some())
        .count();
    db.close().unwrap();
    if held < state.committed {
        return Some(format!("{held} of {} writes", state.committed));
    }
    write_folder(folder, &state.files);
    let platform = SystemPlatform::new(folder.join("devices")).unwrap();
    match Database::delete_database_file(&folder.join("db.sqlite"), &platform) {
        Ok(()) => folder
            .join("db.sqlite")
            .exists()
            .then(|| "deleting left the file".to_owned()),
        // Nothing that names CairnDB's tables reached the file: refused as another app's empty
        // file is.
        Err(e) if e.kind() == ErrorKind::InvalidValue && !holds(state, "cairn_meta") => {
            (files_in(folder) != state.files).then(|| "a refused delete changed it".to_owned())
        }
        Err(e) => Some(format!("deleting: {e}")),
    }
}

/// Runs `check` on each state that differs from the ones before, a few at a time, each in a
/// folder of its own, and returns what it found.
fn check_all<T: Send>(
    states: &[State],
    check: impl Fn(&Path, &State) -> Option<T> + Sync,
) -> Vec<(String, T)> {
    let mut seen = HashSet::new();
    let states: Vec<&State> = states
        .iter()
        .filter(|s| seen.insert((&s.files, s.committed)))
        .collect();
    let next = AtomicUsize::new(0);
    let found = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let (states, next, found, check) = (&states, &next, &found, &check);
            scope.spawn(move || {
                let folder = folder(&format!("check-{worker}"));
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    let Some(state) = states.get(n) else { break };
                    if let Some(result) = check(&folder, state) {
                        found
                            .lock()
                            .unwrap()
                            .insert(n, (state.after.clone(), result));
                    }
                }
                let _ = std::fs::remove_dir_all(&folder);
            });
        }
    });
    found.into_inner().unwrap().into_values().collect()
}

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("cairndb-every-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    // As SQLite gives it to its file system.
    let full = std::fs::canonicalize(&folder).unwrap();
    PathBuf::from(full.to_str().unwrap().trim_start_matches(r"\\?\"))
}

const POWERSAFE: c_int = ffi::SQLITE_IOCAP_POWERSAFE_OVERWRITE;
const SAFE_APPEND: c_int = ffi::SQLITE_IOCAP_SAFE_APPEND;

#[test]
fn a_new_database_killed_after_any_change_of_its_files_opens_whole() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The page size, what the device tells SQLite, and the parts a write may be cut into. Unix
    // and Windows tell the first; other sector sizes and `SAFE_APPEND` are of other systems.
    let mut settings = vec![
        (4096, Some((4096, POWERSAFE)), Parts::PageOne(512)),
        // With small pages, page 1 soon lists no table itself.
        (512, Some((4096, 0)), Parts::None),
        (4096, Some((4096, POWERSAFE | SAFE_APPEND)), Parts::None),
    ];
    if all_states() {
        settings.extend([
            (4096, None, Parts::None),
            (512, Some((4096, POWERSAFE)), Parts::None),
            (4096, Some((4096, POWERSAFE)), Parts::Every(512)),
            (4096, Some((4096, 0)), Parts::None),
            (4096, Some((65_536, 0)), Parts::None),
            (512, Some((512, 0)), Parts::None),
            (1024, Some((4096, POWERSAFE)), Parts::Every(512)),
            (8192, Some((4096, POWERSAFE)), Parts::Every(4096)),
            (16_384, Some((4096, POWERSAFE)), Parts::PageOne(4096)),
            (65_536, Some((4096, POWERSAFE)), Parts::PageOne(4096)),
        ]);
    }
    let mut wrong = Vec::new();
    for (n, (page_size, device, parts)) in settings.into_iter().enumerate() {
        let made = folder("made");
        let states = record(&made, device, parts, |committed| {
            create_and_write(&made, page_size, false, committed);
        });
        let faults = check_all(&states, |folder, state| {
            fault(folder, state, page_size, false)
        });
        wrong.extend(faults.into_iter().map(|(after, fault)| {
            format!("pages of {page_size}, device {device:?}, {after}: {fault}")
        }));
        let mut commits = 0;
        // A second kill, while SQLite undoes the commit that the first one cut off and the
        // database is made again: from the first write of each commit to the file.
        for state in states.iter().filter(|s| {
            s.files.contains_key("db.sqlite-journal")
                && s.after == format!("write db.sqlite {page_size} at 0")
        }) {
            commits += 1;
            // It takes most of the time: by default only with the settings most in use.
            if n > 0 && !all_states() {
                continue;
            }
            write_folder(&made, &state.files);
            let again = record(&made, device, parts, |_| {
                // One that does not open was found above.
                let _ = open(&made, page_size, false).map(Database::close);
            });
            let faults = check_all(&again, |folder, state| {
                fault(folder, state, page_size, false)
            });
            wrong.extend(faults.into_iter().map(|(after, fault)| {
                format!("pages of {page_size}, device {device:?}, killed again, {after}: {fault}")
            }));
        }
        // Every commit made with a rollback journal was cut off: the empty page 1, the tables,
        // those of later formats, and the change to WAL mode.
        assert_eq!(commits, 4, "pages of {page_size}, device {device:?}");
        let _ = std::fs::remove_dir_all(&made);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Whether SQLite cannot read the list of tables of the database file in `folder` alone, without
/// the journal beside it.
fn unreadable_alone(folder: &Path) -> bool {
    let path = folder.join("db.sqlite").display().to_string();
    let conn = rusqlite::Connection::open_with_flags(
        format!(
            "file:///{}?immutable=1",
            path.replace('\\', "/").trim_start_matches('/')
        ),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })
    .is_err()
}

/// How many rows the test itself wrote to `cairn_meta` are in the database in `folder`.
fn marks(folder: &Path) -> usize {
    let conn = rusqlite::Connection::open(folder.join("db.sqlite")).unwrap();
    conn.query_row(
        "SELECT count(*) FROM cairn_meta WHERE name LIKE 'mark%'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| usize::try_from(n).unwrap())
    .unwrap()
}

/// A database in use that another tool took out of WAL mode and writes to with a rollback
/// journal. CairnDB itself never does: it uses WAL mode on every platform. Killed after any
/// change of its files, in the change of the mode, in ordinary commits and in commits that change
/// the list of tables, it opens with its notes and every commit, and it is deleted.
#[test]
fn a_database_in_use_outside_wal_mode_opens_whole_after_any_change_of_its_files() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut wrong = Vec::new();
    // States whose file reads only once the journal is played back.
    let unreadable = AtomicUsize::new(0);
    for mode in ["DELETE", "TRUNCATE", "PERSIST"] {
        let made = folder("rollback");
        create_and_write(&made, 4096, false, &|| ());
        let path = made.join("db.sqlite");
        let states = record(
            &made,
            Some((4096, POWERSAFE)),
            Parts::PageOne(512),
            |committed| {
                // The recording file system has no shared memory: only an exclusive connection
                // reads WAL mode, and leaves it.
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))
                    .unwrap();
                conn.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
                    .unwrap();
                drop(conn);
                let conn = rusqlite::Connection::open(&path).unwrap();
                let now: String = conn
                    .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |r| r.get(0))
                    .unwrap();
                assert!(now.eq_ignore_ascii_case(mode), "{now}");
                for commit in 0..4 {
                    conn.execute_batch("BEGIN").unwrap();
                    conn.execute(
                        "INSERT INTO cairn_meta (name, value) VALUES (?1, ?2)",
                        (format!("mark{commit}"), "x".repeat(9_000)),
                    )
                    .unwrap();
                    if commit % 2 == 1 {
                        for n in 0..15 {
                            conn.execute_batch(&format!(
                                "CREATE TABLE cairn_test_{commit}_{n} (id TEXT PRIMARY KEY, x)"
                            ))
                            .unwrap();
                        }
                    }
                    conn.execute_batch("COMMIT").unwrap();
                    committed();
                }
            },
        );
        assert_eq!(states.last().unwrap().committed, 4);
        let faults = check_all(&states, |folder, state| {
            write_folder(folder, &state.files);
            unreadable.fetch_add(unreadable_alone(folder).into(), Ordering::Relaxed);
            let db = match open(folder, 4096, false) {
                Ok(db) => db,
                Err(e) => return Some(format!("opening: {e}")),
            };
            let notes = (0..3)
                .filter(|n| db.get("notes", &format!("n{n}")).unwrap().is_some())
                .count();
            db.close().unwrap();
            let marks = marks(folder);
            if notes < 3 || marks < state.committed {
                return Some(format!("{notes} notes, {marks} of {}", state.committed));
            }
            write_folder(folder, &state.files);
            let platform = SystemPlatform::new(folder.join("devices")).unwrap();
            Database::delete_database_file(&folder.join("db.sqlite"), &platform)
                .err()
                .map(|e| format!("deleting: {e}"))
        });
        wrong.extend(
            faults
                .into_iter()
                .map(|(after, fault)| format!("{mode}, {after}: {fault}")),
        );
        let _ = std::fs::remove_dir_all(&made);
    }
    let unreadable = unreadable.into_inner();
    println!("{unreadable} states do not read without their journal");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(unreadable > 0, "no commit left the file unreadable alone");
}

/// The same for an encrypted database, which has no rollback journal: its key file, its file
/// and its log.
#[test]
fn a_new_encrypted_database_killed_after_any_change_of_its_files_opens_whole() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let made = folder("sealed");
    let parts = if all_states() {
        Parts::Every(512)
    } else {
        Parts::None
    };
    let device = Some((4096, POWERSAFE));
    let states = record(&made, device, parts, |committed| {
        create_and_write(&made, 4096, true, committed);
    });
    assert!(
        states
            .iter()
            .any(|s| s.after.starts_with("write db.sqlite-wal")),
        "the encrypting layer's files were not recorded"
    );
    let faults = check_all(&states, |folder, state| fault(folder, state, 4096, true));
    assert!(faults.is_empty(), "{faults:#?}");
    let _ = std::fs::remove_dir_all(&made);
}

/// Another app's database made as CairnDB makes its own, incremental vacuum first and the tables
/// in later commits, with names close to CairnDB's: at every kill it is refused and left as it
/// is, unless SQLite itself makes it empty and no name of a table has reached it, as any empty
/// file.
#[test]
fn another_apps_new_database_is_refused_after_any_change_of_its_files() {
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut refused_with_journal, mut wrong) = (0, Vec::new());
    let page_sizes = if all_states() {
        &[4096, 512, 65_536][..]
    } else {
        &[4096]
    };
    for &page_size in page_sizes {
        let made = folder("foreign");
        let parts = if page_size == 4096 {
            Parts::Every(512)
        } else {
            Parts::PageOne(4096)
        };
        let states = record(&made, Some((4096, POWERSAFE)), parts, |committed| {
            let conn = rusqlite::Connection::open(made.join("db.sqlite")).unwrap();
            conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))
                .unwrap();
            conn.execute_batch(&format!(
                "PRAGMA page_size = {page_size}; PRAGMA auto_vacuum = INCREMENTAL"
            ))
            .unwrap();
            for commit in 0..2 {
                conn.execute_batch("BEGIN").unwrap();
                if commit == 0 {
                    // Names close to CairnDB's.
                    conn.execute_batch("CREATE TABLE cairn_metadata (id INTEGER PRIMARY KEY)")
                        .unwrap();
                }
                for n in 0..15 {
                    conn.execute_batch(&format!(
                        "CREATE TABLE notes_{commit}_{n} (id TEXT PRIMARY KEY, cairn_meta TEXT)"
                    ))
                    .unwrap();
                }
                conn.execute_batch("COMMIT").unwrap();
                committed();
            }
        });
        let results = check_all(&states, |folder, state| {
            write_folder(folder, &state.files);
            let platform = SystemPlatform::new(folder.join("devices")).unwrap();
            let deleted = Database::delete_database_file(&folder.join("db.sqlite"), &platform);
            if deleted.is_ok() && state.files.contains_key("db.sqlite") {
                return Some(Err("deleted".to_owned()));
            }
            if files_in(folder) != state.files {
                return Some(Err("changed by a refused delete".to_owned()));
            }
            let opened = open(folder, page_size, false).map(drop);
            if opened.is_err() {
                return Some(if files_in(folder) == state.files {
                    Ok(state.files.contains_key("db.sqlite-journal"))
                } else {
                    Err("changed by a refused open".to_owned())
                });
            }
            // Taken as an empty file: it holds nothing, and names no table.
            let named = holds(state, "notes_") || holds(state, "cairn_metadata");
            write_folder(folder, &state.files);
            let conn = rusqlite::Connection::open(folder.join("db.sqlite")).unwrap();
            let tables: i64 = conn
                .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
                .unwrap();
            (named || tables > 0 || state.committed > 0)
                .then(|| Err(format!("taken, with {tables} tables, named: {named}")))
        });
        for (after, result) in results {
            match result {
                Ok(journal) => refused_with_journal += usize::from(journal),
                Err(fault) => wrong.push(format!("pages of {page_size}, {after}: {fault}")),
            }
        }
        let _ = std::fs::remove_dir_all(&made);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(refused_with_journal > 20, "{refused_with_journal}");
}
