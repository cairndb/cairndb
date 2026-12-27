//! Creating a new database on the relay (`spec/sync.md` section 7.2 step 3): when
//! `createDatabase` goes, and the admission value the app is asked for just before.

use zeroize::Zeroizing;

use super::{DatabaseSync, Session};
use crate::protocol::events::Action;
use crate::protocol::message::Body;

/// How long the app has to give an admission value: less than the minute after which the relay
/// closes a connection with no login (12.2), so that the status can say what was missing.
const ADMISSION_WAIT: u64 = 30_000;

/// The status's error while the app gave no admission value.
const ADMISSION_UNAVAILABLE: &str = "admissionUnavailable";

/// The first wait before the app is asked by itself again; it then doubles up to `retryLater`.
const FIRST_ASK_WAIT: u64 = 1_000;

/// An admission value an app gave when asked (`spec/sync.md` section 10.3). It admits whoever
/// holds it, so these bytes are wiped from memory when it is dropped, and never shown by `Debug`.
/// The message that carries it to the relay is a copy, which is not wiped.
#[derive(Clone, PartialEq, Eq)]
pub struct AdmissionValue(Zeroizing<Vec<u8>>);

impl AdmissionValue {
    /// A value of these bytes.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

impl std::fmt::Debug for AdmissionValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdmissionValue(..)")
    }
}

/// Where the asking for an admission value stands, with the option
/// [`ask_admission`](crate::protocol::SyncOptions::ask_admission). The value is never kept in the
/// file: it may be short-lived, and it admits whoever holds it.
#[derive(Debug, Default)]
pub(super) enum Admission {
    /// The app is asked before the next `createDatabase`.
    #[default]
    Unasked,
    /// The app was asked, and has until the hold ends.
    Asked,
    /// The app gave none: it is asked again once the hold ends.
    Missing,
    /// The app gave this one, for the next `createDatabase` alone.
    Given(AdmissionValue),
}

/// When the app may next be asked by itself, so that a relay that refuses each `createDatabase`
/// for now, or closes each connection, cannot make devices ask the app's server without pause.
#[derive(Debug, Default)]
pub(super) struct AskPace {
    not_before: u64,
    last_wait: u64,
}

impl DatabaseSync {
    /// Whether the relay is still to be asked to create the database.
    pub(crate) fn is_new(&self) -> bool {
        self.create.is_some()
    }

    /// The `createDatabase` to send now, before logging in: none while it is held back, or while
    /// the app is asked for the admission value. After a refusal that stops sync, it waits until
    /// the app asks again.
    pub(crate) fn create_request(&mut self, now: u64, out: &mut Vec<Action>) -> Option<Body> {
        if self.session == Session::Stopped || now < self.hold {
            return None;
        }
        self.hold = 0;
        let mut body = self.create.clone()?;
        let Body::CreateDatabase { admission, .. } = &mut body else {
            return None;
        };
        if self.options.ask_admission {
            match std::mem::take(&mut self.admission) {
                Admission::Given(given) => *admission = Some(given.0.to_vec()),
                Admission::Asked => {
                    self.admission_missing(now);
                    return None;
                }
                Admission::Unasked | Admission::Missing => {
                    if now < self.ask_pace.not_before {
                        let until = self.ask_pace.not_before;
                        self.hold_until(until);
                        if let Some(error) = &mut self.error {
                            error.retry_at = Some(until);
                        }
                        return None;
                    }
                    let longest = self.options.retry_later;
                    let wait = (self.ask_pace.last_wait * 2).clamp(FIRST_ASK_WAIT, longest);
                    self.ask_pace = AskPace {
                        not_before: now.saturating_add(wait),
                        last_wait: wait,
                    };
                    self.admission = Admission::Asked;
                    self.hold_until(now.saturating_add(ADMISSION_WAIT));
                    out.push(Action::AdmissionNeeded {
                        sync_id: self.sync_id,
                    });
                    return None;
                }
            }
        }
        Some(body)
    }

    /// The app's answer. A value counts also after another tab of the app had none to give.
    pub(crate) fn admission_given(&mut self, given: Option<AdmissionValue>, now: u64) {
        match (&self.admission, given) {
            (Admission::Asked | Admission::Missing, Some(given)) => {
                self.admission = Admission::Given(given);
                self.hold = 0;
            }
            (Admission::Asked, None) => {
                self.hold = 0;
                self.admission_missing(now);
            }
            _ => {}
        }
    }

    /// The app had no admission value to give, or did not answer in time.
    fn admission_missing(&mut self, now: u64) {
        self.admission = Admission::Missing;
        let until = now.saturating_add(self.options.retry_later);
        self.hold_until(until);
        self.set_error(ADMISSION_UNAVAILABLE, None, Some(until));
    }

    /// The app asks for sync itself: it is asked for a value at once.
    pub(super) fn ask_admission_anew(&mut self) {
        self.admission = Admission::Unasked;
        self.ask_pace = AskPace::default();
    }

    /// The app starts sync: a new database that the relay refused is tried again, and so is what
    /// it had no room for.
    pub(crate) fn started(&mut self) {
        if self.is_new() {
            self.sync_now();
        } else {
            self.ask_for_room();
        }
    }

    /// The connection closed: a value given or asked for is asked for anew on the next one, since
    /// it may expire before that.
    pub(super) fn admission_connection_closed(&mut self) {
        if matches!(self.admission, Admission::Asked) {
            self.hold = 0;
        }
        if !matches!(self.admission, Admission::Missing) {
            self.admission = Admission::Unasked;
        }
    }
}
