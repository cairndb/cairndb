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

    /// Whether a database may be created with this `admission` value (7.2 step 3). A refusal is
    /// answered `admissionRefused`.
    fn admit(&self, app_token: Option<&[u8]>, admission: Option<&[u8]>) -> bool {
        let _ = (app_token, admission);
        true
    }
}

/// Lets everything through: the default.
#[derive(Clone, Copy, Debug, Default)]
pub struct Open;

impl Access for Open {}

/// Lets nothing be created: an operator's "closed" admission. Connections and logins pass.
#[derive(Clone, Copy, Debug, Default)]
pub struct Closed;

impl Access for Closed {
    fn admit(&self, _: Option<&[u8]>, _: Option<&[u8]>) -> bool {
        false
    }
}
