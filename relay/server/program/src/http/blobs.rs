//! The blob requests (section 4.1): `PUT`, `HEAD`, `GET` and `DELETE` of
//! `/v1/blobs/{syncId}/{address}`, and the reading of their paths and headers. Upload parts and
//! download answers take their share of the memory for bytes in flight while they are held.

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cairndb_relay::{Deleted, MAX_BLOB_READ};
use cairndb_sync::protocol::{ErrorCode, Value};
use http_body_util::BodyExt;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::Instant;

use super::limits::{AddressSlot, TRANSFERS_FULL_WAIT};
use super::{Client, Shared, app_token, ask, refusal_with, refused};
use crate::actor::{BlobKey, Command};

/// How long an upload may send nothing before it ends.
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The bytes of an upload stored at once: each is one transaction of the store.
const UPLOAD_PART: usize = 4 << 20;
/// The time each part of an upload has from its first bytes, on top of what
/// [`LEAST_UPLOAD_RATE`] gives it.
const PART_TIME: Duration = Duration::from_secs(10);
/// The slowest an upload may send, in bytes a second, on average over each part: a 4 MiB part
/// has about 4.5 minutes, during which it holds its 4 MiB of memory. When the time is up, the
/// bytes that came are stored and the answer is 202: a slower client goes on from them.
const LEAST_UPLOAD_RATE: u64 = 16 << 10;

/// Every blob request (4.1), by its method.
pub(super) async fn blob(
    State(shared): State<Arc<Shared>>,
    Extension(client): Extension<Client>,
    path: Result<Path<(String, String)>, PathRejection>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let refuse = |code| {
        let value = match code {
            ErrorCode::TooLarge => Value::Uint(shared.max_blob_bytes),
            ErrorCode::RateLimited => Value::Uint(TRANSFERS_FULL_WAIT),
            _ => Value::Null,
        };
        refusal_with(code, value)
    };
    // A path that is not text, or not two lower-case hexadecimal numbers.
    let Ok(Path((sync_id, address))) = path else {
        return refuse(ErrorCode::Malformed);
    };
    let (Some(sync_id), Some(address)) = (hex::<16>(&sync_id), hex::<32>(&address)) else {
        return refuse(ErrorCode::Malformed);
    };
    let Some(token) = bearer(&headers) else {
        return refuse(ErrorCode::Unauthenticated);
    };
    let app_token = match app_token(&shared, &headers) {
        Ok(app_token) => app_token.map(Arc::from),
        Err(code) => return refuse(code),
    };
    let key = BlobKey {
        token,
        app_token,
        sync_id,
        address,
    };
    let result = match method {
        Method::PUT => put_blob(&shared, key, client.address, &uri, &headers, body).await,
        Method::HEAD => blob_length(&shared, key).await,
        Method::GET => get_blob(&shared, key, client.address, &headers).await,
        Method::DELETE => delete_blob(&shared, key).await,
        _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    };
    result.unwrap_or_else(refuse)
}

