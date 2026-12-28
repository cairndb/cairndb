//! An object storage for the tests, in this process: it keeps objects in memory, checks what each
//! `PUT` says of its bytes, and does on command what a real one does on a bad day.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// What the storage does with the requests of one method.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// Refuses with this status and error code.
    Refuse(u16, &'static str),
    /// Reads the request and never answers.
    Silent,
    /// Does what is asked, and never answers.
    DoneButSilent,
    /// Answers with half the bytes, then closes.
    CutShort,
    /// Does what is asked after this time.
    Late(Duration),
    /// Answers 4 KiB of the bytes ten times a second.
    Trickle,
}

#[derive(Default)]
struct State {
    objects: BTreeMap<String, Vec<u8>>,
    faults: HashMap<&'static str, Fault>,
    /// The methods and paths of the requests, as they came.
    requests: Vec<String>,
    /// The answers that trickled to their end.
    trickled: usize,
}

pub struct Storage {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl Storage {
    pub fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        // The threads end with the test's process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                std::thread::spawn(move || answer(stream, &state));
            }
        });
        Self { port, state }
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn set(&self, method: &'static str, fault: Fault) {
        self.state.lock().unwrap().faults.insert(method, fault);
    }

    pub fn mend(&self) {
        self.state.lock().unwrap().faults.clear();
    }

    pub fn objects(&self) -> BTreeMap<String, Vec<u8>> {
        self.state.lock().unwrap().objects.clone()
    }

    /// Changes an object's bytes, or takes it away, behind the relay's back.
    pub fn replace(&self, path: &str, bytes: Option<&[u8]>) {
        let objects = &mut self.state.lock().unwrap().objects;
        match bytes {
            Some(bytes) => objects.insert(path.to_owned(), bytes.to_vec()),
            None => objects.remove(path),
        };
    }

    /// How many requests of `method` came.
    pub fn count(&self, method: &str) -> usize {
        let state = self.state.lock().unwrap();
        state
            .requests
            .iter()
            .filter(|r| r.starts_with(method))
            .count()
    }

    /// How many answers of [`Fault::Trickle`] went out to their last byte.
    pub fn trickled(&self) -> usize {
        self.state.lock().unwrap().trickled
    }

    /// Waits until `done` is true of the objects.
    pub fn wait(&self, what: &str, done: impl Fn(&BTreeMap<String, Vec<u8>>) -> bool) {
        wait_until(what, || done(&self.objects()));
    }
}

pub fn wait_until(what: &str, done: impl Fn() -> bool) {
    wait_every(Duration::from_millis(20), what, done);
}

/// Waits until `read`, which asks the relay for up to six downloads each time, says that they came
/// from the storage: no faster than the relay takes requests from one address for long.
pub fn wait_for_reads(read: impl Fn() -> bool) {
    wait_every(Duration::from_millis(300), "read from there", read);
}

fn wait_every(pause: Duration, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(pause);
    }
}

/// One request on a connection, which then closes.
fn answer(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim().split_once(": ") else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.to_owned());
    }
    let mut words = first.split(' ');
    let (method, path) = (words.next().unwrap(), words.next().unwrap().to_owned());
    state
        .lock()
        .unwrap()
        .requests
        .push(format!("{method} {path}"));
    let length = headers
        .get("content-length")
        .map_or(0, |l| l.parse().unwrap());
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let mut stream = reader.into_inner();
    let fault = state.lock().unwrap().faults.get(method).copied();
    let silent = || std::thread::sleep(Duration::from_secs(3_600));
    match fault {
        Some(Fault::Refuse(status, code)) => {
            let body = format!("<Error><Code>{code}</Code><Message>No.</Message></Error>");
            respond(&mut stream, status, "", body.as_bytes(), body.len());
            return;
        }
        Some(Fault::Silent) => return silent(),
        Some(Fault::Late(time)) => std::thread::sleep(time),
        _ => {}
    }
    let signed = headers["authorization"].starts_with("AWS4-HMAC-SHA256 Credential=test-key/");
    assert!(signed, "{headers:?}");
    let hash = Sha256::digest(&body)
        .iter()
        .fold(String::new(), |text, b| format!("{text}{b:02x}"));
    assert_eq!(headers["x-amz-content-sha256"], hash);
    let found = state.lock().unwrap().objects.get(&path).cloned();
    let (status, extra, bytes) = match (method, found) {
        ("PUT", _) => {
            state.lock().unwrap().objects.insert(path, body);
            (200, String::new(), Vec::new())
        }
        ("DELETE", _) => {
            state.lock().unwrap().objects.remove(&path);
            (204, String::new(), Vec::new())
        }
        (_, None) => (404, String::new(), b"<Code>NoSuchKey</Code>".to_vec()),
        ("GET", Some(object)) => {
            let (start, last) = headers["range"]["bytes=".len()..].split_once('-').unwrap();
            let start: usize = start.parse().unwrap();
            let last = last.parse::<usize>().unwrap().min(object.len() - 1);
            let range = format!("Content-Range: bytes {start}-{last}/{}\r\n", object.len());
            (206, range, object[start..=last].to_vec())
        }
        (_, Some(object)) => (200, String::new(), object),
    };
    match fault {
        Some(Fault::DoneButSilent) => silent(),
        Some(Fault::Trickle) => {
            respond(&mut stream, status, &extra, &[], bytes.len());
            for piece in bytes.chunks(4 << 10) {
                if stream.write_all(piece).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            state.lock().unwrap().trickled += 1;
        }
        Some(Fault::CutShort) => {
            let half = &bytes[..bytes.len() / 2];
            respond(&mut stream, status, &extra, half, bytes.len());
        }
        _ if method == "HEAD" => respond(&mut stream, status, &extra, &[], bytes.len()),
        _ => respond(&mut stream, status, &extra, &bytes, bytes.len()),
    }
}

fn respond(stream: &mut TcpStream, status: u16, headers: &str, body: &[u8], length: usize) {
    let head = format!(
        "HTTP/1.1 {status} x\r\n{headers}Content-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}
