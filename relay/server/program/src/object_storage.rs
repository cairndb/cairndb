//! [`ObjectStorage`]: the operator's S3-compatible object storage, which holds attachment content
//! once the relay's thread has it moved there (`object_mover`). Four requests: `PUT` and `HEAD` of
//! a whole object, `GET` of a range, and `DELETE`, each signed (`signature`) and with a limit on
//! its time and on what is read of its answer.
//!
//! What fails is told in words for the operator's log, never with the secret, a signature or an
//! object's name.

mod settings;
mod signature;

use std::fmt::Write as _;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use ureq::http::{Response, header};
use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body, SendBody};

use crate::log::Trouble;
use signature::{Secret, Signed, sign};

pub(crate) use settings::ObjectStorageConfig;

/// The largest object S3-compatible storage takes in one request.
pub(crate) const MAX_OBJECT_BYTES: u64 = 5 << 30;
/// The most a download answers of a blob that an object holds: what a device asks for at a time.
pub(crate) const MOVED_READ: usize = 1 << 20;
/// How long connecting may take, with TLS.
const CONNECT_TIME: Duration = Duration::from_secs(10);
/// How long the storage may take to begin its answer once it has an upload, or to take more of it.
const ANSWER_TIME: Duration = Duration::from_secs(60);
/// The whole time of a request, but for an upload, which has as long again for each part of its
/// bytes. A read holds memory for transfers meanwhile; a device asks for 1 MiB at a time, and waits
/// five minutes for it by default.
const REQUEST_TIME: Duration = Duration::from_secs(30);
/// The bytes a second an upload must reach on average, past [`ANSWER_TIME`].
const LEAST_UPLOAD_RATE: u64 = 16 << 10;
/// The most read of the answer to a refused request, for its error code.
const MOST_OF_A_REFUSAL: u64 = 16 << 10;
/// How long no read is tried after one that got no answer in its time, or no connection: each
/// more would hold its place for [`REQUEST_TIME`] too.
const DOWN_TIME: Duration = Duration::from_secs(10);
/// The most read of an object at once: between two of these a read whose client has gone ends.
const PIECE: usize = 64 << 10;

/// Why the storage did not do what was asked.
#[derive(Debug)]
pub(crate) enum StorageError {
    /// It cannot be reached, is too slow, or says that it cannot serve now.
    Unavailable(String),
    /// It refused, or sent something other than what was asked.
    Failed(String),
    /// It does not have the object, or one of another length: the attachment's bytes are gone.
    Gone(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(text) | Self::Failed(text) | Self::Gone(text) => f.write_str(text),
        }
    }
}

/// The object storage. Its requests block: they are made on the mover's thread and on those for
/// blocking work, never on the relay's.
pub(crate) struct ObjectStorage {
    config: ObjectStorageConfig,
    agent: Agent,
    /// [`REQUEST_TIME`], or less in tests.
    request_time: Duration,
    /// Until when no read is tried.
    down_until: Mutex<Option<Instant>>,
    trouble: Trouble,
    gone: Trouble,
}

impl ObjectStorage {
    /// The storage that `config` describes. No request is made: the relay starts and serves what
    /// its store holds while the storage is down.
    ///
    /// # Errors
    ///
    /// A message when this system has no certificates to check the storage's with.
    pub(crate) fn new(config: ObjectStorageConfig) -> Result<Self, String> {
        let mut agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            // Not what variables such as `HTTP_PROXY` name.
            .proxy(None)
            .user_agent("cairndb-relay")
            .timeout_connect(Some(CONNECT_TIME))
            .timeout_recv_response(Some(ANSWER_TIME))
            .timeout_per_write(Some(ANSWER_TIME));
        if config.endpoint.starts_with("https://") {
            agent = agent.https_only(true).tls_config(tls()?);
        }
        Ok(Self {
            agent: agent.build().new_agent(),
            config,
            request_time: REQUEST_TIME,
            down_until: Mutex::new(None),
            trouble: Trouble::default(),
            gone: Trouble::default(),
        })
    }