/// `PUT`: the body is stored a part at a time, from the offset `Content-Range` gives (0
/// without it), each part cut at exactly 4 MiB. 200 once the blob is whole, 202 while bytes
/// are missing, also when a part's time ran out and only its bytes so far were stored.
async fn put_blob(
    shared: &Shared,
    key: BlobKey,
    address: IpAddr,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ErrorCode> {
    let snapshot = uri
        .query()
        .is_some_and(|q| q.split('&').any(|pair| pair == "snapshot=1"));
    let (start, length, size) = if let Some(range) = headers.get(header::CONTENT_RANGE) {
        content_range(range).ok_or(ErrorCode::Malformed)?
    } else {
        let length = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .ok_or(ErrorCode::Malformed)?;
        (0, length, length)
    };
    // The token and the access hook first, so that a refused client sends no bytes in.
    let (reply, answer) = oneshot::channel();
    let asked = Command::BlobLength {
        key: key.clone(),
        reply,
    };
    ask(shared, asked, answer).await?;
    let _transfer = transfer(shared, address, key.token)?;
    let mut upload = Upload {
        body,
        leftover: Bytes::new(),
    };
    let end = start + length;
    let mut offset = start;
    loop {
        let part_length =
            usize::try_from((end - offset).min(UPLOAD_PART as u64)).expect("at most UPLOAD_PART");
        let last = offset + part_length as u64 == end;
        let (bytes, budget, complete) = upload.part(&shared.budget, part_length, last).await?;
        let received = bytes.len() as u64;
        let (reply, answer) = oneshot::channel();
        let command = Command::PutBlob {
            key: key.clone(),
            offset,
            size,
            bytes,
            budget,
            snapshot,
            reply,
        };
        let stored = ask(shared, command, answer).await?;
        offset += received;
        if !complete {
            return Ok(StatusCode::ACCEPTED.into_response());
        }
        if last {
            let status = if stored == size {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            };
            return Ok(status.into_response());
        }
    }
}

/// The time [`LEAST_UPLOAD_RATE`] gives `length` bytes.
fn part_time(length: usize) -> Duration {
    Duration::from_millis(length as u64 * 1_000 / LEAST_UPLOAD_RATE)
}

/// An upload's body, read a part at a time.
struct Upload {
    body: Body,
    /// What the last read brought past the part it filled: the start of the next.
    leftover: Bytes,
}

impl Upload {
    /// The next `length` bytes, with their memory for bytes in flight, all of it taken at once
    /// when the part's first bytes arrive: an upload never holds some memory while it waits for
    /// more, so uploads cannot hold each other up. Whether the part is complete: from its
    /// first bytes it has [`PART_TIME`] and what [`LEAST_UPLOAD_RATE`] gives it; when that time
    /// is up, the body sends nothing for 30 seconds, or the connection breaks, it is the bytes
    /// that came. The `last` part must end the body: a byte past the range is
    /// refused before the part is stored.
    async fn part(
        &mut self,
        memory: &Arc<Semaphore>,
        length: usize,
        last: bool,
    ) -> Result<(Vec<u8>, OwnedSemaphorePermit, bool), ErrorCode> {
        let mut data = if length == 0 {
            None
        } else if self.leftover.is_empty() {
            Some(self.next().await?.ok_or(ErrorCode::Malformed)?)
        } else {
            Some(std::mem::take(&mut self.leftover))
        };
        let budget = take(memory, length).await?;
        let deadline = Instant::now() + PART_TIME + part_time(length);
        let mut part = Vec::with_capacity(length);
        loop {
            if let Some(data) = data.take() {
                let used = data.len().min(length - part.len());
                part.extend_from_slice(&data[..used]);
                self.leftover = data.slice(used..);
            }
            if part.len() == length {
                break;
            }
            match tokio::time::timeout_at(deadline, self.next()).await {
                Ok(Ok(Some(next))) => data = Some(next),
                // A body that ends before its length is not what it said.
                Ok(Ok(None)) => return Err(ErrorCode::Malformed),
                // Time up, 30 seconds of nothing, or a broken connection: what came is kept.
                Ok(Err(_)) | Err(_) => return Ok((part, budget, false)),
            }
        }
        if last && (!self.leftover.is_empty() || self.next().await?.is_some()) {
            return Err(ErrorCode::Malformed);
        }
        Ok((part, budget, true))
    }

    /// The next bytes of the body, `None` at its end.
    async fn next(&mut self) -> Result<Option<Bytes>, ErrorCode> {
        loop {
            let frame = tokio::time::timeout(BODY_IDLE_TIMEOUT, self.body.frame())
                .await
                .map_err(|_| ErrorCode::Malformed)?;
            match frame {
                None => return Ok(None),
                Some(Err(_)) => return Err(ErrorCode::Malformed),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }
}

/// A blob transfer's places among its address's and its token's transfers in flight.
type Transfer = (AddressSlot, AddressSlot<[u8; 32]>);

/// Places for one more blob transfer of `address` with `token`: `rateLimited` when either has
/// as many in flight as it may.
fn transfer(shared: &Shared, address: IpAddr, token: [u8; 32]) -> Result<Transfer, ErrorCode> {
    let by_address = shared
        .transfers
        .take(address)
        .ok_or(ErrorCode::RateLimited)?;
    let by_token = shared
        .token_transfers
        .take_key(token)
        .ok_or(ErrorCode::RateLimited)?;
    Ok((by_address, by_token))
}

/// `bytes` of the memory for bytes in flight, waiting for them if they are all taken.
async fn take(memory: &Arc<Semaphore>, bytes: usize) -> Result<OwnedSemaphorePermit, ErrorCode> {
    let bytes = u32::try_from(bytes).map_err(|_| ErrorCode::Internal)?;
    memory
        .clone()
        .acquire_many_owned(bytes)
        .await
        .map_err(|_| ErrorCode::Internal)
}

/// A download's bytes with their share of the memory for bytes in flight: given back when the
/// last piece of them is dropped, once it is written.
struct Answer {
    bytes: Vec<u8>,
    _budget: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Answer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// The most of a download handed to the HTTP connection at once, so that it holds little of
/// the answer beyond what the socket takes.
const ANSWER_FRAME: usize = 64 << 10;

/// A download's body, given out [`ANSWER_FRAME`] at a time: the answer's memory stays counted
/// until its last frame has been taken and written. Its places among the transfers in flight
/// are given back as its last frame is taken, so that a client that has read the whole answer
/// finds them free.
struct Download {
    rest: Bytes,
    transfer: Option<Transfer>,
}

impl HttpBody for Download {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.rest.is_empty() {
            return Poll::Ready(None);
        }
        let length = self.rest.len().min(ANSWER_FRAME);
        let frame = self.rest.split_to(length);
        if self.rest.is_empty() {
            self.transfer = None;
        }
        Poll::Ready(Some(Ok(Frame::data(frame))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.rest.len() as u64)
    }
}

/// `HEAD`: 404 when there is no such blob; otherwise its size as `Content-Length`, and the
/// bytes stored as `Content-Range` (`bytes 0-{last}/{size}`, or `bytes */{size}` for none).
async fn blob_length(shared: &Shared, key: BlobKey) -> Result<Response, ErrorCode> {
    let (reply, answer) = oneshot::channel();
    let length = ask(shared, Command::BlobLength { key, reply }, answer).await?;
    let Some((stored, size)) = length else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let range = if stored == 0 {
        format!("bytes */{size}")
    } else {
        format!("bytes 0-{}/{size}", stored - 1)
    };
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_RANGE, range),
        ],
    )
        .into_response())
}

