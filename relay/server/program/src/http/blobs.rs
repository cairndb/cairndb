//! The blob requests (section 4.1): `PUT`, `HEAD`, `GET` and `DELETE` of
//! `/v1/blobs/{syncId}/{address}`, and the reading of their paths and headers. Upload parts and
//! download answers take their share of the memory for blob transfers while they are held, apart
//! from the memory WebSocket messages take, so that slow transfers never hold up sync messages;
//! other transfers may wait for them.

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
use cairndb_relay::{BlobBytes, Deleted, MAX_BLOB_READ};
use cairndb_sync::protocol::{ErrorCode, Value};
use http_body_util::BodyExt;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, oneshot};
use tokio::time::Instant;

use super::limits::{AddressSlot, TRANSFERS_FULL_WAIT};
use super::write_deadline::least_rate_time;
use super::{Client, Shared, app_token, ask, refusal_with, refused};
use crate::actor::{BlobKey, Command};
use crate::object_storage::StorageError;

/// The wait told with `unavailable`, in milliseconds, when the object storage is down.
const STORAGE_WAIT: u64 = 10_000;
/// How long an upload may send nothing before it ends.
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The most bytes of an upload stored at once: each part is one transaction of the store. A
/// part is shorter when it has held its memory for [`PART_HOLD`] or the memory for transfers
/// runs short.
const UPLOAD_PART: usize = 4 << 20;
/// The longest a part of an upload holds memory, from its first byte: then the bytes that came
/// are stored and the upload goes on with the next part. So holding memory takes sending bytes,
/// not just keeping a connection open, and the bytes are stored and count against the quota,
/// except those of a last part that does not match the blob's address or whose body goes on
/// past its range: they are dropped.
const PART_HOLD: Duration = Duration::from_secs(10);
/// The time an upload has from its start on top of what [`LEAST_UPLOAD_RATE`] gives it.
const UPLOAD_GRACE: Duration = Duration::from_secs(10);
/// The slowest an upload may send, in bytes a second, counted from its start: at every moment
/// past [`UPLOAD_GRACE`], it must have sent at least this rate for the time past it. Once it
/// falls behind, the bytes that came are stored and the answer is 202: a slower client goes on
/// from them.
const LEAST_UPLOAD_RATE: u64 = 16 << 10;
/// How far ahead of [`LEAST_UPLOAD_RATE`] an upload may get, the grace included: bytes sent
/// faster earlier buy no more time than this from the moment they come, so a client cannot
/// send a burst and then hold its places with a byte now and then.
const UPLOAD_AHEAD: Duration = Duration::from_secs(30);
/// The least step by which a part's buffer, and its count of memory, grows, and the fewest
/// bytes a part ends with when the memory runs short before its time is up: so that small
/// pieces do not each become a store transaction.
const PART_STEP: usize = 64 << 10;
/// The longest an upload answered from its headers alone is still read, its bytes dropped, so
/// that the answer reaches a client that reads it only once its body is sent (see
/// [`discard`]): enough for a device's part of 1 MiB at about 0.6 Mbit/s. No longer, because a
/// client that is not logged in holds a transfer place meanwhile too.
const DISCARD_TIME: Duration = Duration::from_secs(15);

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
            ErrorCode::Unavailable => Value::Uint(STORAGE_WAIT),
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
/// without it), each part cut at 4 MiB, or sooner (see [`PartEnd::Short`]).
/// 200 once the blob is whole, without storing the body when it already was; 202 while
/// bytes are missing, also when the upload fell behind the least rate and only its bytes so far
/// were stored.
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
    // The checks first, so that an upload refused, or one to a blob already whole, takes no
    // memory.
    let (reply, answer) = oneshot::channel();
    let asked = Command::StartUpload {
        key: key.clone(),
        offset: start,
        size,
        reply,
    };
    let early = match ask(shared, asked, answer).await {
        Ok(None) => None,
        Ok(Some(_)) => Some(Ok(StatusCode::OK.into_response())),
        Err(code) => Some(Err(code)),
    };
    let transfer = transfer(shared, address, key.token);
    if let Some(early) = early {
        // Read on only with a place among the transfers, held until the reading ends.
        if transfer.is_ok() {
            discard(body, length).await;
        }
        return early;
    }
    let _transfer = transfer?;
    let mut upload = Upload::new(body);
    let end = start + length;
    let mut offset = start;
    loop {
        let part_length =
            usize::try_from((end - offset).min(UPLOAD_PART as u64)).expect("at most UPLOAD_PART");
        let last = offset + part_length as u64 == end;
        let part = upload
            .part(&shared.transfer_budget, part_length, last)
            .await?;
        let received = part.bytes.len() as u64;
        // Nothing came: nothing to store, and a blob not started is not created.
        if part.end == PartEnd::Stopped && received == 0 {
            return Ok(StatusCode::ACCEPTED.into_response());
        }
        let (reply, answer) = oneshot::channel();
        let command = Command::PutBlob {
            key: key.clone(),
            offset,
            size,
            bytes: part.bytes,
            budget: part.budget,
            snapshot,
            reply,
        };
        let stored = ask(shared, command, answer).await?;
        offset += received;
        match part.end {
            PartEnd::Stopped => return Ok(StatusCode::ACCEPTED.into_response()),
            PartEnd::Whole if last => {
                let status = if stored == size {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                };
                return Ok(status.into_response());
            }
            PartEnd::Whole | PartEnd::Short => {}
        }
    }
}

