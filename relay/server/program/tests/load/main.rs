//! Load test: the relay program with hundreds or thousands of real connections, each a device
//! that logs in, stays, writes and fetches as devices do. It prints what it measured: the relay's
//! memory for each connection, its processor time, the time to log in, and the time a write takes
//! to reach the other devices, while all is quiet, at the connection limit, beside a client that
//! reads nothing or asks without end, and after a restart. The relay is a process of its own on
//! this computer, and so are all its devices together: what they cost is printed apart.
//!
//! Ignored in normal test runs. Run it with `scripts/relay-load.sh`, or one part of it with
//! `cargo test --release -p cairndb-relay-server --test load <name> -- --ignored --nocapture`.
//! `CAIRNDB_LOAD_CONNECTIONS` changes how many devices connect. Each part ends after
//! [`HARD_END`] at the latest, and its relay with it.

#[path = "../common/mod.rs"]
mod common;
mod devices;
mod socket;
mod usage;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cairndb_sync::batch::Header;
use cairndb_sync::protocol::{Body, Outcome};
use tokio::sync::Semaphore;

use common::batches::{ask_for_batches, fetch, store_batches};
use common::{Folder, RelayProcess, SYNC_ID, free_port, log_in_again, logged_in_as_a, request};
use devices::{Device, Seen, database};
use socket::ADDRESS_HEADER;
use usage::Usage;

/// How many devices connect, unless `CAIRNDB_LOAD_CONNECTIONS` says otherwise.
const CONNECTIONS: usize = 200;
/// How many connect before the others, to compare with.
const FEW: usize = 50;
/// How long one part may take.
const HARD_END: Duration = Duration::from_secs(170);
/// How many devices log in at the same time while the load is built up.
const AT_ONCE: u32 = 64;
/// The most writes of one measurement, and the time between two of them.
const WRITES: usize = 100;
const BETWEEN_WRITES: Duration = Duration::from_millis(50);
/// The relay tells a device of new writes once in this time at most.
const PUSH_INTERVAL: Duration = Duration::from_secs(1);
/// How long the last writes have to reach the other devices.
const ARRIVE: Duration = Duration::from_secs(30);
/// How long the relay is watched while the devices only keep their connections.
const IDLE: Duration = Duration::from_secs(30);

#[test]
#[ignore = "a measurement: run with scripts/relay-load.sh"]
fn quiet_connections_and_a_few_writes() {
    measure(async {
        let mut load = Load::start(&[]);
        let empty = load.relay_usage().await;
        load.connect(FEW.min(connections() / 2)).await;
        load.writes("a write, few connections").await;

        load.connect(connections()).await;
        let full = load.relay_usage().await;
        load.print_memory("logged in", &empty, &full);
        tokio::time::sleep(IDLE).await;
        let idle = load.relay_usage().await;
        let per_cent = idle.per_cent_since(&full);
        println!("relay's processor while quiet: {per_cent:.1} % of a core");
        load.print_memory("after the quiet time", &empty, &idle);

        load.writes("a write, every connection").await;
        let busy = load.relay_usage().await;
        let per_cent = busy.per_cent_since(&idle);
        println!("relay's processor with these writes: {per_cent:.1} % of a core");
        load.print_memory("after the writes", &empty, &busy);
        let own = Usage::of(std::process::id()).await;
        println!(
            "the devices themselves: {} MiB, {:.0} s of processor time",
            own.memory >> 20,
            own.processor.as_secs_f64()
        );
    });
}

