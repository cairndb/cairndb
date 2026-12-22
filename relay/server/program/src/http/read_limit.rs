//! [`ReadLimit`]: a connection's socket that may stop reading after a set number of bytes, so
//! that a WebSocket with no login cannot make the relay read, and hold, a large message.
//!
//! The limit counts the bytes read from the network, not the messages the WebSocket makes of
//! them: the WebSocket reads a message whole before it hands it on, so a check of its size after
//! that comes too late to save the memory.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A limit that means none.
const OFF: usize = usize::MAX;

/// The count of bytes read from a connection, and the most it may read, shared between the
/// connection's socket ([`ReadLimit`]) and the code that serves it. Off until [`ReadMeter::on`].
pub(super) struct ReadMeter {
    /// The most bytes that may be read since the count last started again; [`OFF`] for none.
    limit: AtomicUsize,
    /// The bytes read since the count last started again.
    read: AtomicUsize,
    /// All bytes read, limit or not; it may wrap.
    total: AtomicUsize,
    /// The times since the last whole message that the bytes of one counted as life.
    signs: AtomicUsize,
    /// Whether the limit no longer applies, asked when it is passed: then the meter turns off
    /// instead of failing the read.
    lifted: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
    /// Whether a read failed because the limit was passed.
    passed: AtomicBool,
}

impl Default for ReadMeter {
    fn default() -> Self {
        Self {
            limit: AtomicUsize::new(OFF),
            read: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            signs: AtomicUsize::new(0),
            lifted: OnceLock::new(),
            passed: AtomicBool::new(false),
        }
    }
}

impl ReadMeter {
    /// Starts counting from zero, with `limit` bytes at most, until `lifted` says the limit no
    /// longer applies. `lifted` is asked only when the limit is passed, so that a limit lifted
    /// while a message is being read lets it be read whole.
    pub(super) fn on(&self, limit: usize, lifted: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.lifted.set(Box::new(lifted));
        self.read.store(0, Ordering::Relaxed);
        self.limit.store(limit, Ordering::Relaxed);
    }

    /// Starts the count from zero again, keeping the limit.
    pub(super) fn restart(&self) {
        self.read.store(0, Ordering::Relaxed);
    }

    /// Stops limiting.
    pub(super) fn off(&self) {
        self.limit.store(OFF, Ordering::Relaxed);
    }

    /// Whether a read failed because the limit was passed.
    pub(super) fn passed(&self) -> bool {
        self.passed.load(Ordering::Relaxed)
    }

    /// All bytes read from the connection so far, wrapping.
    pub(super) fn total(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    /// Bytes of a message that is not whole yet came: whether they still count as life. They do
    /// `most` times for one message: the client may send pings, or parts of no bytes, for ever.
    pub(super) fn sign_of_life(&self, most: usize) -> bool {
        self.signs.fetch_add(1, Ordering::Relaxed) < most
    }

    /// A whole data message came.
    pub(super) fn message_came(&self) {
        self.signs.store(0, Ordering::Relaxed);
    }

    /// Counts `bytes` just read; an error when that passes the limit and it is not lifted.
    pub(super) fn count(&self, bytes: usize) -> io::Result<()> {
        self.total.fetch_add(bytes, Ordering::Relaxed);
        let limit = self.limit.load(Ordering::Relaxed);
        if limit == OFF {
            return Ok(());
        }
        let read = self.read.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if read <= limit {
            return Ok(());
        }
        if self.lifted.get().is_some_and(|lifted| lifted()) {
            self.off();
            return Ok(());
        }
        self.passed.store(true, Ordering::Relaxed);
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a message over the limit before a login",
        ))
    }
}

/// A socket whose reads fail once its [`ReadMeter`] is on and its limit is passed. A read is
/// counted once it is done, so at most one read (the WebSocket reads 16 KiB at once) goes past
/// the limit. Writes go through unchanged.
pub(super) struct ReadLimit<S> {
    stream: S,
    meter: Arc<ReadMeter>,
}

impl<S> ReadLimit<S> {
    pub(super) fn new(stream: S, meter: Arc<ReadMeter>) -> Self {
        Self { stream, meter }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ReadLimit<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.stream).poll_read(cx, buf))?;
        Poll::Ready(this.meter.count(buf.filled().len() - before))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ReadLimit<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Off, any number of bytes is read. On, a read past the limit fails, and the count starts
    /// again on `restart`. A limit lifted when it is passed lets the read through and turns the
    /// meter off.
    #[tokio::test]
    async fn reads_fail_past_the_limit_unless_it_is_lifted() {
        let (mut peer, near) = tokio::io::duplex(1 << 16);
        let meter = Arc::new(ReadMeter::default());
        let mut socket = ReadLimit::new(near, meter.clone());
        let mut buffer = [0; 100];

        peer.write_all(&[1; 100]).await.unwrap();
        socket.read_exact(&mut buffer).await.unwrap();

        let lifted = Arc::new(AtomicBool::new(false));
        let lifted_too = lifted.clone();
        meter.on(150, move || lifted_too.load(Ordering::Relaxed));
        peer.write_all(&[2; 100]).await.unwrap();
        socket.read_exact(&mut buffer).await.unwrap();
        meter.restart();
        peer.write_all(&[3; 100]).await.unwrap();
        socket.read_exact(&mut buffer).await.unwrap();
        assert!(!meter.passed());
        peer.write_all(&[4; 100]).await.unwrap();
        let failed = socket.read_exact(&mut buffer).await.unwrap_err();
        assert_eq!(failed.kind(), io::ErrorKind::InvalidData);
        assert!(meter.passed());

        let meter = Arc::new(ReadMeter::default());
        let (mut peer, near) = tokio::io::duplex(1 << 16);
        let mut socket = ReadLimit::new(near, meter.clone());
        meter.on(150, || true);
        peer.write_all(&[5; 400]).await.unwrap();
        let mut all = [0; 400];
        socket.read_exact(&mut all).await.unwrap();
        assert!(!meter.passed());
        assert_eq!(meter.limit.load(Ordering::Relaxed), OFF);
    }
}