/// Reads and drops the body of an upload whose answer is known before it, `length` bytes by
/// its headers. An answer sent while the client still sends closes the connection, and the
/// reset that follows can destroy the answer before the client reads it: a device would then
/// see a broken transfer, not the refusal, and try again for ever. Only a body of at most one
/// part is read, for [`DISCARD_TIME`] at most; a longer or slower one is cut off. Each frame is
/// dropped as it comes, so this takes none of the memory for transfers.
async fn discard(mut body: Body, length: u64) {
    let most = UPLOAD_PART as u64;
    // `Content-Length` when there is one, which may be more than the range says.
    if body.size_hint().upper().unwrap_or(length).max(length) > most {
        return;
    }
    let read = async {
        let mut read = 0;
        while let Some(Ok(frame)) = body.frame().await {
            read += frame.data_ref().map_or(0, |data| data.len() as u64);
            if read > most {
                return;
            }
        }
    };
    // Out of time: the answer goes out all the same.
    let _ = tokio::time::timeout(DISCARD_TIME, read).await;
}

/// The time [`LEAST_UPLOAD_RATE`] gives `length` bytes.
fn rate_time(length: u64) -> Duration {
    Duration::from_millis(length.saturating_mul(1_000) / LEAST_UPLOAD_RATE)
}

/// An upload's body, read a part at a time.
struct Upload {
    body: Body,
    /// What the last read brought past the part it filled: the start of the next.
    leftover: Bytes,
    /// When the upload started, moved on by each time it waited for memory: the clock of the
    /// least rate, which counts only the client's own time.
    started: Instant,
    /// The bytes read so far that count for the least rate: all of them, but no more than
    /// keep the upload [`UPLOAD_AHEAD`] ahead of it.
    credited: u64,
}

/// A part of an upload, read, with its share of the memory for transfers.
struct Part {
    bytes: Vec<u8>,
    budget: OwnedSemaphorePermit,
    end: PartEnd,
}

/// How a part of an upload ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartEnd {
    /// All the bytes asked for came.
    Whole,
    /// The part held its memory for [`PART_HOLD`], or the memory for transfers ran short: the
    /// part is stored, and the upload goes on with the next.
    Short,
    /// The upload fell behind the least rate, sent nothing for 30 seconds, or its connection
    /// broke: the bytes that came are stored, and the answer is 202.
    Stopped,
}