#[test]
#[ignore = "a measurement: run with scripts/relay-load.sh"]
fn every_device_reconnects_after_a_restart() {
    measure(async {
        let mut load = Load::start(&[]);
        load.connect(connections()).await;
        let all = load.seen.online.load(Ordering::Relaxed);

        let stopping = Instant::now();
        load.stop_relay();
        load.wait_until("every device is disconnected", |seen| {
            seen.online.load(Ordering::Relaxed) == 0
        })
        .await;
        println!(
            "relay stopped, every device noticed: {}",
            ms(stopping.elapsed())
        );
        load.seen.not_opened.store(0, Ordering::Relaxed);
        let starting = Instant::now();
        load.start_relay();
        println!("relay answers again: {}", ms(starting.elapsed()));
        for (name, share) in [("half", all / 2), ("99 %", all * 99 / 100), ("all", all)] {
            load.wait_until("the devices are back", |seen| {
                seen.online.load(Ordering::Relaxed) >= share
            })
            .await;
            println!("{name} logged in again: {}", ms(starting.elapsed()));
        }
        let after = load.relay_usage().await;
        println!(
            "relay's processor time since its start: {}",
            ms(after.processor)
        );
        print_times("a login after the restart", load.seen.take_logins());
        load.print_failures();
        load.writes("a write after the restart").await;
    });
}

