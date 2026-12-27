//! Trouble that repeats, told in the log now and then.

use std::io::Write;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The least time between two lines about the same trouble.
const BETWEEN_TELLINGS: Duration = Duration::from_mins(10);

/// One kind of trouble, told at most every ten minutes.
#[derive(Default)]
pub(crate) struct Trouble {
    told: Mutex<Option<Instant>>,
}

impl Trouble {
    /// Writes `text` to the log, unless this trouble was told of in the last ten minutes. The line
    /// goes out in one write, so that nothing else gets into it.
    pub(crate) fn tell(&self, text: &str) {
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        if told.is_some_and(|at| at.elapsed() < BETWEEN_TELLINGS) {
            return;
        }
        *told = Some(Instant::now());
        drop(told);
        let minutes = BETWEEN_TELLINGS.as_secs() / 60;
        let line = format!("cairndb-relay: {text} (told at most every {minutes} minutes)\n");
        // Without a log there is nobody to tell.
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }
}
