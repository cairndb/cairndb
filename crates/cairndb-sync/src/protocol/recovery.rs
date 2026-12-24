//! Finding a database again with the recovery words alone (`spec/sync.md` section 7.3,
//! "Recovery"): the connection logs in as the identity with no sync id, and asks the relay which
//! databases that identity created. With one, or the one the app chose, the connection syncs it
//! from then on ([`DatabaseSync::recover`](super::DatabaseSync)).
//!
//! The lookup lives in memory only, and ends at its first failure: until it has found the
//! database, the caller has nothing to keep and the person can simply try again.

use cairndb_crypto::PrivateKeys;

use super::codes::ErrorCode;
use super::message::Body;
use crate::device_list::{Fingerprint, SyncId};

/// What happened to a recovery, for the app to show or decide.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecoveryUpdate {
    /// The identity created several databases: the app lets the person choose, and starts the
    /// recovery again with the one chosen. This one is over, and the identity's keys are
    /// forgotten.
    Several {
        /// The databases, by sync id.
        databases: Vec<FoundDatabase>,
    },
    /// The database is found: the connection syncs it, and its status shows
    /// [`State::Joining`](super::State::Joining) until it is loaded.
    Joining {
        /// Its sync id.
        sync_id: SyncId,
        /// The identity's fingerprint.
        identity: Fingerprint,
    },
    /// The recovery ended before it found the database; nothing was changed.
    Failed {
        /// Why.
        error: RecoveryError,
    },
}

/// One of several databases that the same recovery words made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FoundDatabase {
    /// Its sync id.
    pub sync_id: SyncId,
}

/// Why a recovery ended before it found the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecoveryError {
    /// The relay has no database of these recovery words, or not the one the app chose.
    NotFound,
    /// The relay could not be reached, or the connection broke off.
    Offline,
    /// The relay refused to say.
    Refused(ErrorCode),
}

impl RecoveryError {
    /// The error's name: `notFound`, `offline`, or that of the relay's error.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NotFound => "notFound",
            Self::Offline => "offline",
            Self::Refused(code) => code.name(),
        }
    }
}

/// How far a lookup is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Waits for the connection, and a nonce to log in with.
    Waiting,
    /// Its login is out.
    LoggingIn,
    /// It asked for the identity's databases.
    Asking,
    /// The connection closed: the lookup is over.
    Lost,
}

/// A lookup under way: the keys it will give the database it finds.
#[derive(Debug)]
pub(super) struct Lookup {
    pub(super) identity: PrivateKeys,
    pub(super) device: PrivateKeys,
    wanted: Option<SyncId>,
    step: Step,
}

/// What a reply led to.
pub(super) enum Looked {
    /// The next request to send.
    Ask(Body),
    /// The database to recover.
    Found(SyncId),
    /// The lookup is over without one.
    Over(RecoveryUpdate),
    /// The relay sent a reply of the wrong type.
    Unexpected,
}

impl Lookup {
    pub(super) fn new(identity: PrivateKeys, device: PrivateKeys, wanted: Option<SyncId>) -> Self {
        Self {
            identity,
            device,
            wanted,
            step: Step::Waiting,
        }
    }

    /// Whether it waits to log in.
    pub(super) fn wants_login(&self) -> bool {
        self.step == Step::Waiting
    }

    /// Its login went out.
    pub(super) fn login_sent(&mut self) {
        self.step = Step::LoggingIn;
    }

    /// Whether its login waits for the relay's answer.
    pub(super) fn is_logging_in(&self) -> bool {
        self.step == Step::LoggingIn
    }

    /// The connection closed.
    pub(super) fn connection_closed(&mut self) {
        self.step = Step::Lost;
    }

    pub(super) fn is_lost(&self) -> bool {
        self.step == Step::Lost
    }

    /// The relay's reply to the last request.
    pub(super) fn reply(&mut self, body: Body) -> Looked {
        let failed = |error| Looked::Over(RecoveryUpdate::Failed { error });
        match (self.step, body) {
            (_, Body::Error { code, .. }) => {
                let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::Internal);
                failed(match code {
                    ErrorCode::NotDevice | ErrorCode::UnknownDatabase => RecoveryError::NotFound,
                    code => RecoveryError::Refused(code),
                })
            }
            (Step::LoggingIn, Body::LoginResult { .. }) => {
                self.step = Step::Asking;
                Looked::Ask(Body::FindDatabases)
            }
            (Step::Asking, Body::Databases { mut sync_ids }) => {
                sync_ids.sort_unstable();
                sync_ids.dedup();
                match (self.wanted, sync_ids.as_slice()) {
                    (Some(wanted), ids) if ids.contains(&wanted) => Looked::Found(wanted),
                    (None, [one]) => Looked::Found(*one),
                    (None, [_, _, ..]) => {
                        let found = sync_ids.into_iter();
                        let databases = found.map(|sync_id| FoundDatabase { sync_id }).collect();
                        Looked::Over(RecoveryUpdate::Several { databases })
                    }
                    _ => failed(RecoveryError::NotFound),
                }
            }
            _ => Looked::Unexpected,
        }
    }
}