#[test]
#[ignore = "a measurement: run with scripts/relay-load.sh"]
fn more_devices_than_the_connection_limit() {
    measure(async {
        let most = connections() * 4 / 5;
        let mut load = Load::start(&[("CAIRNDB_RELAY_MAX_CONNECTIONS", &most.to_string())]);
        load.connect(most).await;
        let inside = load.seen.online.load(Ordering::Relaxed);
        println!("{inside} devices logged in, {most} connections allowed");
        load.writes("a write below the limit").await;

        // Their first devices only: what each is to do is to come in, not to sync.
        let newcomers: Vec<Vec<Device>> = (0..connections() - most)
            .map(|_| load.new_database(1))
            .collect();
        let turns = Arc::new(Semaphore::new(newcomers.len()));
        for newcomer in &newcomers {
            newcomer[0].start(turns.clone().try_acquire_owned().unwrap());
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        let online = load.seen.online.load(Ordering::Relaxed);
        println!("{} more came: {online} are logged in", newcomers.len());
        load.print_failures();
        let asked = Instant::now();
        let health = std::process::Command::new(env!("CARGO_BIN_EXE_cairndb-relay"))
            .arg("health")
            .env("CAIRNDB_RELAY_LISTEN", format!("127.0.0.1:{}", load.port))
            .status();
        let answered = health.unwrap().success();
        println!(
            "health check: answered {answered} after {}",
            ms(asked.elapsed())
        );
        load.writes("a write at the limit").await;

        let leaving = load.databases.len() / 2;
        let left: usize = load.databases.drain(..leaving).map(|db| db.len()).sum();
        let gone = Instant::now();
        load.seen.take_logins();
        let expected = newcomers.len().min(left);
        load.wait_until("the newcomers are in", |seen| seen.logins() >= expected)
            .await;
        println!(
            "{left} left; {expected} newcomers in after {}",
            ms(gone.elapsed())
        );
        load.print_failures();
    });
}

#[test]
#[ignore = "a measurement: run with scripts/relay-load.sh"]
fn a_client_that_reads_nothing_and_clients_that_ask_without_end() {
    measure(async {
        let mut load = Load::start(&[]);
        load.connect(connections()).await;
        load.writes("a write, nothing beside it").await;

        let port = load.port;
        let (mut slow, _token, keys) = logged_in_as_a(port);
        store_batches(&mut slow);
        ask_for_batches(&mut slow, 100);
        load.writes("a write beside a client that reads none of 100 replies of 4 MiB")
            .await;
        drop(slow);

        // Ten logins a minute are all an address may make: these are used again.
        let sockets: Vec<_> = (0..8).map(|_| log_in_again(port, &keys).0).collect();
        let sockets: Vec<_> = sockets
            .into_iter()
            .map(|socket| Arc::new(Mutex::new(socket)))
            .collect();
        let socket = sockets[0].clone();
        let puts: Ask =
            Box::new(move |number| stored(&request(&mut socket.lock().unwrap(), 1, put(number))));
        let puts = Busy::start(&load, vec![puts]).await;
        load.writes("a write beside a client that stores without end")
            .await;
        puts.stop(&load, "batches stored").await;

        for clients in [1, 4, 8] {
            let asking = sockets[..clients].iter().cloned().map(|socket| {
                let ask: Ask = Box::new(move |_| {
                    let reply = request(&mut socket.lock().unwrap(), 1, fetch());
                    matches!(reply, Body::Batches { .. })
                });
                ask
            });
            let fetches = Busy::start(&load, asking.collect()).await;
            let name = format!("a write beside {clients} fetching 4 MiB without end");
            load.writes(&name).await;
            fetches.stop(&load, "fetches of 4 MiB").await;
        }
        load.print_failures();
    });
}

#[test]
#[ignore = "a measurement: run with scripts/relay-load.sh"]
fn most_devices_leave_at_once() {
    measure(async {
        let mut load = Load::start(&[]);
        load.connect(connections()).await;
        load.writes("a write, before they leave").await;
        let staying = load.databases.len() / 5;
        let before = load.relay_usage().await;
        let left: usize = load.databases.drain(staying..).map(|db| db.len()).sum();
        println!("{left} devices leave");
        load.writes("a write while they leave").await;
        let after = load.relay_usage().await;
        let used = after.processor.saturating_sub(before.processor);
        println!("relay's processor time meanwhile: {}", ms(used));
        println!("relay's memory after: {} MiB", after.memory >> 20);
    });
}

/// How many devices connect in this run.
fn connections() -> usize {
    std::env::var("CAIRNDB_LOAD_CONNECTIONS").map_or(CONNECTIONS, |text| {
        text.parse().expect("CAIRNDB_LOAD_CONNECTIONS: a number")
    })
}

/// Runs one part, for [`HARD_END`] at most. Its relay is stopped when it ends, however it ends.
fn measure(part: impl Future<Output = ()>) {
    let built = if cfg!(debug_assertions) {
        "a debug build: its numbers say nothing"
    } else {
        "a release build"
    };
    println!("{} connections, {built}", connections());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ended = runtime.block_on(async { tokio::time::timeout(HARD_END, part).await });
    runtime.shutdown_background();
    assert!(ended.is_ok(), "stopped: it took longer than {HARD_END:?}");
}

/// A relay and its devices.
struct Load {
    /// None while the relay is stopped. Before the folder, so that it is stopped first.
    relay: Option<RelayProcess>,
    folder: Folder,
    port: u16,
    variables: Vec<(String, String)>,
    databases: Vec<Vec<Device>>,
    /// The devices made so far.
    made: u32,
    /// The writes made so far, which says whose turn is next.
    written: usize,
    seen: Arc<Seen>,
}

impl Load {
    /// A relay with the environment `variables`, and no device yet.
    fn start(variables: &[(&str, &str)]) -> Self {
        let mut load = Self {
            relay: None,
            folder: Folder::new("load"),
            port: free_port(),
            variables: variables
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            databases: Vec::new(),
            made: 0,
            written: 0,
            seen: Arc::default(),
        };
        load.start_relay();
        load
    }

    fn start_relay(&mut self) {
        // Each device has an address of its own, given as a proxy gives it: so the limits per
        // address stay as they are.
        let mut variables = vec![("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", ADDRESS_HEADER)];
        variables.extend(self.variables.iter().map(|(n, v)| (n.as_str(), v.as_str())));
        let store = self.folder.0.join("relay.sqlite3");
        self.relay = Some(RelayProcess::start_with(self.port, &store, &variables));
    }

    /// Stops the relay: asked to where the system can (it says `goodbye`), otherwise at once.
    fn stop_relay(&mut self) {
        let relay = self.relay.take();
        #[cfg(unix)]
        if let Some(mut relay) = relay {
            let id = relay.id().to_string();
            let asked = std::process::Command::new("kill")
                .args(["-TERM", &id])
                .status();
            assert!(asked.unwrap().success());
            let ended = relay.wait_for_exit(Duration::from_secs(20));
            assert!(ended.is_some_and(|status| status.success()), "{ended:?}");
        }
        #[cfg(not(unix))]
        drop(relay);
    }

    async fn relay_usage(&self) -> Usage {
        Usage::of(self.relay.as_ref().expect("it runs").id()).await
    }

    /// Makes a database of `size` devices, not started yet.
    fn new_database(&mut self, size: usize) -> Vec<Device> {
        let devices = database(size, self.made, self.port, &self.seen);
        self.made += u32::try_from(size).unwrap();
        devices
    }

    /// Adds databases of 2 to 5 devices until `count` devices in all are logged in, and prints
    /// how long the logins took. The first device of each logs in first, as it creates the
    /// database; its login is not counted.
    async fn connect(&mut self, count: usize) {
        let first_new = self.databases.len();
        for size in (2..=5).cycle() {
            let left = count.saturating_sub(self.made as usize);
            if left == 0 {
                break;
            }
            // A last device alone would have no other to write to.
            let size = if left <= size + 1 { left } else { size };
            let devices = self.new_database(size);
            self.databases.push(devices);
        }
        let turns = Arc::new(Semaphore::new(AT_ONCE as usize));
        let started = Instant::now();
        for devices in &self.databases[first_new..] {
            devices[0].start(turns.clone().acquire_owned().await.unwrap());
        }
        drop(turns.acquire_many(AT_ONCE).await.unwrap());
        self.seen.take_logins();
        for device in self.databases[first_new..].iter().flat_map(|db| &db[1..]) {
            device.start(turns.clone().acquire_owned().await.unwrap());
        }
        drop(turns.acquire_many(AT_ONCE).await.unwrap());
        println!(
            "{} devices of {} databases are connected; the new ones took {}",
            self.made,
            self.databases.len(),
            ms(started.elapsed())
        );
        print_times("a login, 64 at a time", self.seen.take_logins());
    }

    /// Makes a write in each database, in [`WRITES`] of them at most, and prints how long they took
    /// to reach the other devices. No database has two in a second: the relay tells a device of new
    /// writes once a second at most, and the second write would wait for that.
    async fn writes(&mut self, name: &str) {
        self.seen.take_arrivals();
        let mut expected = 0;
        let mut clock = tokio::time::interval(BETWEEN_WRITES);
        for _ in 0..WRITES.min(self.databases.len()) {
            clock.tick().await;
            let round = self.written / self.databases.len();
            let devices = &self.databases[self.written % self.databases.len()];
            devices[round % devices.len()].write();
            expected += devices.len() - 1;
            self.written += 1;
        }
        let last = Instant::now();
        while self.seen.arrivals() < expected && last.elapsed() < ARRIVE {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let arrivals = self.seen.take_arrivals();
        let missing = expected.saturating_sub(arrivals.len());
        print_times(name, arrivals);
        if missing > 0 {
            println!("  {missing} did not arrive within {ARRIVE:?}");
        }
        tokio::time::sleep(PUSH_INTERVAL).await;
    }

    /// Waits until `done`; the hard end stops it.
    async fn wait_until(&self, what: &str, done: impl Fn(&Seen) -> bool) {
        let mut told = Instant::now();
        while !done(&self.seen) {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if told.elapsed() >= Duration::from_secs(10) {
                told = Instant::now();
                let online = self.seen.online.load(Ordering::Relaxed);
                println!("  waiting until {what}: {online} are logged in");
            }
        }
    }

    fn print_memory(&self, when: &str, empty: &Usage, now: &Usage) {
        let online = self.seen.online.load(Ordering::Relaxed);
        println!(
            "relay's memory {when}: {:.1} MiB, {:.1} KiB for each of {online} connections; \
             {} handles",
            mib(now.memory),
            mib(now.memory.saturating_sub(empty.memory)) * 1024.0 / count(online),
            now.handles
        );
    }

    fn print_failures(&self) {
        println!(
            "connections not opened: {} (the last: {}); closed: {}",
            self.seen.not_opened.load(Ordering::Relaxed),
            self.seen.why_not.lock().unwrap(),
            self.seen.closed.load(Ordering::Relaxed)
        );
    }
}

/// One request and its reply, given a number that rises by one each time; whether the relay did
/// what was asked.
type Ask = Box<dyn FnMut(u64) -> bool + Send>;

/// Clients that send their next request as soon as the last is answered, each on a thread.
struct Busy {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicU64>,
    /// The replies that were refusals.
    refused: Arc<AtomicU64>,
    before: Usage,
    started: Instant,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Busy {
    async fn start(load: &Load, clients: Vec<Ask>) -> Self {
        let before = load.relay_usage().await;
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicU64::new(0));
        let refused = Arc::new(AtomicU64::new(0));
        let threads = clients.into_iter().map(|mut ask| {
            let (stop, done, refused) = (stop.clone(), done.clone(), refused.clone());
            std::thread::spawn(move || {
                let mut number = 0;
                while !stop.load(Ordering::Relaxed) {
                    if ask(number) {
                        number += 1;
                        done.fetch_add(1, Ordering::Relaxed);
                    } else {
                        refused.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        });
        Self {
            threads: threads.collect(),
            stop,
            done,
            refused,
            before,
            started: Instant::now(),
        }
    }

    /// Stops them, and prints how much they did and what the relay used meanwhile.
    async fn stop(self, load: &Load, what: &str) {
        let after = load.relay_usage().await;
        self.stop.store(true, Ordering::Relaxed);
        let done = self.done.load(Ordering::Relaxed);
        let rate = count(usize::try_from(done).unwrap()) / self.started.elapsed().as_secs_f64();
        println!(
            "  meanwhile {done} {what}, {rate:.0} a second, and {} refused; relay's processor \
             {:.0} % of a core, its memory {:.0} MiB",
            self.refused.load(Ordering::Relaxed),
            after.per_cent_since(&self.before),
            mib(after.memory)
        );
        for thread in self.threads {
            thread.join().unwrap();
        }
    }
}

/// A `putBatches` of A's next batch after those of `store_batches`, 4 KiB as the smallest real
/// ones.
fn put(number: u64) -> Body {
    let header = Header {
        suite: 1,
        sync_id: SYNC_ID,
        device_id: [1; 16],
        number: 6 + number,
        epoch: 1,
    };
    let mut batch = header.to_bytes().to_vec();
    batch.resize(4 << 10, 7);
    Body::PutBatches {
        sync_id: SYNC_ID,
        batches: vec![batch],
    }
}

/// Whether the relay stored the batch of [`put`]; past the device's rate it does not.
fn stored(reply: &Body) -> bool {
    matches!(reply, Body::Results { results } if matches!(results[..], [Outcome { code: 0, .. }]))
}

/// Prints the median, the 99th percentile and the longest of `times`.
fn print_times(name: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    let Some(longest) = times.last() else {
        println!("{name}: none");
        return;
    };
    println!(
        "{name}: median {}, 99 % within {}, longest {} ({} times)",
        ms(times[times.len() / 2]),
        ms(times[times.len() * 99 / 100]),
        ms(*longest),
        times.len()
    );
}

fn ms(time: Duration) -> String {
    format!("{:.1} ms", time.as_secs_f64() * 1_000.0)
}

fn mib(bytes: u64) -> f64 {
    count(usize::try_from(bytes >> 10).unwrap()) / 1024.0
}

/// A count as a number to divide by; none is over four thousand million.
fn count(n: usize) -> f64 {
    u32::try_from(n).map_or(f64::INFINITY, f64::from)
}
