//! A device's WebSocket on the runtime: thousands of them wait at the cost of a task each.

use std::io::{self, ErrorKind, Read, Write};

use tokio::net::TcpStream;
use tungstenite::client::{IntoClientRequest, client_with_config};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error, HandshakeError, Message, WebSocket};

/// The header that gives the relay a device's address, as a proxy in front of it does.
pub const ADDRESS_HEADER: &str = "X-Forwarded-For";
/// What a device's WebSocket reads at once: little, so that thousands of them hold little.
const READ_BUFFER: usize = 4 << 10;

/// A TCP connection whose reads and writes fail with `WouldBlock` rather than wait.
struct Stream(TcpStream);

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buffer)
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.try_write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// An open WebSocket to the relay.
pub struct Socket {
    inner: WebSocket<Stream>,
    /// Whether a part of what was sent still waits for the network to take it.
    unsent: bool,
}

impl Socket {
    /// Connects to the relay on `port` as a device at `address`; the reason when it does not
    /// open.
    pub async fn open(port: u16, address: String) -> Result<Self, String> {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| e.to_string())?;
        stream.set_nodelay(true).map_err(|e| e.to_string())?;
        let mut request = format!("ws://127.0.0.1:{port}/v1/sync")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(ADDRESS_HEADER, address.parse().unwrap());
        let config = WebSocketConfig::default()
            .read_buffer_size(READ_BUFFER)
            .write_buffer_size(0);
        let mut shaking = client_with_config(request, Stream(stream), Some(config));
        loop {
            match shaking {
                Ok((inner, _)) => {
                    return Ok(Self {
                        inner,
                        unsent: false,
                    });
                }
                Err(HandshakeError::Interrupted(middle)) => {
                    // The request is a few hundred bytes, which the network takes at once: what
                    // the handshake waits for is the answer.
                    let ready = middle.get_ref().get_ref().0.readable().await;
                    ready.map_err(|e| e.to_string())?;
                    shaking = middle.handshake();
                }
                Err(HandshakeError::Failure(error)) => return Err(error.to_string()),
            }
        }
    }

    /// The next binary message; `None` once the connection is closed. Nothing is lost when it
    /// is dropped before it is ready.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            match self.inner.read() {
                Ok(Message::Binary(bytes)) => return Some(bytes.into()),
                Ok(_) => continue,
                Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
            let stream = &self.inner.get_ref().0;
            if self.unsent {
                tokio::select! {
                    ready = stream.readable() => ready.ok()?,
                    ready = stream.writable() => {
                        ready.ok()?;
                        let flushed = self.inner.flush();
                        self.unsent = still_unsent(flushed).ok()?;
                    }
                }
            } else {
                stream.readable().await.ok()?;
            }
        }
    }

    /// Sends a binary message; what the network does not take now goes while
    /// [`Socket::next`] waits. An error means that the connection is closed.
    pub fn send(&mut self, bytes: Vec<u8>) -> Result<(), Box<Error>> {
        let sent = self.inner.send(Message::Binary(bytes.into()));
        self.unsent = still_unsent(sent)?;
        Ok(())
    }
}

/// Whether a write left something that the network did not take.
fn still_unsent(written: tungstenite::Result<()>) -> Result<bool, Box<Error>> {
    match written {
        Ok(()) => Ok(false),
        Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(Box::new(error)),
    }
}