/// `GET`, with an optional `Range` of one span: at most 4 MiB of it come back, with
/// `Content-Range` saying which (206); the client asks again for the rest.
async fn get_blob(
    shared: &Shared,
    key: BlobKey,
    address: IpAddr,
    headers: &HeaderMap,
) -> Result<Response, ErrorCode> {
    let (start, end) = match headers.get(header::RANGE) {
        Some(range) => byte_range(range).ok_or(ErrorCode::Malformed)?,
        None => (0, None),
    };
    // The token and the access hook first, so that a refused client takes no memory.
    let (reply, answer) = oneshot::channel();
    let asked = Command::BlobLength {
        key: key.clone(),
        reply,
    };
    ask(shared, asked, answer).await?;
    let transfer = transfer(shared, address, key.token)?;
    // The most an answer holds, until the answer says how much it is.
    let mut budget = take(&shared.budget, MAX_BLOB_READ).await?;
    let (reply, answer) = oneshot::channel();
    let command = Command::GetBlob {
        key,
        start,
        end,
        reply,
    };
    let (bytes, size) = match ask(shared, command, answer).await {
        Err(ErrorCode::Malformed) => {
            return Ok(refused(
                StatusCode::RANGE_NOT_SATISFIABLE,
                ErrorCode::Malformed,
                Value::Null,
            ));
        }
        other => other?,
    };
    drop(budget.split(budget.num_permits().saturating_sub(bytes.len())));
    if size == 0 {
        return Ok(StatusCode::OK.into_response());
    }
    let length = bytes.len() as u64;
    let whole = start == 0 && length == size;
    let body = Body::new(Download {
        rest: Bytes::from_owner(Answer {
            bytes,
            _budget: budget,
        }),
        transfer: Some(transfer),
    });
    if whole && headers.get(header::RANGE).is_none() {
        return Ok((StatusCode::OK, body).into_response());
    }
    let last = (start + length).saturating_sub(1);
    let range = format!("bytes {start}-{last}/{size}");
    Ok((
        StatusCode::PARTIAL_CONTENT,
        [(header::CONTENT_RANGE, range)],
        body,
    )
        .into_response())
}

