//! CairnDB's relay as a program (`spec/sync.md` sections 4 and 10): the relay's logic
//! (`cairndb-relay`) served over HTTP and WebSocket, with its store in one SQLite file.
//!
//! - `config`: [`Config`], read from environment variables.
//! - `sqlite`: `SqliteStore`, the store on disk.
//! - `actor`: the relay's own thread, which owns the relay and its store and takes requests
//!   one at a time.
//! - `http`: the endpoints of section 4.1, which turn requests into commands to that thread.

mod actor;
mod config;
mod http;
mod sqlite;

use cairndb_relay::{Access, Closed, Open, Relay};

pub use config::Config;
use sqlite::SqliteStore;

/// Runs the relay that `config` describes until the process ends.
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
    let commands = actor::start(Relay::with_access(config.settings, store, access));
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|e| format!("listening on {}: {e}", config.listen))?;
    http::serve(listener, commands, config.client_address_header).await;
    Ok(())
}
