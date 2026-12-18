//! `cairndb-relay`: runs the relay that the environment variables describe (see the crate's
//! README).

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let config = match cairndb_relay_server::Config::from_variables(|name| std::env::var(name).ok())
    {
        Ok(config) => config,
        Err(error) => {
            eprintln!("cairndb-relay: {error}");
            return std::process::ExitCode::from(2);
        }
    };
    eprintln!(
        "cairndb-relay: {} on {}, store {}",
        config.settings.origin,
        config.listen,
        config.store.display()
    );
    for warning in config.warnings() {
        eprintln!("cairndb-relay: warning: {warning}");
    }
    match cairndb_relay_server::run(config).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cairndb-relay: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
