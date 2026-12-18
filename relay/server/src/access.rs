//! The app's say over who reaches the relay: the access hook, run on every connection and login,
//! and the admission policy, asked on every `createDatabase` (`spec/sync.md` section 10.3).
//! Both are open by default.
//!
//! The app's own sign-in sits here: the hook gets the app's token (a header, a cookie or a
//! field; the server that moves the bytes reads it) with the sync ids and the device
//! fingerprints, so the app can tie databases to its own accounts and keep a signed-out user out from their
//! next connection or login on; to end their open sessions and tokens at once, the app calls
//! [`Relay::end_sessions`](crate::Relay::end_sessions).
//! It never sees a key: it decides who may reach the relay, and encryption protects the content.

use cairndb_sync::device_list::{Fingerprint, SyncId};

/// The app's checks. Each method returns whether to let the request through; every one lets
/// everything through unless the app overrides it.
pub trait Access {
    /// A new connection, with the app's token if the request carried one. A refusal closes it
    /// before the relay sends anything.
    fn connect(&self, app_token: Option<&[u8]>) -> bool {
        let _ = app_token;
        true
    }

    /// A login of `signer` to `sync_ids` on a connection opened with `app_token`, after the
    /// relay's own checks passed. A refusal is answered `unauthenticated`.
    fn login(&self, app_token: Option<&[u8]>, signer: &Fingerprint, sync_ids: &[SyncId]) -> bool {
        let _ = (app_token, signer, sync_ids);
        true
    }

    /// A blob request of the device `signer` to `sync_id`, with the request's app token,
    /// after its session was checked: on every call, so an upload asks once before its body and
    /// once for each part it stores (4 MiB each in the program). A refusal is answered
    /// `unauthenticated` (HTTP 401). By default, what [`Access::login`] says.
    fn blob(&self, app_token: Option<&[u8]>, signer: &Fingerprint, sync_id: &SyncId) -> bool {
        self.login(app_token, signer, std::slice::from_ref(sync_id))
    }

    /// Whether a database may be created (7.2 step 3), and what the databases-per-admission
    /// quota ([`Settings::databases_per_admission`](crate::Settings::databases_per_admission))
    /// counts it under. A refusal is answered `admissionRefused`. By default every database
    /// is admitted and counted under its whole admission value.
    fn admit(&self, request: &AdmissionRequest<'_>) -> Admit {
        Admit::Admitted {
            counted_as: request.admission.map(<[u8]>::to_vec),
        }
    }
}

/// A `createDatabase` the admission policy is asked about. Its `Debug` leaves both tokens
/// out, so that a hook that logs it logs neither.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct AdmissionRequest<'a> {
    /// The app's token of the connection, if it carried one.
    pub app_token: Option<&'a [u8]>,
    /// The admission value the device sent.
    pub admission: Option<&'a [u8]>,
    /// The database to create.
    pub sync_id: &'a SyncId,
    /// The relay's time, in milliseconds since the Unix epoch.
    pub now: u64,
}

impl<'a> AdmissionRequest<'a> {
    /// A request to create `sync_id` at `now`, with no app token and no admission value: for
    /// an app's tests of its own policy.
    #[must_use]
    pub fn new(sync_id: &'a SyncId, now: u64) -> Self {
        Self {
            app_token: None,
            admission: None,
            sync_id,
            now,
        }
    }
}

impl std::fmt::Debug for AdmissionRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let given = |token: Option<&[u8]>| token.map(|t| format!("{} bytes", t.len()));
        f.debug_struct("AdmissionRequest")
            .field("app_token", &given(self.app_token))
            .field("admission", &given(self.admission))
            .field("sync_id", &self.sync_id)
            .field("now", &self.now)
            .finish()
    }
}

/// What an admission policy decides.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Admit {
    /// The database is not created: `admissionRefused`.
    Refused,
    /// The database may be created. The databases-per-admission quota counts it under
    /// `counted_as`, such as the app's account that the token names; with `None` it does not
    /// count it.
    Admitted {
        /// What the quota counts the database under. The relay stores only its SHA-256.
        counted_as: Option<Vec<u8>>,
    },
}

/// Lets everything through: the default.
#[derive(Clone, Copy, Debug, Default)]
pub struct Open;

impl Access for Open {}

/// Lets nothing be created: an operator's "closed" admission. Connections and logins pass.
#[derive(Clone, Copy, Debug, Default)]
pub struct Closed;

impl Access for Closed {
    fn admit(&self, _: &AdmissionRequest<'_>) -> Admit {
        Admit::Refused
    }
}
