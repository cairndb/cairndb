//! CairnDB's relay as a program (`spec/sync.md` sections 4 and 10): the relay's logic
//! (`cairndb-relay`) served over HTTP and WebSocket, with its store in one SQLite file.
//!
//! - `config`: [`Config`], read from environment variables; `network`: the networks of the
//!   trusted proxies.
//! - `sqlite`: `SqliteStore`, the store on disk.
//! - `actor`: the relay's own thread, which owns the relay and its store and takes requests
//!   one at a time.
//! - `http`: the endpoints of section 4.1, which turn requests into commands to that thread:
//!   the WebSocket (`http::socket`), the blob requests (`http::blobs`), the limits per client
//!   address (`http::limits`) and the time limit on writing an answer (`http::write_deadline`).

mod actor;
mod config;
mod http;
mod network;
mod sqlite;

use std::sync::Arc;

use cairndb_relay::{Access, Closed, Open, Relay};

pub use config::Config;
use sqlite::SqliteStore;

/// Runs the relay that `config` describes until the process is asked to stop (SIGTERM or
/// SIGINT, Ctrl+C on Windows): then it says `goodbye` to every WebSocket, closes the store and
/// returns.
///
/// # Errors
///
/// A message when the store cannot be opened or the address cannot be listened on.
pub async fn run(config: Config) -> Result<(), String> {
    if config.admission_open {
        serve(config, Open).await
    } else {
        serve(config, Closed).await
    }
}

async fn serve<A: Access + Send + 'static>(config: Config, access: A) -> Result<(), String> {
    let store = SqliteStore::open(&config.store)
        .map_err(|e| format!("the store {}: {e}", config.store.display()))?;
    // The memory for bytes in flight, shared by the requests read and the large replies.
    let memory = Arc::new(tokio::sync::Semaphore::new(config.buffer_bytes));
    let relay = Relay::with_access(config.settings.clone(), store, access);
    let commands = actor::start(relay, memory.clone());
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|e| format!("listening on {}: {e}", config.listen))?;
    http::serve(listener, commands, memory, &config, stop_signal()).await;
    Ok(())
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
