//! CairnDB's relay as a program (`spec/sync.md` sections 4 and 10): the relay's logic
//! (`cairndb-relay`) served over HTTP and WebSocket, with its store in one SQLite file.
//!
//! - `config`: [`Config`], read from environment variables; `network`: the networks of the
//!   trusted proxies.
//! - `sqlite`: `SqliteStore`, the store on disk.
//! - `actor`: the relay's own thread, which owns the relay and its store and takes requests
//!   one at a time.
//! - `object_storage`: the requests to the operator's S3-compatible storage, if there is one;
//!   `object_mover`: the thread that moves attachment content there and deletes it.
//! - `log`: trouble that repeats, told now and then.
//! - `reply_memory`: the memory for large WebSocket replies, and one address's part of it.
//! - `http`: the endpoints of section 4.1, which turn requests into commands to that thread:
//!   the WebSocket (`http::socket`), the blob requests (`http::blobs`), the app's server's
//!   requests about accounts (`http::accounts`), the limits per client
//!   address (`http::limits`) and the time limit on writing an answer (`http::write_deadline`).

mod actor;
mod config;
mod http;
mod keys;
mod log;
mod network;
mod object_mover;
mod object_storage;
mod reply_memory;
mod sqlite;

use std::sync::Arc;

use cairndb_relay::{Access, AdmissionRequest, Admit, Open, Relay, RelayStore};
use cairndb_sync::device_list::{Fingerprint, SyncId};

pub use config::{Admission, Config};
pub use keys::AccountKeys;
use object_storage::ObjectStorage;
use reply_memory::ReplyMemory;
use sqlite::SqliteStore;

/// Runs the relay that `config` describes until the process is asked to stop (SIGTERM or
/// SIGINT, Ctrl+C on Windows): then it says `goodbye` to every WebSocket, closes the store and
/// returns. A read from an object storage that does not answer may still hold a thread of the
/// runtime for half a minute: end the runtime with its `shutdown_background`, which waits for none.
///
/// # Errors
///
/// A message when [`Config::buffer_bytes`], [`Config::transfer_bytes`] and
/// [`Config::reply_bytes`] leave a share too small, a blob may be larger than an object storage
/// takes, the store cannot be opened, an object storage
/// that `config` does not name holds some of its content, or the address cannot be listened on.
pub async fn run(config: Config) -> Result<(), String> {
    run_with(config, Open).await
}

/// As [`run`], with the app's access hook (`spec/sync.md` section 4.1, "app token"): `access`
/// is asked on every connection, login and blob request with the app's token, which a request
/// carries in the header `cairndb-app-token`, or else in the cookie
/// [`Config::app_token_cookie`]. It is also asked on each
/// `createDatabase` that the operator's admission policy ([`Config::admission`]) lets through,
/// and may refuse it. With `token` admission, the quota counts the token's subject, and what
/// the hook's [`Admit::Admitted`] says it counts under is not used.
///
/// # Errors
///
/// As [`run`].
pub async fn run_with<A: Access + Send + 'static>(config: Config, access: A) -> Result<(), String> {
    let cookie = &config.app_token_cookie;
    if cookie.is_empty()
        || !cookie
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"=;,\"".contains(&b))
    {
        return Err(format!(
            "the app token cookie is not a cookie name: {cookie}"
        ));
    }
    config.check_buffer()?;
    config.check_object_size()?;
    let policy = Policy {
        admission: config.admission.clone(),
        app: access,
    };
    let store = SqliteStore::open(&config.store)
        .map_err(|e| format!("the store {}: {e}", config.store.display()))?;
    let storage = config
        .object_storage
        .clone()
        .map(ObjectStorage::new)
        .transpose()?
        .map(Arc::new);
    if storage.is_none() {
        check_no_objects(&store, &config)?;
    }
    let replies = Arc::new(ReplyMemory::new(config.reply_bytes));
    let mut relay = Relay::with_access(config.settings.clone(), store, policy);
    relay.start(actor::now());
    let commands = actor::start(relay, replies);
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|e| format!("listening on {}: {e}", config.listen))?;
    if let Some(storage) = &storage {
        object_mover::start(commands.clone(), storage.clone());
    }
    http::serve(listener, commands, storage, &config, stop_signal()).await;
    Ok(())
}

/// Refuses a store whose attachments are in an object storage that `config` does not name: the
/// relay could serve none of them. Warns when only objects to delete are left there.
fn check_no_objects(store: &SqliteStore, config: &Config) -> Result<(), String> {
    if store.any_moved().map_err(|e| format!("the store: {e}"))? {
        return Err(format!(
            "the store {} has attachments in an object storage: set the CAIRNDB_RELAY_S3_ \
             variables as they were when they were moved there",
            config.store.display()
        ));
    }
    let left = store
        .next_object_to_delete("")
        .map_err(|e| format!("the store: {e}"))?;
    if left.is_some() {
        eprintln!(
            "cairndb-relay: warning: objects that are to be deleted are still in the object \
             storage: set the CAIRNDB_RELAY_S3_ variables again, or delete them there yourself"
        );
    }
    Ok(())
}

/// The operator's admission policy, then the app's hook: a database is created only if both
/// let it, and a token's subject is what the quota counts.
struct Policy<A> {
    admission: Admission,
    app: A,
}

impl<A: Access> Access for Policy<A> {
    fn connect(&self, app_token: Option<&[u8]>) -> bool {
        self.app.connect(app_token)
    }