    /// Stores `content`, `size` bytes whose SHA-256 is `hash`, as `object`, and asks the storage
    /// how much it holds: `Ok` once that is all of it. The hash is signed with the request, so the
    /// storage refuses other bytes.
    pub(crate) fn put(
        &self,
        object: &str,
        content: &mut dyn Read,
        size: u64,
        hash: &[u8; 32],
    ) -> Result<(), StorageError> {
        let signed = self.sign("PUT", object, None, hash);
        let time = ANSWER_TIME + Duration::from_secs(size / LEAST_UPLOAD_RATE);
        let mut request = self
            .agent
            .put(self.url(object))
            .header(header::CONTENT_LENGTH, size)
            .config()
            .timeout_global(Some(time))
            .build();
        for (name, value) in signed.headers() {
            request = request.header(name, value);
        }
        let mut answer = request
            .send(SendBody::from_reader(content))
            .map_err(|e| unreachable("PUT", &e))?;
        if !answer.status().is_success() {
            return Err(refused("PUT", &mut answer).0);
        }
        // Read to its end, so that the connection serves the next request.
        let _ = answer
            .body_mut()
            .with_config()
            .limit(MOST_OF_A_REFUSAL)
            .read_to_vec();
        let mut answer = self.ask("HEAD", object, None)?;
        if !answer.status().is_success() {
            return Err(refused("HEAD", &mut answer).0);
        }
        let holds = answer
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
        if holds != Some(size) {
            return Err(StorageError::Failed(
                "HEAD: the object is not as long as what was stored".to_owned(),
            ));
        }
        Ok(())
    }

    /// Whether a read just got no answer: the next would most likely wait for nothing as well.
    pub(crate) fn is_down(&self) -> bool {
        let until = self
            .down_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        until.is_some_and(|until| Instant::now() < until)
    }

    /// The `length` bytes, at least one, from `start` of `object`, a blob of `size` bytes: exactly
    /// those or an error. `None` once `wanted` says that nobody waits for them any more.
    pub(crate) fn get(
        &self,
        object: &str,
        start: u64,
        length: usize,
        size: u64,
        wanted: impl Fn() -> bool,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let last = start + length as u64 - 1;
        let mut answer = self
            .ask("GET", object, Some(format!("bytes={start}-{last}")))
            .inspect_err(|_| self.set_down())?;
        let whole = start == 0 && length as u64 == size;
        match answer.status().as_u16() {
            206 => {
                let range = answer.headers().get(header::CONTENT_RANGE);
                let range = range.and_then(|range| range.to_str().ok()).unwrap_or("");
                if range != format!("bytes {start}-{last}/{size}") {
                    return Err(other_range(range, size));
                }
            }
            // The whole object, which only a request for all of it may take.
            200 if whole => {}
            200 => {
                return Err(StorageError::Failed(
                    "GET: the storage sent the whole object, not the range asked".to_owned(),
                ));
            }
            // The range starts past the object's end.
            416 => return Err(other_length()),
            _ => {
                return Err(match refused("GET", &mut answer) {
                    (error, Some(code)) if code == "NoSuchKey" => {
                        StorageError::Gone(error.to_string())
                    }
                    (error, _) => error,
                });
            }
        }
        // One byte more than asked shows an object that is too long.
        let mut bytes = Vec::with_capacity(length + 1);
        let mut body = answer.body_mut().as_reader();
        loop {
            if !wanted() {
                return Ok(None);
            }
            let piece = PIECE.min(length + 1 - bytes.len());
            let read = body
                .by_ref()
                .take(piece as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| self.cut_short(e))?;
            if read < piece || bytes.len() > length {
                break;
            }
        }
        if bytes.len() != length {
            return Err(StorageError::Failed(
                "GET: the storage sent another length than it said".to_owned(),
            ));
        }
        Ok(Some(bytes))
    }

    /// An answer that ended before its last byte.
    fn cut_short(&self, error: std::io::Error) -> StorageError {
        let error = ureq::Error::from(error);
        if matches!(error, ureq::Error::Timeout(_)) {
            self.set_down();
        }
        unreachable("GET", &error)
    }

