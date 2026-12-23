//! The relay's own logic (`cairndb-relay`) over a store in memory, as the protocol test sees a
//! relay: devices by their place, each on its own connection and address. A connection the relay
//! closes comes to the device as an empty message after the relay's last, so the device reads
//! what was sent before the close (a `goodbye`), then learns the connection closed.
//!
//! Now and then a request of the exchange is refused for a while (`rateLimited`), as a busy
//! relay does, before it reaches the relay.

use std::net::{IpAddr, Ipv4Addr};

use cairndb_crypto::RandomSource;
use cairndb_relay::{MemoryStore, Output, Relay as Logic, Settings};
use cairndb_sync::device_list::{Entry, Kind};
use cairndb_sync::protocol::{Body, ErrorCode, Message, Outcome, Value};

/// The relay's public origin.
pub const ORIGIN: &str = "https://relay.example.org";

pub struct Relay {
    logic: Logic<MemoryStore>,
    devices: usize,
    /// How many more entries that remove nothing are refused with `listChanged`, as on a list
    /// that has as many heads as the relay takes (6.7).
    pub many_heads: u32,
}

/// Messages to devices by place; an empty one closes the device's connection.
type Out = Vec<(usize, Vec<u8>)>;

impl Relay {
    pub fn new(devices: usize) -> Self {
        let settings = Settings::new(ORIGIN);
        Self {
            logic: Logic::new(settings, MemoryStore::new()),
            devices,
            many_heads: 0,
        }
    }

    /// Room for one more device's connection; returns its place.
    pub fn add_device(&mut self) -> usize {
        self.devices += 1;
        self.devices - 1
    }

    /// Device `at` connects: the relay sends a `challenge` at once.
    pub fn connect(&mut self, at: usize, now: u64, random: &impl RandomSource) -> Out {
        let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, u8::try_from(at).unwrap()));
        let outputs = self
            .logic
            .connect(at as u64, address, None, now, random)
            .expect("the relay is open");
        to_devices(outputs)
    }

    pub fn disconnect(&mut self, at: usize, now: u64) {
        self.logic.close(at as u64, now);
    }

    /// Device `at` still sends a long message.
    pub fn still_there(&mut self, at: usize, now: u64) {
        self.logic.still_there(at as u64, now);
    }

    /// A message from device `at`: the reply to it, and what it leads to.
    pub fn receive(
        &mut self,
        at: usize,
        bytes: &[u8],
        now: u64,
        random: &impl RandomSource,
    ) -> Out {
        if let Ok(Message { request_id, body }) = Message::decode(bytes) {
            let mut roll = [0];
            random.fill_random(&mut roll).ok();
            let exchange = matches!(
                body,
                Body::AppendEntries { .. }
                    | Body::PutBatches { .. }
                    | Body::FetchBatches { .. }
                    | Body::FetchEntries { .. }
            );
            if exchange && roll[0] < 16 {
                let busy = Body::Error {
                    code: ErrorCode::RateLimited.code(),
                    value: Value::Uint(500),
                };
                return vec![(at, Message::new(request_id, busy).encode())];
            }
            if let Body::AppendEntries {
                entries, grants, ..
            } = &body
                && self.many_heads > 0
                && entries.first().is_some_and(|entry| {
                    let entry = Entry::decode(entry).unwrap();
                    matches!(entry.body().kind, Kind::AddDevice { .. } | Kind::Rotate(_))
                })
            {
                self.many_heads -= 1;
                let refused = Outcome {
                    code: ErrorCode::ListChanged.code(),
                    value: Value::Null,
                };
                let results = vec![refused; entries.len() + grants.len()];
                let answer = Body::Results { results };
                return vec![(at, Message::new(request_id, answer).encode())];
            }
        }
        to_devices(self.logic.receive(at as u64, bytes, now, random))
    }

    /// Time moves on: pushes held back, and connections the relay closes.
    pub fn tick(&mut self, now: u64) -> Out {
        to_devices(self.logic.tick(now))
    }
}

fn to_devices(outputs: Vec<Output>) -> Out {
    outputs
        .into_iter()
        .map(|output| match output {
            Output::Send { to, message } => (usize::try_from(to).unwrap(), message),
            Output::Close { connection, .. } => (usize::try_from(connection).unwrap(), Vec::new()),
        })
        .collect()
}
