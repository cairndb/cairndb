//! [`WriteDeadline`]: a connection's socket, on which a write that is not flushed out in a
//! minute fails, or later while the client keeps reading at 16 KiB a second, so that a client
//! that does not read cannot hold what is written to it. A long download is flushed many times,
//! and has a time limit of its own (`blobs`).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};

/// How long a write may take, from its first byte until all of it is flushed out, or until a
/// client is held to [`LEAST_RATE`].
const WRITE_DEADLINE: Duration = Duration::from_secs(60);
/// The bytes a second that a client must read, on average, of an answer that takes longer.
const LEAST_RATE: u64 = 16 << 10;

/// The time `bytes` take at [`LEAST_RATE`].
pub(super) fn least_rate_time(bytes: u64) -> Duration {
    Duration::from_millis(bytes.saturating_mul(1_000) / LEAST_RATE)
}

/// A socket whose writes fail with `TimedOut` once its limit ([`WRITE_DEADLINE`]) has passed
/// since the first write that is not yet flushed out, or, if that is later, the time that the
/// bytes written since then take at [`LEAST_RATE`]. A WebSocket flushes each message whole. HTTP
/// flushes a short answer once, and a download each time its buffer is full, about every
/// 448 KiB: the limit then starts again.
pub(super) struct WriteDeadline {
    stream: TcpStream,
    limit: Duration,
    /// The time given for bytes written.
    time: fn(u64) -> Duration,
    /// From the first write since the last flush.
    writing: Option<Writing>,
}

/// An answer being written.
struct Writing {
    started: Instant,
    written: u64,
    deadline: Pin<Box<Sleep>>,
}

impl WriteDeadline {
    pub(super) fn new(stream: TcpStream) -> Self {
        Self::with(stream, WRITE_DEADLINE, least_rate_time)
    }

    fn with(stream: TcpStream, limit: Duration, time: fn(u64) -> Duration) -> Self {
        Self {
            stream,
            limit,
            time,
            writing: None,
        }
    }

    /// Starts the deadline if it is not running; `TimedOut` once it has passed. While a write
    /// waits, the deadline's timer wakes the task when it passes.
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let writing = self.writing.get_or_insert_with(|| Writing {
            started: Instant::now(),
            written: 0,
            deadline: Box::pin(tokio::time::sleep(self.limit)),
        });
        if writing.deadline.as_mut().poll(cx).is_ready() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    /// Counts what a write took, which may move the deadline.
    fn count(&mut self, wrote: &Poll<io::Result<usize>>) {
        if let (Poll::Ready(Ok(bytes)), Some(writing)) = (wrote, &mut self.writing) {
            writing.written += *bytes as u64;
            let time = (self.time)(writing.written);
            if time > self.limit {
                writing.deadline.as_mut().reset(writing.started + time);
            }
        }
    }
}

impl AsyncRead for WriteDeadline {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for WriteDeadline {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check(cx)?;
        let wrote = Pin::new(&mut this.stream).poll_write(cx, buf);
        this.count(&wrote);
        wrote
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check(cx)?;
        let wrote = Pin::new(&mut this.stream).poll_write_vectored(cx, bufs);
        this.count(&wrote);
        wrote
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check(cx)?;
        let flushed = Pin::new(&mut this.stream).poll_flush(cx);
        if matches!(flushed, Poll::Ready(Ok(()))) {
            this.writing = None;
        }
        flushed
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;

    /// A peer that does not read: writing fails once the limit has passed. One that reads
    /// gets every byte, however long the connection lasts, as each flush starts the time again.
    #[tokio::test]
    async fn a_write_that_does_not_go_out_in_time_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _reader_that_never_reads = TcpStream::connect(address).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket =
            WriteDeadline::with(stream, Duration::from_millis(300), |_| Duration::ZERO);
        let started = std::time::Instant::now();
        let chunk = vec![0; 1 << 20];
        let failed = loop {
            if let Err(error) = socket.write_all(&chunk).await {
                break error;
            }
        };
        assert_eq!(failed.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));

        let mut reader = TcpStream::connect(address).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket =
            WriteDeadline::with(stream, Duration::from_millis(300), |_| Duration::ZERO);
        let read = tokio::spawn(async move {
            let mut all = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut all)
                .await
                .unwrap();
            all.len()
        });
        for _ in 0..5 {
            socket.write_all(b"part").await.unwrap();
            socket.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        socket.shutdown().await.unwrap();
        assert_eq!(read.await.unwrap(), 20);
    }

    /// A client that reads slowly but steadily gets the whole of an answer that takes longer
    /// than the limit.
    #[tokio::test]
    async fn a_steady_reader_has_longer_than_the_limit() {
        const LENGTH: usize = 32 << 20;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut reader = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let limit = Duration::from_millis(300);
        let mut socket = WriteDeadline::with(stream, limit, least_rate_time);
        let read = tokio::spawn(async move {
            let mut piece = vec![0; 256 << 10];
            let mut all = 0;
            while let Ok(n @ 1..) = tokio::io::AsyncReadExt::read(&mut reader, &mut piece).await {
                all += n;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            all
        });
        let started = std::time::Instant::now();
        let chunk = vec![0; 1 << 20];
        for _ in 0..LENGTH >> 20 {
            socket.write_all(&chunk).await.unwrap();
        }
        assert!(started.elapsed() > limit, "too fast to show anything");
        socket.shutdown().await.unwrap();
        assert_eq!(read.await.unwrap(), LENGTH);
    }
}
