//! Creating a new database on the relay (`spec/sync.md` section 7.2 step 3): when
//! `createDatabase` goes, and the admission value the app is asked for just before.

use super::{DatabaseSync, Session};
use crate::protocol::events::Action;
use crate::protocol::message::Body;

/// How long the app has to give an admission value: less than the minute after which the relay
/// closes a connection with no login (12.2), so that the status can say what was missing.
const ADMISSION_WAIT: u64 = 30_000;

/// The status's error while the app gave no admission value.
const ADMISSION_UNAVAILABLE: &str = "admissionUnavailable";

/// Where the asking for an admission value stands, with the option
/// [`ask_admission`](crate::protocol::SyncOptions::ask_admission). The value is never kept in the
/// file: it may be short-lived, and it admits whoever holds it.
#[derive(Default)]
pub(super) enum Admission {
    /// The app is asked before the next `createDatabase`.
    #[default]
    Unasked,
    /// The app was asked, and has until the hold ends.
    Asked,
    /// The app gave none: it is asked again once the hold ends.
    Missing,
    /// The app gave this one, for the next `createDatabase` alone.
    Given(Vec<u8>),
}

/// Without the value, which admits whoever holds it.
impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unasked => "Unasked",
            Self::Asked => "Asked",
            Self::Missing => "Missing",
            Self::Given(_) => "Given",
        })
    }
}

impl DatabaseSync {
    /// Whether the relay is still to be asked to create the database.
    pub(crate) fn is_new(&self) -> bool {
        self.create.is_some()
    }

    /// The `createDatabase` to send now, before logging in: none while it is held back, or while
    /// the app is asked for the admission value. One the relay refused for good waits until the
    /// app asks again.
    pub(crate) fn create_request(&mut self, now: u64, out: &mut Vec<Action>) -> Option<Body> {
        if self.session == Session::Stopped || now < self.hold {
            return None;
        }
        self.hold = 0;
        let mut body = self.create.clone()?;
        let Body::CreateDatabase { admission, .. } = &mut body else {
            return None;
        };
        if admission.is_none() && self.options.ask_admission {
            match std::mem::take(&mut self.admission) {
                Admission::Given(given) => *admission = Some(given),
                Admission::Asked => {
                    self.admission_missing(now);
                    return None;
                }
                Admission::Unasked | Admission::Missing => {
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
    pub(crate) fn admission_given(&mut self, given: Option<Vec<u8>>, now: u64) {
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