    fn login(&self, app_token: Option<&[u8]>, signer: &Fingerprint, sync_ids: &[SyncId]) -> bool {
        self.app.login(app_token, signer, sync_ids)
    }

    fn blob(&self, app_token: Option<&[u8]>, signer: &Fingerprint, sync_id: &SyncId) -> bool {
        self.app.blob(app_token, signer, sync_id)
    }

    fn admit(&self, request: &AdmissionRequest<'_>) -> Admit {
        match &self.admission {
            Admission::Closed => Admit::Refused,
            Admission::Open => self.app.admit(request),
            Admission::Token(tokens) => {
                let admitted = tokens.admit(request);
                if admitted == Admit::Refused || self.app.admit(request) == Admit::Refused {
                    Admit::Refused
                } else {
                    admitted
                }
            }
        }
    }
}

/// Waits until the process is asked to stop: SIGTERM (as a container runtime or a service
/// manager sends) or SIGINT.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            // Without SIGTERM, Ctrl+C still stops it, and SIGTERM ends it as before.
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use cairndb_crypto::Key;
    use cairndb_relay::{TokenAdmission, admission_token};

    use super::*;

    /// Refuses every database, or counts each under `other`.
    struct App(bool);

    impl Access for App {
        fn admit(&self, _: &AdmissionRequest<'_>) -> Admit {
            if self.0 {
                Admit::Admitted {
                    counted_as: Some(b"other".to_vec()),
                }
            } else {
                Admit::Refused
            }
        }
    }

    /// A program that sets the shares of the buffer itself gets an error, not a relay on which
    /// a download or a message waits for ever.
    #[tokio::test]
    async fn shares_of_the_buffer_too_small_are_refused_at_start() {
        let variable = |name: &str| match name {
            "CAIRNDB_RELAY_ORIGIN" => Some("https://relay.example.org".to_owned()),
            "CAIRNDB_RELAY_ADMISSION" => Some("closed".to_owned()),
            _ => None,
        };
        for (transfer, reply, named) in [
            ((4 << 20) - 1, 6 << 20, "transfer_bytes"),
            ((8 << 20) + 1, 6 << 20, "transfer_bytes"),
            (21 << 20, 6 << 20, "transfer_bytes"),
            (8 << 20, (6 << 20) - 1, "reply_bytes"),
            (8 << 20, (6 << 20) + 1, "reply_bytes"),
        ] {
            let mut config = Config::from_variables(variable).unwrap();
            config.buffer_bytes = 20 << 20;
            config.transfer_bytes = transfer;
            config.reply_bytes = reply;
            // Refused before the store is opened: this folder does not exist.
            config.store = "no-such-folder/relay.sqlite3".into();
            let error = run(config).await.unwrap_err();
            assert!(error.contains(&format!("(`{named}`)")), "{error}");
        }
    }

    /// With an object storage, a blob larger than one of its requests takes could never move.
    #[tokio::test]
    async fn blobs_too_large_for_an_object_are_refused_at_start() {
        let start = |largest: u64, storage: bool| {
            let mut config = Config::from_variables(|name| {
                let value = match name {
                    "CAIRNDB_RELAY_ORIGIN" => "https://relay.example.org",
                    "CAIRNDB_RELAY_ADMISSION" => "closed",
                    "CAIRNDB_RELAY_S3_ENDPOINT" if storage => "https://s3.example.org",
                    "CAIRNDB_RELAY_S3_BUCKET" | "CAIRNDB_RELAY_S3_KEY_ID" if storage => "name",
                    "CAIRNDB_RELAY_S3_SECRET" if storage => "secret",
                    _ => return None,
                };
                Some(value.to_owned())
            })
            .unwrap();
            config.settings.max_blob_bytes = largest;
            // It never runs: this folder does not exist.
            config.store = "no-such-folder/relay.sqlite3".into();
            run(config)
        };
        let named = "CAIRNDB_RELAY_MAX_BLOB_BYTES";
        assert!(
            start((5 << 30) + 1, true)
                .await
                .unwrap_err()
                .contains(named)
        );
        for (largest, storage) in [(5 << 30, true), ((5 << 30) + 1, false)] {
            let error = start(largest, storage).await.unwrap_err();
            assert!(error.contains("no-such-folder"), "{error}");
        }
    }

    #[test]
    fn with_tokens_the_app_may_refuse_and_the_subject_counts() {
        let key = Key::from_bytes([1; 32]);
        let tokens = TokenAdmission::new(vec![key.clone()]).unwrap();
        let sync_id = [7; 16];
        let token = admission_token(&key, &sync_id, 2_000, b"alice").unwrap();
        let mut request = cairndb_relay::AdmissionRequest::new(&sync_id, 1_000);
        request.admission = Some(&token);
        let policy = |app| Policy {
            admission: Admission::Token(tokens.clone()),
            app: App(app),
        };
        assert_eq!(policy(false).admit(&request), Admit::Refused);
        assert_eq!(
            policy(true).admit(&request),
            Admit::Admitted {
                counted_as: Some(b"alice".to_vec())
            }
        );
        request.admission = None;
        assert_eq!(policy(true).admit(&request), Admit::Refused);
        let closed = Policy {
            admission: Admission::Closed,
            app: App(true),
        };
        assert_eq!(closed.admit(&request), Admit::Refused);
    }
}