    fn set_down(&self) {
        let mut until = self
            .down_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *until = Some(Instant::now() + DOWN_TIME);
    }

    /// Deletes `object`: `Ok` too when the storage does not have it.
    pub(crate) fn delete(&self, object: &str) -> Result<(), StorageError> {
        let mut answer = self.ask("DELETE", object, None)?;
        if answer.status().is_success() {
            return Ok(());
        }
        // 404 may also say that there is no such bucket: then nothing was deleted.
        match refused("DELETE", &mut answer) {
            (_, Some(code)) if code == "NoSuchKey" => Ok(()),
            (error, _) => Err(error),
        }
    }

    /// Tells the log of `error`: while the storage is down, every try fails, so not each time.
    pub(crate) fn tell(&self, error: &StorageError) {
        match error {
            StorageError::Gone(_) => self.gone.tell(&format!(
                "error: an attachment's file is gone from the object storage ({error}): the relay \
                 cannot give it to devices until its object is back in the bucket"
            )),
            StorageError::Unavailable(_) | StorageError::Failed(_) => self.trouble.tell(&format!(
                "warning: the object storage: {error}. The relay keeps trying; attachments that \
                 are not in the object storage yet stay in the relay's store"
            )),
        }
    }

    /// A request without a body.
    fn ask(
        &self,
        method: &'static str,
        object: &str,
        range: Option<String>,
    ) -> Result<Response<Body>, StorageError> {
        let url = self.url(object);
        let mut request = match method {
            "GET" => self.agent.get(url),
            "HEAD" => self.agent.head(url),
            _ => self.agent.delete(url),
        }
        .config()
        .timeout_global(Some(self.request_time))
        .build();
        let signed = self.sign(method, object, range, &Sha256::digest([]).into());
        for (name, value) in signed.headers() {
            request = request.header(name, value);
        }
        request.call().map_err(|e| unreachable(method, &e))
    }

    fn sign(&self, method: &str, object: &str, range: Option<String>, hash: &[u8; 32]) -> Signed {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        sign(&self.config, method, &self.path(object), range, hash, since)
    }

    /// The object's path, which needs no escapes: every part of it is of letters, digits and
    /// `-._/`. The bucket is in the path, not in the host.
    fn path(&self, object: &str) -> String {
        format!("/{}/{object}", self.config.bucket)
    }

    fn url(&self, object: &str) -> String {
        format!("{}{}", self.config.endpoint, self.path(object))
    }
}

/// TLS that trusts the certificates this system trusts.
fn tls() -> Result<TlsConfig, String> {
    let found = rustls_native_certs::load_native_certs();
    if found.certs.is_empty() {
        let why = found
            .errors
            .first()
            .map_or(String::new(), |e| format!(": {e}"));
        return Err(format!(
            "the object storage: no CA certificates on this system to check its certificate with{why}"
        ));
    }
    let roots: Vec<_> = found
        .certs
        .iter()
        .map(|der| Certificate::from_der(der).to_owned())
        .collect();
    Ok(TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::from(roots))
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .build())
}

/// A request that got no answer.
fn unreachable(method: &str, error: &ureq::Error) -> StorageError {
    StorageError::Unavailable(format!("{method}: {error}"))
}

/// The error for an answer with `range` instead of the one asked, of a blob of `size` bytes.
fn other_range(range: &str, size: u64) -> StorageError {
    let holds = range
        .rsplit_once('/')
        .and_then(|(_, size)| size.parse::<u64>().ok());
    match holds {
        Some(holds) if holds != size => other_length(),
        _ => StorageError::Failed("GET: the storage sent another range than the one asked".into()),
    }
}

fn other_length() -> StorageError {
    StorageError::Gone("GET: the object has another length than the attachment".to_owned())
}

/// What a refusal says, and its error code, such as `AccessDenied`. A `HEAD` has none.
fn refused(method: &str, answer: &mut Response<Body>) -> (StorageError, Option<String>) {
    let status = answer.status().as_u16();
    let mut body = Vec::new();
    let _ = answer
        .body_mut()
        .as_reader()
        .take(MOST_OF_A_REFUSAL)
        .read_to_end(&mut body);
    let code = error_code(&String::from_utf8_lossy(&body)).map(str::to_owned);
    let mut text = format!("{method}: status {status}");
    if let Some(code) = &code {
        let _ = write!(text, " {code}");
    }
    let error = if status >= 500 || status == 429 {
        StorageError::Unavailable(text)
    } else {
        StorageError::Failed(text)
    };
    (error, code)
}