async fn delete_blob(shared: &Shared, key: BlobKey) -> Result<Response, ErrorCode> {
    let (reply, answer) = oneshot::channel();
    let status = match ask(shared, Command::DeleteBlob { key, reply }, answer).await? {
        Deleted::Gone => StatusCode::NO_CONTENT,
        // Attachment content: deleted after the grace period (4.1).
        Deleted::Marked => StatusCode::ACCEPTED,
    };
    Ok(status.into_response())
}

/// `N` bytes from lower-case hexadecimal.
fn hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut out = [0; N];
    for (byte, [high, low]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = value(*high)? << 4 | value(*low)?;
    }
    Some(out)
}

/// The session token of `Authorization: Bearer`, unpadded base64url.
fn bearer(headers: &HeaderMap) -> Option<[u8; 32]> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    // The scheme's name is case-insensitive (RFC 9110 section 11.1).
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    URL_SAFE_NO_PAD.decode(token).ok()?.try_into().ok()
}

/// `Content-Range: bytes {first}-{last}/{size}`: the part's start, its length and the blob's
/// size.
fn content_range(value: &HeaderValue) -> Option<(u64, u64, u64)> {
    let text = value.to_str().ok()?.strip_prefix("bytes ")?;
    let (span, size) = text.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let (first, last, size): (u64, u64, u64) =
        (first.parse().ok()?, last.parse().ok()?, size.parse().ok()?);
    if first > last || last >= size {
        return None;
    }
    Some((first, last - first + 1, size))
}

