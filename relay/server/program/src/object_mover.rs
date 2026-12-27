//! The thread that moves attachment content from the store to the object storage, and deletes the
//! objects no blob needs. It asks the relay's thread for each step (`cairndb_relay::BlobMove` has
//! the rules), and makes the storage's requests itself, so that a slow storage holds nothing else
//! up.
//!
//! One thing at a time: an object is deleted only between two moves, never while it is made.

use std::io::{self, Read};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use cairndb_crypto::{OsRandom, RandomSource};
use cairndb_relay::BlobMove;
use cairndb_sync::protocol::ErrorCode;
use tokio::sync::oneshot;

use crate::actor::{Command, ObjectRequest};
use crate::object_storage::{ObjectStorage, StorageError};

/// How long to wait before looking again, when there was nothing to do.
const IDLE: Duration = Duration::from_secs(2);
/// The wait after a failure, twice as long after each one more in a row, up to the most.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_mins(5);

/// The relay's thread is gone: the program is stopping.
struct Stopped;

/// What one round did.
#[derive(Default)]
struct Round {
    done: bool,
    failed: bool,
}

struct ObjectMover {
    commands: mpsc::Sender<Command>,
    storage: Arc<ObjectStorage>,
    /// The last blob whose move was tried and the last object whose deletion was: the next comes
    /// after it, so that one that always fails does not hold the others up.
    last_move: Option<BlobMove>,
    last_deletion: String,
}

/// Starts the thread, which ends once the relay's has.
pub(crate) fn start(commands: mpsc::Sender<Command>, storage: Arc<ObjectStorage>) {
    let mover = ObjectMover {
        commands,
        storage,
        last_move: None,
        last_deletion: String::new(),
    };
    std::thread::Builder::new()
        .name("object-mover".into())
        .spawn(move || mover.run())
        .expect("a thread for the object storage");
}

impl ObjectMover {
    fn run(mut self) {
        let mut retry = FIRST_RETRY;
        while let Ok(round) = self.round() {
            if round.done {
                retry = FIRST_RETRY;
            }
            if round.failed {
                std::thread::sleep(retry);
                retry = (retry * 2).min(LONGEST_RETRY);
            } else if !round.done {
                std::thread::sleep(IDLE);
            }
        }
    }

    /// At most one deletion and one move.
    fn round(&mut self) -> Result<Round, Stopped> {
        let mut round = Round::default();
        for step in [Self::delete_next, Self::move_next] {
            match step(self)? {
                Ok(done) => round.done |= done,
                Err(error) => {
                    self.storage.tell(&error);
                    round.failed = true;
                }
            }
        }
        Ok(round)
    }

    /// Deletes the next object that is to be deleted; false when there is none.
    fn delete_next(&mut self) -> Result<Result<bool, StorageError>, Stopped> {
        let after = self.last_deletion.clone();
        let next = self.ask(|reply| ObjectRequest::NextDeletion { after, reply })?;
        let object = match next {
            Ok(Some(object)) => object,
            Ok(None) => return Ok(Ok(false)),
            Err(code) => return Ok(Err(store_failed(code))),
        };
        self.last_deletion.clone_from(&object);
        if let Err(error) = self.storage.delete(&object) {
            return Ok(Err(error));
        }
        let deleted = self.ask(|reply| ObjectRequest::Deleted { object, reply })?;
        Ok(deleted.map(|()| true).map_err(store_failed))
    }

    /// Moves the next blob; false when there is none, or it was deleted meanwhile.
    fn move_next(&mut self) -> Result<Result<bool, StorageError>, Stopped> {
        let mut id = [0; 8];
        if OsRandom.fill_random(&mut id).is_err() {
            return Ok(Err(StorageError::Failed(
                "no random bytes for an object's name".to_owned(),
            )));
        }
        let after = self.last_move.take();
        let blob = match self.ask(|reply| ObjectRequest::StartMove { after, id, reply })? {
            Ok(Some(blob)) => blob,
            Ok(None) => return Ok(Ok(false)),
            Err(code) => return Ok(Err(store_failed(code))),
        };
        self.last_move = Some(blob.clone());
        let mut content = Content {
            mover: self,
            blob: &blob,
            read: 0,
            part: io::Cursor::new(Vec::new()),
            deleted: false,
        };
        let put = self
            .storage
            .put(&blob.object, &mut content, blob.size, &blob.address);
        if content.deleted {
            return Ok(Ok(false));
        }
        if let Err(error) = put {
            return Ok(Err(error));
        }
        let finished = self.ask(|reply| ObjectRequest::FinishMove { blob, reply })?;
        Ok(finished.map_err(store_failed))
    }

    fn ask<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<T>) -> ObjectRequest,
    ) -> Result<T, Stopped> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(Command::Object(request(reply)))
            .map_err(|_| Stopped)?;
        answer.blocking_recv().map_err(|_| Stopped)
    }
}

fn store_failed(_: ErrorCode) -> StorageError {
    StorageError::Failed("the relay's store failed".to_owned())
}

/// The bytes of a blob being moved, read from the store a few MiB at a time.
struct Content<'a> {
    mover: &'a ObjectMover,
    blob: &'a BlobMove,
    /// How many bytes were read from the store.
    read: u64,
    part: io::Cursor<Vec<u8>>,
    /// Whether the blob was deleted before its end.
    deleted: bool,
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
            .ask(|reply| ObjectRequest::ReadMove { blob, start, reply })
            .map_err(|Stopped| io::Error::other("the relay is stopping"))?
            .map_err(|_| io::Error::other("the relay's store failed"))?;
        if part.is_empty() {
            self.deleted = true;
            return Err(io::Error::other("the attachment was deleted"));
        }
        self.read += part.len() as u64;
        self.part = io::Cursor::new(part);
        self.part.read(out)
    }
}
