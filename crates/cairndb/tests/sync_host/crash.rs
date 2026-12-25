//! A crash of the app at a chosen commit: from that commit on nothing reaches the file, as when
//! the process ends just before it, and the device is started again from what the file holds.
#![allow(
    unsafe_code,
    reason = "SQLite tells of a commit through its C interface only"
)]

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::sync::Once;

use rusqlite::ffi;

use super::*;

thread_local! {
    /// The commits that still reach the file; `None`: all of them.
    static LEFT: Cell<Option<u32>> = const { Cell::new(None) };
}

/// A commit: refused, so rolled back, once none is left.
unsafe extern "C" fn on_commit(_: *mut c_void) -> c_int {
    LEFT.with(|left| match left.get() {
        None => 0,
        Some(0) => 1,
        Some(n) => {
            left.set(Some(n - 1));
            0
        }
    })
}

unsafe extern "C" fn on_open(
    db: *mut ffi::sqlite3,
    _: *mut *mut c_char,
    _: *const ffi::sqlite3_api_routines,
) -> c_int {
    // SAFETY: SQLite gives the connection it opens; the hook reads nothing of it.
    unsafe { ffi::sqlite3_commit_hook(db, Some(on_commit), std::ptr::null_mut()) };
    ffi::SQLITE_OK
}

/// Every connection opened from now on counts its commits.
pub(crate) fn watch_commits() {
    static ONCE: Once = Once::new();
    // SAFETY: `on_open` has the signature SQLite asks for, and lives as long as the process.
    ONCE.call_once(|| unsafe {
        assert_eq!(ffi::sqlite3_auto_extension(Some(on_open)), ffi::SQLITE_OK);
    });
}

/// An error once the app has ended: nothing reaches what it keeps outside the file either.
pub(crate) fn still_runs() -> cairndb::Result<()> {
    if LEFT.get() == Some(0) {
        return Err(cairndb::Error::new(ErrorKind::Storage, "the app has ended"));
    }
    Ok(())
}

/// The commits left before a device's app ends.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Crash {
    pub(crate) at: usize,
    pub(crate) commits: u32,
    /// Whether the device has no network once it is started again.
    pub(crate) offline: bool,
}

impl World {
    /// Before a call of device `at`'s host: its commits count towards its crash, once it syncs
    /// (a pairing that a crash cuts off is started again by the person).
    pub(crate) fn arm(&self, at: usize) {
        if let Some(crash) = self.crash.filter(|crash| crash.at == at)
            && (self.devices[at].status().is_some() || self.devices[at].recovers)
        {
            LEFT.set(Some(crash.commits));
        }
    }

    /// After that call: whether the app ended in it. It is then started again.
    pub(crate) fn crashed(&mut self, at: usize) -> bool {
        let Some(left) = LEFT.take() else {
            return false;
        };
        if let Some(crash) = &mut self.crash {
            crash.commits = left;
            if left > 0 {
                return false;
            }
            let offline = crash.offline;
            self.crash = None;
            self.devices[at].offline = offline;
        }
        // As the process ends: nothing is closed in order.
        self.devices[at].host = None;
        drop(self.devices[at].db.take());
        self.start_again(at);
        true
    }
}

/// From now on `commits` commits reach the file; then the app has ended.
pub(crate) fn end_after(commits: u32) {
    LEFT.set(Some(commits));
}

/// How many commits were left, if [`end_after`] was called; every commit reaches the file again.
pub(crate) fn commits_left() -> Option<u32> {
    LEFT.take()
}
