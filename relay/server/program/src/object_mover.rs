//! The thread that moves attachment content from the store to the object storage, and deletes the
//! objects no blob needs. It asks the relay's thread for each step (`cairndb_relay::BlobMove` has
//! the rules), and makes the storage's requests itself, so that a slow storage holds nothing else
//! up.
//!
//! One thing at a time: an object is deleted only between two moves, never while it is made.

use std::io::{self, Read};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use cairndb_crypto::{OsRandom, RandomSource};
use cairndb_relay::BlobMove;
use cairndb_sync::protocol::ErrorCode;
use tokio::sync::oneshot;

use crate::actor::{Command, ObjectRequest};
use crate::log::Trouble;
use crate::object_storage::{ObjectStorage, StorageError};

/// How long to wait before looking again, when there was nothing to do.
const IDLE: Duration = Duration::from_secs(2);
/// The wait after a failure, twice as long after each one more in a row, up to the most.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_mins(5);

/// Starts the thread, which ends once the relay's has.
pub(crate) fn start(commands: mpsc::Sender<Command>, storage: Arc<ObjectStorage>) {
    let mover = ObjectMover {
        commands,
        storage,
        relay_trouble: Trouble::default(),
        last_move: None,
        last_deletion: String::new(),
    };
    std::thread::Builder::new()
        .name("object-mover".into())
        .spawn(move || mover.run())
        .expect("a thread for the object storage");
}

struct ObjectMover {
    commands: mpsc::Sender<Command>,
    storage: Arc<ObjectStorage>,
    /// Failures of the relay itself, not of the storage.
    relay_trouble: Trouble,
    /// The last blob whose move was tried and the last object whose deletion was: the next comes
    /// after it, so that one that always fails does not hold the others up.
    last_move: Option<BlobMove>,
    last_deletion: String,
}

impl ObjectMover {
    /// Deletes and moves in turn, each at its own pace: a move that fails leaves an object to
    /// delete, and that deletion's success says nothing of the next move, which sends the whole
    /// attachment again.
    fn run(mut self) {
        let (mut deletions, mut moves) = (Pace::new(), Pace::new());
        loop {
            let done = self
                .step(&mut deletions, Self::delete_next)
                .and_then(|()| self.step(&mut moves, Self::move_next));
            if done.is_err() {
                return;
            }
            let next = deletions.next.min(moves.next);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
    }

    /// Does `step` if it is due at its `pace`, and sets when it is due next.
    fn step(
        &mut self,
        pace: &mut Pace,
        step: fn(&mut Self) -> Result<bool, StepError>,
    ) -> Result<(), Stopped> {
        if Instant::now() < pace.next {
            return Ok(());
        }
        match step(self) {
            Ok(true) => pace.done(),
            Ok(false) => pace.idle(),
            Err(StepError::Stopped) => return Err(Stopped),
            Err(StepError::Relay(text)) => {
                self.relay_trouble.tell(&format!(
                    "error: moving attachments to the object storage: {text}. The relay keeps \
                     trying"
                ));
                pace.failed();
            }
            Err(StepError::Storage(error)) => {
                self.storage.tell(&error);
                pace.failed();
            }
        }
        Ok(())
    }

    /// Deletes the next object that is to be deleted; false when there is none.
    fn delete_next(&mut self) -> Result<bool, StepError> {
        let after = self.last_deletion.clone();
        let next = self.ask(|reply| ObjectRequest::NextDeletion { after, reply })?;
        let Some(object) = next else {
            return Ok(false);
        };
        self.last_deletion.clone_from(&object);
        self.storage.delete(&object)?;
        self.ask(|reply| ObjectRequest::Deleted { object, reply })?;
        Ok(true)
    }

    /// Moves the next blob; false when there is none, or it was deleted meanwhile.
    fn move_next(&mut self) -> Result<bool, StepError> {
        // Those of the move before, or of one that the relay's stop interrupted. Other requests get
        // their turn between two parts.
        while self.ask(|reply| ObjectRequest::RemoveMoved { reply })? {}
        let mut id = [0; 8];
        OsRandom
            .fill_random(&mut id)
            .map_err(|_| StepError::Relay("no random bytes for an object's name"))?;
        let after = self.last_move.take();
        let Some(blob) = self.ask(|reply| ObjectRequest::StartMove { after, id, reply })? else {
            return Ok(false);
        };
        self.last_move = Some(blob.clone());
        let mut content = Content {
            mover: self,
            blob: &blob,
            read: 0,
            part: io::Cursor::new(Vec::new()),
            ended: None,
        };
        let put = self
            .storage
            .put(&blob.object, &mut content, blob.size, &blob.address);
        match content.ended {
            Some(Ended::Deleted) => return Ok(false),
            Some(Ended::Failed(error)) => return Err(error),
            None => put?,
        }
        self.ask(|reply| ObjectRequest::FinishMove { blob, reply })
    }

    /// The answer of the relay's thread to `request`.
    fn ask<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<T, ErrorCode>>) -> ObjectRequest,
    ) -> Result<T, StepError> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(Command::Object(request(reply)))
            .map_err(|_| StepError::Stopped)?;
        answer
            .blocking_recv()
            .map_err(|_| StepError::Stopped)?
            .map_err(|_| StepError::Relay("the relay's store failed"))
    }
}

/// The relay's thread is gone: the program is stopping.
struct Stopped;

/// Why a step was not done.
enum StepError {
    Stopped,
    /// The relay itself failed.
    Relay(&'static str),
    Storage(StorageError),
}

impl From<StorageError> for StepError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

/// When a kind of step is due, and how long it waits after its next failure.
struct Pace {
    next: Instant,
    retry: Duration,
}

impl Pace {
    fn new() -> Self {
        Self {
            next: Instant::now(),
            retry: FIRST_RETRY,
        }
    }

    fn done(&mut self) {
        *self = Self::new();
    }

    fn idle(&mut self) {
        self.next = Instant::now() + IDLE;
    }

    fn failed(&mut self) {
        self.next = Instant::now() + self.retry;
        self.retry = (self.retry * 2).min(LONGEST_RETRY);
    }
}

/// The bytes of a blob being moved, read from the store a few MiB at a time.
struct Content<'a> {
    mover: &'a ObjectMover,
    blob: &'a BlobMove,
    /// How many bytes were read from the store.
    read: u64,
    part: io::Cursor<Vec<u8>>,
    /// Why the bytes ended before the blob's end.
    ended: Option<Ended>,
}

enum Ended {
    /// The blob was deleted.
    Deleted,
    Failed(StepError),
}

impl Read for Content<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let got = self.part.read(out)?;
        if got > 0 || out.is_empty() || self.read == self.blob.size {
            return Ok(got);
        }
        let (blob, start) = (self.blob.clone(), self.read);
        let part = self
            .mover
            .ask(|reply| ObjectRequest::ReadMove { blob, start, reply });
        let part = match part {
            Ok(part) if part.is_empty() => {
                self.ended = Some(Ended::Deleted);
                return Err(io::Error::other("the attachment was deleted"));
            }
            Ok(part) => part,
            Err(error) => {
                self.ended = Some(Ended::Failed(error));
                return Err(io::Error::other("the relay's store failed"));
            }
        };
        self.read += part.len() as u64;
        self.part = io::Cursor::new(part);
        self.part.read(out)
    }
}
