//! [`WriteDeadline`]: a connection's socket, on which writing one answer may take at most a
//! minute, so that a client that reads slowly or not at all cannot hold the answer's memory.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Sleep;

/// How long writing an answer may take, from its first byte until all of it has gone out:
/// 4 MiB, the most of one, at about 70 KB a second.
const WRITE_DEADLINE: Duration = Duration::from_secs(60);

/// A socket whose writes fail with `TimedOut` once its limit ([`WRITE_DEADLINE`]) has passed
/// since the first write that is not yet flushed out. HTTP writes an answer, then flushes it;
/// a WebSocket flushes each message.
pub(super) struct WriteDeadline {
    stream: TcpStream,
    limit: Duration,
    /// Running from the first write since the last flush.
    deadline: Option<Pin<Box<Sleep>>>,
}

impl WriteDeadline {
    pub(super) fn new(stream: TcpStream) -> Self {
        Self::with(stream, WRITE_DEADLINE)
    }

    fn with(stream: TcpStream, limit: Duration) -> Self {
        Self {
            stream,
            limit,
            deadline: None,
        }
    }

    /// Starts the deadline if it is not running; `TimedOut` once it has passed. While a write
    /// waits, the deadline's timer wakes the task when it passes.
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let deadline = self
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.limit)));
        if deadline.as_mut().poll(cx).is_ready() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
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
        Pin::new(&mut this.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check(cx)?;
        Pin::new(&mut this.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check(cx)?;
        let flushed = Pin::new(&mut this.stream).poll_flush(cx);
        if matches!(flushed, Poll::Ready(Ok(()))) {
            this.deadline = None;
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
        let mut socket = WriteDeadline::with(stream, Duration::from_millis(300));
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
        let mut socket = WriteDeadline::with(stream, Duration::from_millis(300));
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
}