impl Upload {
    fn new(body: Body) -> Self {
        Self {
            body,
            leftover: Bytes::new(),
            started: Instant::now(),
            credited: 0,
        }
    }

    /// When the upload falls behind the least rate, unless more bytes come before.
    fn behind(&self) -> Instant {
        self.started + UPLOAD_GRACE + rate_time(self.credited)
    }

    /// The next `length` bytes, or fewer (see [`PartEnd`]). The bytes are copied into the
    /// part's buffer as they arrive, and the buffer's memory is counted as it grows, by
    /// [`PART_STEP`] at least: so an upload holds memory only for bytes it has sent (at most
    /// twice them, or [`PART_STEP`]), for [`PART_HOLD`] at most; growing the buffer takes the old one too for a
    /// moment. A part that holds memory waits for more only until its hold ends, and only
    /// while it has fewer than [`PART_STEP`] bytes; otherwise it ends when the memory runs
    /// short. So uploads hold each other up for [`PART_HOLD`] at most, and a slow one holds
    /// little. The `last` part must end the body: a byte that comes past the range is refused
    /// before the part is stored. An end that is late, or a connection that breaks there, is
    /// not: every byte of the part came.
    async fn part(
        &mut self,
        memory: &Arc<Semaphore>,
        length: usize,
        last: bool,
    ) -> Result<Part, ErrorCode> {
        let mut budget = memory
            .clone()
            .try_acquire_many_owned(0)
            .map_err(|_| ErrorCode::Internal)?;
        let mut bytes = Vec::new();
        // Until when the part may hold memory, once it holds some.
        let mut hold: Option<Instant> = None;
        let end = loop {
            if bytes.len() == length {
                break PartEnd::Whole;
            }
            if hold.is_some_and(|hold| hold <= Instant::now()) {
                break PartEnd::Short;
            }
            let data = if self.leftover.is_empty() {
                let behind = self.behind();
                let until = hold.map_or(behind, |hold| hold.min(behind));
                match tokio::time::timeout_at(until, self.next()).await {
                    Ok(Ok(Some(data))) => data,
                    // A body that ends before its length is not what it said.
                    Ok(Ok(None)) => return Err(ErrorCode::Malformed),
                    // Held long enough: stored, and the upload goes on.
                    Err(_) if until < behind => break PartEnd::Short,
                    // Behind the least rate, 30 seconds of nothing, or a broken connection:
                    // what came is kept.
                    Ok(Err(_)) | Err(_) => break PartEnd::Stopped,
                }
            } else {
                std::mem::take(&mut self.leftover)
            };
            let used = data.len().min(length - bytes.len());
            let need = bytes.len() + used;
            let counted = budget.num_permits();
            if need > counted {
                let grown = need.max(2 * counted).max(PART_STEP).min(length);
                let Some(more) = self
                    .grow(memory, grown - counted, bytes.len(), hold)
                    .await?
                else {
                    self.leftover = data;
                    break PartEnd::Short;
                };
                budget.merge(more);
                bytes.reserve_exact(grown - bytes.len());
            }
            bytes.extend_from_slice(&data[..used]);
            hold.get_or_insert_with(|| Instant::now() + PART_HOLD);
            self.leftover = data.slice(used..);
            // No more than UPLOAD_AHEAD of credit: `behind` at most that far from now.
            let room = (Instant::now() + UPLOAD_AHEAD)
                .saturating_duration_since(self.started + UPLOAD_GRACE);
            let most = u64::try_from(room.as_millis())
                .unwrap_or(u64::MAX)
                .saturating_mul(LEAST_UPLOAD_RATE)
                / 1_000;
            self.credited = self.credited.saturating_add(used as u64).min(most);
        };
        if end == PartEnd::Whole && last {
            // The body should end here; waiting for that end holds the part's memory, so for no
            // longer than the part may hold it, or the upload has before it falls behind. Only
            // bytes past the range refuse the part: without them it is whole, and is stored.
            if !self.leftover.is_empty() {
                return Err(ErrorCode::Malformed);
            }
            let until = hold.map_or(self.behind(), |hold| hold.min(self.behind()));
            if let Ok(Ok(Some(_))) = tokio::time::timeout_at(until, self.next()).await {
                return Err(ErrorCode::Malformed);
            }
        }
        Ok(Part { bytes, budget, end })
    }

