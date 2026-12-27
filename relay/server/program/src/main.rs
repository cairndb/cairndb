//! `cairndb-relay`: runs the relay that the environment variables describe (see the crate's
//! README). `cairndb-relay health` instead asks the relay running on this host whether it
//! answers, for a container's health check.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

/// How long `health` waits for the relay.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("health") {
        return health();
    }
    let config = match cairndb_relay_server::Config::from_variables(|name| std::env::var(name).ok())
    {
        Ok(config) => config,
        Err(error) => {
            eprintln!("cairndb-relay: {error}");
            return ExitCode::from(2);
        }
    };
    forget_keys();
    eprintln!(
        "cairndb-relay: {} on {}, store {}",
        config.settings.origin,
        config.listen,
        config.store.display()
    );
    for warning in config.warnings() {
        eprintln!("cairndb-relay: warning: {warning}");
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cairndb-relay: starting the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match run_and_end(runtime, cairndb_relay_server::run(config)) {
        Ok(()) => {
            eprintln!("cairndb-relay: stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cairndb-relay: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs `work` and ends `runtime` without waiting for its other threads: one may be reading from
/// an object storage that does not answer.
fn run_and_end<T>(runtime: tokio::runtime::Runtime, work: impl Future<Output = T>) -> T {
    let done = runtime.block_on(work);
    runtime.shutdown_background();
    done
}

/// Removes the variables that hold keys from the process's environment once they are read, so
/// that programs the relay starts do not inherit the keys and nothing in it reads them again.
/// The system keeps the environment the process started with: on Linux, whoever may read
/// `/proc/<pid>/environ` (the same user, or root) still sees the keys there. The key files
/// (such as `CAIRNDB_RELAY_ADMISSION_KEYS_FILE`) keep them out of it.
#[allow(
    unsafe_code,
    reason = "removing a variable from the environment, before any other thread runs"
)]
fn forget_keys() {
    for name in [
        "CAIRNDB_RELAY_ADMISSION_KEYS",
        "CAIRNDB_RELAY_ACCOUNT_KEYS",
        "CAIRNDB_RELAY_S3_SECRET",
    ] {
        if std::env::var_os(name).is_some() {
            // SAFETY: called from `main` before the runtime or any other thread is started, so
            // no other thread can be reading or writing the environment at the same time.
            unsafe { std::env::remove_var(name) };
        }
    }
}

/// `GET /v1/health` on the address in `CAIRNDB_RELAY_LISTEN` (this host's own when it listens
/// on every address): success when the relay answers `ok`.
fn health() -> ExitCode {
    let listen = std::env::var("CAIRNDB_RELAY_LISTEN").ok();
    let mut address: SocketAddr = listen
        .as_deref()
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 8080)));
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let answered = || -> std::io::Result<bool> {
        let mut stream = TcpStream::connect_timeout(&address, HEALTH_TIMEOUT)?;
        stream.set_read_timeout(Some(HEALTH_TIMEOUT))?;
        stream.set_write_timeout(Some(HEALTH_TIMEOUT))?;
        stream.write_all(
            b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )?;
        let mut response = Vec::new();
        stream.take(4096).read_to_end(&mut response)?;
        Ok(response.starts_with(b"HTTP/1.1 200") && response.ends_with(b"ok"))
    };
    match answered() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => {
            eprintln!("cairndb-relay health: {address} did not answer ok");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("cairndb-relay health: {address}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn the_program_ends_while_a_storage_is_silent() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let started = Instant::now();
        run_and_end(runtime, async {
            let (reading, begun) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                reading.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(20));
            });
            begun.await.unwrap();
        });
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