/// The `Code` of an S3 error: letters and digits only, so that the log shows nothing else of what
/// the storage sent.
fn error_code(body: &str) -> Option<&str> {
    let (code, _) = body.split_once("<Code>")?.1.split_once("</Code>")?;
    let plain = code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric());
    plain.then_some(code)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    /// A storage whose server answers the requests that come with `answers`, one connection each,
    /// and then no more. The connection stays open and silent after one that does not close it.
    fn storage(answers: &[&str]) -> ObjectStorage {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let config = ObjectStorageConfig {
            endpoint: format!("http://{}", listener.local_addr().unwrap()),
            region: "us-east-1".to_owned(),
            bucket: "bucket".to_owned(),
            key_id: "key".to_owned(),
            secret: Secret::new("the-secret"),
        };
        let answers: Vec<String> = answers.iter().map(|a| (*a).to_owned()).collect();
        std::thread::spawn(move || {
            let mut silent = Vec::new();
            for answer in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim().to_ascii_lowercase();
                    if let Some(value) = line.strip_prefix("content-length: ") {
                        length = value.parse().unwrap();
                    }
                    if line.is_empty() {
                        break;
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let mut stream = reader.into_inner();
                stream.write_all(answer.as_bytes()).unwrap();
                if !answer.contains("Connection: close") {
                    silent.push(stream);
                }
            }
            std::thread::sleep(Duration::from_secs(60));
        });
        let mut storage = ObjectStorage::new(config).unwrap();
        storage.request_time = Duration::from_millis(500);
        storage
    }

    /// What reading 4 bytes from 2 of a blob of 10 gives when the storage sends `answer`.
    fn read(answer: &str) -> Result<Option<Vec<u8>>, StorageError> {
        storage(&[answer]).get("object", 2, 4, 10, || true)
    }

    #[test]
    fn a_read_gives_exactly_the_bytes_asked_or_an_error() {
        let part = "HTTP/1.1 206 x\r\nConnection: close\r\n";
        let good = format!("{part}Content-Range: bytes 2-5/10\r\nContent-Length: 4\r\n\r\n2345");
        assert_eq!(read(&good).unwrap().unwrap(), b"2345");
        for wrong in [
            // Another range, no range, all of it, a redirect, one byte too many or too few.
            format!("{part}Content-Range: bytes 0-3/10\r\nContent-Length: 4\r\n\r\n0123"),
            format!("{part}Content-Length: 4\r\n\r\n2345"),
            "HTTP/1.1 200 x\r\nContent-Length: 10\r\n\r\n0123456789".to_owned(),
            "HTTP/1.1 307 x\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n"
                .to_owned(),
            format!("{part}Content-Range: bytes 2-5/10\r\nContent-Length: 5\r\n\r\n23456"),
            format!("{part}Content-Range: bytes 2-5/10\r\nContent-Length: 3\r\n\r\n234"),
        ] {
            let error = read(&wrong).unwrap_err();
            assert!(matches!(error, StorageError::Failed(_)), "{error} {wrong}");
        }
        let body = "<Error><Code>NoSuchKey</Code></Error>";
        for gone in [
            // Longer, shorter, too short for the range, not there.
            format!("{part}Content-Range: bytes 2-5/11\r\nContent-Length: 4\r\n\r\n2345"),
            format!("{part}Content-Range: bytes 2-3/4\r\nContent-Length: 2\r\n\r\n23"),
            "HTTP/1.1 416 x\r\nContent-Length: 0\r\n\r\n".to_owned(),
            format!(
                "HTTP/1.1 404 x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        ] {
            let error = read(&gone).unwrap_err();
            assert!(matches!(error, StorageError::Gone(_)), "{error} {gone}");
        }
        for passing in [
            // Cut short, silent, busy, not HTTP.
            format!("{part}Content-Range: bytes 2-5/10\r\nContent-Length: 4\r\n\r\n23"),
            String::new(),
            "HTTP/1.1 503 x\r\nContent-Length: 0\r\n\r\n".to_owned(),
            "what?\r\n\r\n".to_owned(),
        ] {
            let error = read(&passing).unwrap_err();
            let unavailable = matches!(error, StorageError::Unavailable(_));
            assert!(unavailable, "{error} {passing}");
        }
    }

    /// A read that got no answer keeps the next from waiting as long; one that was refused, or
    /// ended early with its connection, does not.
    #[test]
    fn a_storage_that_does_not_answer_is_down_for_a_while() {
        let cut = "HTTP/1.1 200 x\r\nContent-Length: 4\r\nConnection: close\r\n\r\n23";
        let stuck = "HTTP/1.1 200 x\r\nContent-Length: 4\r\n\r\n23";
        for (answer, down) in [
            ("", true),
            ("HTTP/1.1 503 x\r\nContent-Length: 0\r\n\r\n", false),
            (cut, false),
            (stuck, true),
        ] {
            let storage = storage(&[answer]);
            assert!(!storage.is_down());
            storage.get("object", 0, 4, 4, || true).unwrap_err();
            assert_eq!(storage.is_down(), down, "{answer}");
        }
    }

    #[test]
    fn an_upload_is_done_once_the_storage_has_every_byte() {
        let put = |answers: &[&str]| {
            let hash = Sha256::digest(b"0123").into();
            storage(answers).put("object", &mut &b"0123"[..], 4, &hash)
        };
        let ok = "HTTP/1.1 200 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let four = "HTTP/1.1 200 x\r\nContent-Length: 4\r\nConnection: close\r\n\r\n";
        put(&[ok, four]).unwrap();
        // Another length, none, not there, and refused.
        put(&[ok, ok]).unwrap_err();
        put(&[ok, "HTTP/1.1 200 x\r\nConnection: close\r\n\r\n"]).unwrap_err();
        put(&[ok, "HTTP/1.1 404 x\r\n\r\n"]).unwrap_err();
        let refusal = "HTTP/1.1 403 x\r\nContent-Length: 40\r\nConnection: close\r\n\r\n\
                       <Error><Code>AccessDenied</Code></Error>";
        let error = put(&[refusal]).unwrap_err();
        assert_eq!(error.to_string(), "PUT: status 403 AccessDenied");
    }

    #[test]
    fn a_deletion_is_done_when_the_object_is_gone_but_not_without_its_bucket() {
        let delete = |answer: &str| storage(&[answer]).delete("object");
        delete("HTTP/1.1 204 x\r\n\r\n").unwrap();
        let missing = |code: &str| {
            let body = format!("<Error><Code>{code}</Code></Error>");
            let length = body.len();
            format!("HTTP/1.1 404 x\r\nContent-Length: {length}\r\n\r\n{body}")
        };
        delete(&missing("NoSuchKey")).unwrap();
        delete(&missing("NoSuchBucket")).unwrap_err();
        // Only a plain code is told.
        let error = delete(&missing("a line\nbreak")).unwrap_err();
        assert_eq!(error.to_string(), "DELETE: status 404");
    }

    #[test]
    fn the_secret_is_never_shown() {
        let storage = storage(&["HTTP/1.1 403 x\r\nContent-Length: 0\r\n\r\n"]);
        let shown = format!("{:?}", storage.config);
        let error = format!("{:?}", storage.get("object", 0, 1, 1, || true));
        for text in [shown, error] {
            assert!(!text.contains("the-secret"), "{text}");
        }
    }

    #[test]
    fn this_systems_certificates_are_loaded_for_https() {
        let mut config = storage(&[]).config;
        config.endpoint = "https://127.0.0.1:1".to_owned();
        let storage = ObjectStorage::new(config).unwrap();
        let error = storage.get("object", 0, 1, 1, || true).unwrap_err();
        assert!(matches!(error, StorageError::Unavailable(_)), "{error}");
    }
}