/// `Range: bytes={first}-{last}` or `bytes={first}-`: the start, and the end after the last
/// byte if given. One span only.
fn byte_range(value: &HeaderValue) -> Option<(u64, Option<u64>)> {
    let text = value.to_str().ok()?.strip_prefix("bytes=")?;
    let (first, last) = text.split_once('-')?;
    let first: u64 = first.parse().ok()?;
    if last.is_empty() {
        return Some((first, None));
    }
    let last: u64 = last.parse().ok()?;
    (first <= last).then_some((first, Some(last.checked_add(1)?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::limits::{Addresses, TRANSFERS_PER_TOKEN};

    /// Parts are cut at exactly the length asked, what is past it starts the next, each takes
    /// its bytes of the memory, and the last must end the body.
    #[tokio::test]
    async fn an_upload_is_cut_exactly_and_counted_against_the_memory() {
        let memory = Arc::new(Semaphore::new(UPLOAD_PART + 100));
        let bytes: Vec<u8> = (0..=250u8).cycle().take(UPLOAD_PART + 10).collect();
        let mut upload = Upload {
            body: Body::from(bytes.clone()),
            leftover: Bytes::new(),
        };
        let (first, held, complete) = upload.part(&memory, UPLOAD_PART, false).await.unwrap();
        assert!(complete);
        assert_eq!(first.len(), UPLOAD_PART);
        assert_eq!(first.capacity(), UPLOAD_PART, "never grown past the part");
        assert_eq!(held.num_permits(), UPLOAD_PART);
        assert_eq!(memory.available_permits(), 100);
        let (rest, _, _) = upload.part(&memory, 10, true).await.unwrap();
        assert_eq!([first, rest].concat(), bytes);
        drop(held);
        assert_eq!(memory.available_permits(), UPLOAD_PART + 100);

        // A body longer than its range: the last part is refused, not stored.
        let mut long = Upload {
            body: Body::from(vec![1; 20]),
            leftover: Bytes::new(),
        };
        assert_eq!(
            long.part(&memory, 10, true).await.err(),
            Some(ErrorCode::Malformed)
        );
        // One shorter than its range ends with `malformed` too.
        let mut short = Upload {
            body: Body::from(vec![1; 5]),
            leftover: Bytes::new(),
        };
        assert_eq!(
            short.part(&memory, 10, true).await.err(),
            Some(ErrorCode::Malformed)
        );
        // A 4 MiB part has 256 seconds at the slowest rate, plus 10.
        assert_eq!(part_time(UPLOAD_PART), Duration::from_secs(256));
    }

    /// A download is given out 64 KiB at a time; its places among the transfers in flight are
    /// given back as its last frame is taken, and its memory once that frame is dropped. A
    /// token has at most two transfers in flight.
    #[tokio::test]
    async fn a_download_holds_its_memory_until_its_last_frame_is_written() {
        let memory = Arc::new(Semaphore::new(MAX_BLOB_READ));
        let transfers = Arc::new(Addresses::transfers(1));
        let tokens = Arc::new(Addresses::keys(TRANSFERS_PER_TOKEN));
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        let other = tokens.take_key([1; 32]).unwrap();
        let length = 3 * ANSWER_FRAME + 5;
        let mut body = Download {
            rest: Bytes::from_owner(Answer {
                bytes: vec![7; length],
                _budget: memory.clone().acquire_many_owned(1 << 20).await.unwrap(),
            }),
            transfer: Some((
                transfers.take(address).unwrap(),
                tokens.take_key([1; 32]).unwrap(),
            )),
        };
        assert!(tokens.take_key([1; 32]).is_none(), "two in flight already");
        assert!(transfers.take(address).is_none());
        let mut frames = Vec::new();
        while let Some(frame) = body.frame().await {
            frames.push(frame.unwrap().into_data().unwrap());
        }
        let sizes: Vec<usize> = frames.iter().map(Bytes::len).collect();
        assert_eq!(sizes, [ANSWER_FRAME, ANSWER_FRAME, ANSWER_FRAME, 5]);
        assert!(transfers.take(address).is_some(), "free once all is taken");
        drop(body);
        frames.truncate(1);
        assert_eq!(memory.available_permits(), MAX_BLOB_READ - (1 << 20));
        drop(frames);
        assert_eq!(memory.available_permits(), MAX_BLOB_READ);
        drop(other);
    }

    /// A body that gives its bytes in 64 KiB frames, each after `pause` (or a turn of the
    /// runtime), so that uploads read at once interleave.
    struct Frames {
        left: Vec<u8>,
        pause: Duration,
        wait: Option<Pin<Box<tokio::time::Sleep>>>,
        frame: usize,
    }

    impl Frames {
        fn body(bytes: Vec<u8>, frame: usize, pause: Duration) -> Body {
            Body::new(Self {
                left: bytes,
                pause,
                wait: None,
                frame,
            })
        }
    }

    impl HttpBody for Frames {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            let pause = self.pause;
            let wait = self
                .wait
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(pause)));
            if std::future::Future::poll(wait.as_mut(), cx).is_pending() {
                return Poll::Pending;
            }
            self.wait = None;
            if self.left.is_empty() {
                return Poll::Ready(None);
            }
            let n = self.frame.min(self.left.len());
            let frame: Vec<u8> = self.left.drain(..n).collect();
            Poll::Ready(Some(Ok(Frame::data(frame.into()))))
        }
    }

    /// Six 8 MiB uploads at once on the least memory allowed all finish: each part takes its
    /// whole memory at once and gives it back once stored, so none holds memory another
    /// waits for. (Six parts taken frame by frame could hold all 20 MiB between them.)
    #[tokio::test]
    async fn uploads_at_once_do_not_hold_each_other_up() {
        let memory = Arc::new(Semaphore::new(2 * (UPLOAD_PART + (6 << 20))));
        let mut uploads = Vec::new();
        for _ in 0..6 {
            let memory = memory.clone();
            uploads.push(tokio::spawn(async move {
                let mut upload = Upload {
                    body: Frames::body(
                        vec![3; 2 * UPLOAD_PART],
                        64 << 10,
                        Duration::from_millis(1),
                    ),
                    leftover: Bytes::new(),
                };
                for last in [false, true] {
                    let (part, held, complete) =
                        upload.part(&memory, UPLOAD_PART, last).await.unwrap();
                    assert!(complete && part.len() == UPLOAD_PART);
                    // The relay stores the part, then gives its memory back.
                    tokio::task::yield_now().await;
                    drop(held);
                }
            }));
        }
        let all = async {
            for upload in uploads {
                upload.await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(60), all)
            .await
            .expect("no upload waits for ever");
    }

    /// A body slower than the least rate: when the part's time is up, the bytes that came are
    /// given back as an incomplete part, to be stored.
    #[tokio::test(start_paused = true)]
    async fn a_part_slower_than_the_least_rate_ends_with_what_came() {
        let memory = Arc::new(Semaphore::new(UPLOAD_PART));
        // 1 KiB every 20 seconds: under the idle limit, far under 16 KiB a second.
        let mut upload = Upload {
            body: Frames::body(vec![5; UPLOAD_PART], 1 << 10, Duration::from_secs(20)),
            leftover: Bytes::new(),
        };
        let (part, _, complete) = upload.part(&memory, UPLOAD_PART, true).await.unwrap();
        assert!(!complete);
        // From the first frame (at 20 s), 266 seconds: 13 more frames.
        assert_eq!(part.len(), 14 << 10);
        // A body that stalls past the idle limit after its first frame: that frame is kept.
        let mut stalled = Upload {
            body: Frames::body(vec![5; UPLOAD_PART], 1 << 10, Duration::from_secs(40)),
            leftover: Bytes::from(vec![5; 1 << 10]),
        };
        let (part, _, complete) = stalled.part(&memory, UPLOAD_PART, true).await.unwrap();
        assert!(!complete);
        assert_eq!(part.len(), 1 << 10);
    }

    #[test]
    fn paths_tokens_and_ranges_are_read_strictly() {
        assert_eq!(hex::<2>("0aff"), Some([0x0a, 0xff]));
        assert_eq!(hex::<2>("0AFF"), None, "lower case only");
        assert_eq!(hex::<2>("0af"), None);
        let mut headers = HeaderMap::new();
        let token = URL_SAFE_NO_PAD.encode([7; 32]);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(bearer(&headers), Some([7; 32]));
        headers.insert(
            header::AUTHORIZATION,
            format!("bEARER {token}").parse().unwrap(),
        );
        assert_eq!(bearer(&headers), Some([7; 32]));
        headers.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(bearer(&headers), None);
        let range = |text: &'static str| HeaderValue::from_static(text);
        assert_eq!(
            content_range(&range("bytes 10-19/100")),
            Some((10, 10, 100))
        );
        assert_eq!(content_range(&range("bytes 10-100/100")), None);
        assert_eq!(content_range(&range("bytes 20-10/100")), None);
        assert_eq!(byte_range(&range("bytes=5-9")), Some((5, Some(10))));
        assert_eq!(byte_range(&range("bytes=5-")), Some((5, None)));
        assert_eq!(byte_range(&range("bytes=9-5")), None);
        assert_eq!(byte_range(&range("bytes=0-1,5-6")), None);
        assert_eq!(byte_range(&range("bytes=-5")), None);
    }
}