    /// `more` bytes of memory for a part's buffer, which holds `have` bytes: at once if they
    /// are free; otherwise waited for, while the part has fewer than [`PART_STEP`] bytes and
    /// until its `hold` ends. `None` when the part should end instead. The time waited is not
    /// counted against the client's rate.
    async fn grow(
        &mut self,
        memory: &Arc<Semaphore>,
        more: usize,
        have: usize,
        hold: Option<Instant>,
    ) -> Result<Option<OwnedSemaphorePermit>, ErrorCode> {
        match memory.clone().try_acquire_many_owned(permits(more)?) {
            Ok(more) => return Ok(Some(more)),
            Err(TryAcquireError::Closed) => return Err(ErrorCode::Internal),
            Err(TryAcquireError::NoPermits) if have >= PART_STEP => return Ok(None),
            Err(TryAcquireError::NoPermits) => {}
        }
        let waited = Instant::now();
        let taken = match hold {
            None => Some(take(memory, more).await?),
            Some(hold) => match tokio::time::timeout_at(hold, take(memory, more)).await {
                Ok(taken) => Some(taken?),
                Err(_) => None,
            },
        };
        self.started += waited.elapsed();
        Ok(taken)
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

/// `bytes` of the memory for transfers, waiting for them if they are all taken.
async fn take(memory: &Arc<Semaphore>, bytes: usize) -> Result<OwnedSemaphorePermit, ErrorCode> {
    memory
        .clone()
        .acquire_many_owned(permits(bytes)?)
        .await
        .map_err(|_| ErrorCode::Internal)
}

/// The permits for `bytes`: one a byte.
fn permits(bytes: usize) -> Result<u32, ErrorCode> {
    u32::try_from(bytes).map_err(|_| ErrorCode::Internal)
}

/// A download's bytes with their share of the memory for transfers: given back when the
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

/// How much a download answers while less than half of the memory for transfers is free: less
/// than [`MAX_BLOB_READ`], so that slow downloads hold less of it and more clients get a turn. A
/// device asks again for the rest, as after any answer.
const SHORT_ANSWER: usize = 1 << 20;

/// The most a download may answer when `free` of the `all` bytes for transfers are free.
fn most_answered(free: usize, all: usize) -> usize {
    if free < all / 2 {
        SHORT_ANSWER
    } else {
        MAX_BLOB_READ
    }
}

/// The most of a download handed to the HTTP connection at once, so that it holds little of
/// the answer beyond what the socket takes.
const ANSWER_FRAME: usize = 64 << 10;

/// A download's body, given out [`ANSWER_FRAME`] at a time: the answer's memory stays counted
/// until its last frame has been taken and written. Its places among the transfers in flight
/// are given back as its last frame is taken, so that a client that has read the whole answer
/// finds them free. It fails, which ends the connection, when a client is still reading it
/// after its time ([`answer_time`]): the HTTP connection writes it out in pieces, and the write
/// deadline starts again with each.
struct Download {
    rest: Bytes,
    transfer: Option<Transfer>,
    until: Instant,
}

/// The least time a client has to read a download.
const ANSWER_TIME: Duration = Duration::from_secs(60);

/// How long a download of `length` bytes may take to be read: a minute, or, for more than
/// 960 KiB, the time it takes at 16 KiB a second.
fn answer_time(length: u64) -> Duration {
    ANSWER_TIME.max(least_rate_time(length))
}

impl HttpBody for Download {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.rest.is_empty() {
            return Poll::Ready(None);
        }
        if Instant::now() >= self.until {
            return Poll::Ready(Some(Err(std::io::ErrorKind::TimedOut.into())));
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

/// `GET`, with an optional `Range` of one span: at most 4 MiB of it (1 MiB while memory is
/// short, [`most_answered`]) come back, with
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
    let mut transfer = transfer(shared, address, key.token)?;
    // The most this answer holds, until the answer says how much it is.
    let free = shared.transfer_budget.available_permits();
    let most = most_answered(free, shared.transfer_bytes) as u64;
    let cut = start.saturating_add(most);
    let end = end.map_or(cut, |end| end.min(cut));
    let need = usize::try_from(end.saturating_sub(start)).map_err(|_| ErrorCode::Internal)?;
    let mut budget = take(&shared.transfer_budget, need).await?;
    let (reply, answer) = oneshot::channel();
    let command = Command::GetBlob {
        key: key.clone(),
        start,
        end: Some(end),
        reply,
    };
    let (found, size) = match ask(shared, command, answer).await {
        Err(ErrorCode::Malformed) => {
            return Ok(refused(
                StatusCode::RANGE_NOT_SATISFIABLE,
                ErrorCode::Malformed,
                Value::Null,
            ));
        }
        other => other?,
    };
    let length = match &found {
        BlobBytes::Stored(bytes) => bytes.len(),
        BlobBytes::InObject { length, .. } => *length,
    };
    drop(budget.split(budget.num_permits().saturating_sub(length)));
    let bytes = match found {
        BlobBytes::Stored(bytes) => bytes,
        BlobBytes::InObject {
            object,
            start,
            length,
        } => {
            let storage = shared.storage.clone().ok_or(ErrorCode::Internal)?;
            // The place and the memory stay taken until the storage is done, also when the client
            // is gone before.
            let read = tokio::task::spawn_blocking(move || {
                let read = storage.get(&object, start, length, size);
                if let Err(error) = &read {
                    storage.tell(error);
                }
                (read, transfer, budget)
            });
            let read = read.await.map_err(|_| ErrorCode::Internal)?;
            (transfer, budget) = (read.1, read.2);
            match read.0 {
                Ok(bytes) => bytes,
                Err(error) => return Err(not_read(shared, key, &error).await),
            }
        }
    };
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
        until: Instant::now() + answer_time(length),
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

/// The answer when the object storage did not give a blob's bytes. Deleted meanwhile, it is
/// `blobNotFound`; otherwise it exists, and the device asks again: later for anything when the
/// storage is down (`unavailable`), later for this blob when only it failed (`internal`).
async fn not_read(shared: &Shared, key: BlobKey, error: &StorageError) -> ErrorCode {
    let (reply, answer) = oneshot::channel();
    match ask(shared, Command::BlobLength { key, reply }, answer).await {
        Err(code) => code,
        Ok(None) => ErrorCode::BlobNotFound,
        Ok(Some(_)) => match error {
            StorageError::Unavailable(_) => ErrorCode::Unavailable,
            StorageError::Failed(_) => ErrorCode::Internal,
        },
    }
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
    // The scheme's name is case-insensitive, and one or more spaces follow it (RFC 9110
    // section 11.4).
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim_start_matches(' ');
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
        let mut upload = Upload::new(Body::from(bytes.clone()));
        let first = upload.part(&memory, UPLOAD_PART, false).await.unwrap();
        assert_eq!(first.end, PartEnd::Whole);
        assert_eq!(first.bytes.len(), UPLOAD_PART);
        assert_eq!(
            first.bytes.capacity(),
            UPLOAD_PART,
            "never grown past the part"
        );
        assert_eq!(first.budget.num_permits(), UPLOAD_PART);
        assert_eq!(memory.available_permits(), 100);
        let rest = upload.part(&memory, 10, true).await.unwrap();
        assert_eq!(rest.end, PartEnd::Whole);
        assert_eq!([first.bytes, rest.bytes].concat(), bytes);
        drop((first.budget, rest.budget));
        assert_eq!(memory.available_permits(), UPLOAD_PART + 100);

        // A body longer than its range: the last part is refused, not stored.
        let mut long = Upload::new(Body::from(vec![1; 20]));
        assert_eq!(
            long.part(&memory, 10, true).await.err(),
            Some(ErrorCode::Malformed)
        );
        // One shorter than its range ends with `malformed` too.
        let mut short = Upload::new(Body::from(vec![1; 5]));
        assert_eq!(
            short.part(&memory, 10, true).await.err(),
            Some(ErrorCode::Malformed)
        );
        // An empty blob is one empty part.
        let mut empty = Upload::new(Body::empty());
        let part = empty.part(&memory, 0, true).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (0, PartEnd::Whole));
        // 4 MiB at the slowest rate take 256 seconds.
        assert_eq!(rate_time(UPLOAD_PART as u64), Duration::from_secs(256));
    }

    /// A body that gives its bytes in frames of `frame` bytes, each after `pause` (or a turn of
    /// the runtime), so that uploads read at once interleave.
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

    /// A body whose connection breaks.
    struct Broken;

    impl HttpBody for Broken {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            Poll::Ready(Some(Err(std::io::ErrorKind::ConnectionReset.into())))
        }
    }

    /// A last part whose bytes all came is kept when the body's end is late or the connection
    /// breaks there; a byte past its range that comes late still refuses it.
    #[tokio::test(start_paused = true)]
    async fn a_whole_last_part_is_kept_without_the_end_of_its_body() {
        let memory = Arc::new(Semaphore::new(UPLOAD_PART));
        let last = |body| {
            let mut upload = Upload::new(body);
            upload.leftover = Bytes::from(vec![4; 10]);
            let memory = memory.clone();
            async move { upload.part(&memory, 10, true).await }
        };
        let started = Instant::now();
        let late = last(Frames::body(Vec::new(), 1, Duration::from_secs(60)));
        let part = late.await.unwrap();
        assert_eq!((part.bytes, part.end), (vec![4; 10], PartEnd::Whole));
        assert_eq!(started.elapsed(), PART_HOLD);
        let part = last(Body::new(Broken)).await.unwrap();
        assert_eq!((part.bytes, part.end), (vec![4; 10], PartEnd::Whole));
        let more = last(Frames::body(vec![4], 1, Duration::from_secs(5)));
        assert_eq!(more.await.err(), Some(ErrorCode::Malformed));
    }

    /// The body of an upload already answered is read for a limited time, and one longer than
    /// a part, by its headers or by what comes, is not read to its end.
    #[tokio::test(start_paused = true)]
    async fn an_answered_upload_is_read_on_within_bounds() {
        let started = Instant::now();
        discard(Body::from(vec![1; UPLOAD_PART]), UPLOAD_PART as u64).await;
        discard(Body::from(vec![1; UPLOAD_PART + 1]), 1).await;
        let slow = || Frames::body(vec![1; 100], 1, Duration::from_secs(1));
        discard(slow(), UPLOAD_PART as u64 + 1).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        // No `Content-Length`, and more than the range says: 5 frames of 1 MiB, then no more.
        let long = Frames::body(vec![1; 8 << 20], 1 << 20, Duration::from_millis(100));
        discard(long, 1).await;
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        let started = Instant::now();
        discard(slow(), 100).await;
        assert_eq!(started.elapsed(), DISCARD_TIME);
    }

    /// Reads all of an upload of `size` bytes as the server does, a part at a time, each
    /// stored (a turn of the runtime) and its memory given back; the bytes read and whether
    /// the upload ended before them all.
    async fn read_all(upload: &mut Upload, memory: &Arc<Semaphore>, size: usize) -> (usize, bool) {
        let mut read = 0;
        while read < size {
            let length = (size - read).min(UPLOAD_PART);
            let part = upload
                .part(memory, length, read + length == size)
                .await
                .unwrap();
            read += part.bytes.len();
            tokio::task::yield_now().await;
            drop(part.budget);
            if part.end == PartEnd::Stopped {
                return (read, true);
            }
        }
        (read, false)
    }

    /// Six 8 MiB uploads at once on the least memory for transfers all finish: a part that
    /// holds memory waits for more only until its hold ends, so none holds memory another
    /// waits for for long.
    #[tokio::test]
    async fn uploads_at_once_do_not_hold_each_other_up() {
        let memory = Arc::new(Semaphore::new(UPLOAD_PART + (6 << 20)));
        let mut uploads = Vec::new();
        for _ in 0..6 {
            let memory = memory.clone();
            uploads.push(tokio::spawn(async move {
                let body =
                    Frames::body(vec![3; 2 * UPLOAD_PART], 64 << 10, Duration::from_millis(1));
                let mut upload = Upload::new(body);
                assert_eq!(
                    read_all(&mut upload, &memory, 2 * UPLOAD_PART).await,
                    (2 * UPLOAD_PART, false)
                );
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
        assert_eq!(memory.available_permits(), UPLOAD_PART + (6 << 20));
    }

    /// When the memory runs short, a part that holds some ends there, keeping the piece it
    /// could not count for the next part; a part with none waits for memory, and the time it
    /// waits does not count against the upload's rate.
    #[tokio::test(start_paused = true)]
    async fn a_part_ends_when_the_memory_runs_short_and_waits_only_with_none() {
        let frame = 64 << 10;
        let memory = Arc::new(Semaphore::new(frame + 100));
        let mut upload = Upload::new(Frames::body(vec![1; 3 * frame], frame, Duration::ZERO));
        let first = upload.part(&memory, 3 * frame, true).await.unwrap();
        assert_eq!((first.bytes.len(), first.end), (frame, PartEnd::Short));
        assert_eq!(memory.available_permits(), 100);
        assert_eq!(upload.leftover.len(), frame, "kept for the next part");
        // The next part waits for its first piece's memory until the first part is stored.
        let started = upload.started;
        let memory_too = memory.clone();
        let next = tokio::spawn(async move {
            let part = upload.part(&memory_too, 2 * frame, true).await.unwrap();
            (part.bytes.len(), part.end, upload)
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!next.is_finished());
        drop(first.budget);
        let (read, end, upload) = next.await.unwrap();
        assert_eq!((read, end), (frame, PartEnd::Short));
        assert!(
            upload.started >= started + Duration::from_secs(60),
            "the wait is not the client's"
        );
    }

    /// A part with fewer than 64 KiB when the memory runs short waits for more until its hold
    /// ends, then ends with what it has; it counts at least its buffer's capacity throughout.
    #[tokio::test(start_paused = true)]
    async fn a_small_part_short_of_memory_waits_until_its_hold_ends() {
        let memory = Arc::new(Semaphore::new(PART_STEP + 100));
        let mut upload = Upload::new(Frames::body(vec![2; 200_000], 1_000, Duration::ZERO));
        let started = Instant::now();
        let part = upload.part(&memory, 200_000, true).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (65_000, PartEnd::Short));
        assert_eq!(started.elapsed(), PART_HOLD);
        assert_eq!(part.budget.num_permits(), PART_STEP);
        assert!(part.bytes.capacity() <= part.budget.num_permits());
        assert_eq!(upload.leftover.len(), 1_000, "kept for the next part");
    }

    /// A body slower than the least rate: once it falls behind, the bytes that came are given
    /// back, to be stored, and the upload ends. One at the least rate goes on, a part each
    /// [`PART_HOLD`] at most.
    #[tokio::test(start_paused = true)]
    async fn an_upload_slower_than_the_least_rate_ends_with_what_came() {
        const RATE: usize = 16 << 10;
        let memory = Arc::new(Semaphore::new(UPLOAD_PART));
        // 1 KiB a second: behind 16 KiB a second once the grace is over, at 10.625 seconds
        // with 10 KiB come.
        let mut slow = Upload::new(Frames::body(
            vec![5; UPLOAD_PART],
            1 << 10,
            Duration::from_secs(1),
        ));
        let part = slow.part(&memory, UPLOAD_PART, true).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (10 << 10, PartEnd::Stopped));
        // A body that stalls: what came is stored once the part has held its memory long
        // enough, and the next part ends the upload when it falls behind the least rate.
        let mut stalled = Upload::new(Frames::body(
            vec![5; UPLOAD_PART],
            1 << 10,
            Duration::from_secs(40),
        ));
        stalled.leftover = Bytes::from(vec![5; 1 << 10]);
        let part = stalled.part(&memory, UPLOAD_PART, false).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (1 << 10, PartEnd::Short));
        let part = stalled.part(&memory, UPLOAD_PART, true).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (0, PartEnd::Stopped));
        // A burst buys no more than UPLOAD_AHEAD: 1 MiB at once, then nothing, falls behind
        // 30 seconds later, not the 74 seconds the rate alone would give.
        let started = Instant::now();
        let mut burst = Upload::new(Frames::body(
            vec![5; 1 << 10],
            1 << 10,
            Duration::from_secs(100),
        ));
        burst.leftover = Bytes::from(vec![5; 1 << 20]);
        let part = burst.part(&memory, UPLOAD_PART, false).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (1 << 20, PartEnd::Short));
        drop(part);
        let part = burst.part(&memory, 1 << 10, true).await.unwrap();
        assert_eq!((part.bytes.len(), part.end), (0, PartEnd::Stopped));
        assert_eq!(started.elapsed(), UPLOAD_AHEAD);
        // 16 KiB a second, a frame each second: every 4 MiB come, in parts of what came in
        // the time a part may hold its memory.
        let mut steady = Upload::new(Frames::body(
            vec![5; UPLOAD_PART],
            RATE,
            Duration::from_secs(1),
        ));
        let part = steady.part(&memory, UPLOAD_PART, false).await.unwrap();
        assert_eq!(part.end, PartEnd::Short);
        let first = part.bytes.len();
        assert!(first <= 11 * RATE);
        drop(part);
        let rest = UPLOAD_PART - first;
        assert_eq!(
            read_all(&mut steady, &memory, rest).await,
            (rest, false),
            "never behind"
        );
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
            until: Instant::now() + answer_time(length as u64),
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

    /// A download has one time limit for the whole of it, however steadily it is read: 256
    /// seconds for 4 MiB, a minute for a small one. Past it the body fails and gives its memory
    /// back.
    #[tokio::test(start_paused = true)]
    async fn a_download_ends_when_its_time_is_up() {
        let memory = Arc::new(Semaphore::new(MAX_BLOB_READ));
        for (length, seconds) in [(MAX_BLOB_READ, 256), (2 * ANSWER_FRAME, 60)] {
            let permits = u32::try_from(length).unwrap();
            let mut body = Download {
                rest: Bytes::from_owner(Answer {
                    bytes: vec![7; length],
                    _budget: memory.clone().try_acquire_many_owned(permits).unwrap(),
                }),
                transfer: None,
                until: Instant::now() + answer_time(length as u64),
            };
            assert!(matches!(body.frame().await, Some(Ok(_))));
            tokio::time::advance(Duration::from_secs(seconds - 1)).await;
            if length > 2 * ANSWER_FRAME {
                assert!(matches!(body.frame().await, Some(Ok(_))), "in time");
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            let failed = body.frame().await.expect("not the end").unwrap_err();
            assert_eq!(failed.kind(), std::io::ErrorKind::TimedOut);
            drop(body);
            assert_eq!(memory.available_permits(), MAX_BLOB_READ);
        }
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
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer   {token}").parse().unwrap(),
        );
        assert_eq!(bearer(&headers), Some([7; 32]), "more than one space");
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
