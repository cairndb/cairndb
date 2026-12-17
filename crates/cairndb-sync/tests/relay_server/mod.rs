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
use cairndb_sync::protocol::{Body, ErrorCode, Message, Value};

/// The relay's public origin.
pub const ORIGIN: &str = "https://relay.example.org";

pub struct Relay {
    logic: Logic<MemoryStore>,
    devices: usize,
    /// The small relay of `tests/relay` instead, for the two tests that do not yet pass
    /// through the relay's logic (see [`Relay::test_relay`]).
    small: Option<super::relay::Relay>,
}

/// Messages to devices by place; an empty one closes the device's connection.
type Out = Vec<(usize, Vec<u8>)>;

impl Relay {
    pub fn new(devices: usize) -> Self {
        // No race window: a removed device's login is refused at once. Within the window the
        // relay lets it log in to send a racing removal, and refuses its other requests; how a
        // device that has none to send takes that is not settled yet (`relay/server/README.md`).
        let settings = Settings {
            race_window: 0,
            ..Settings::new(ORIGIN)
        };
        Self {
            logic: Logic::new(settings, MemoryStore::new()),
            devices,
            small: None,
        }
    }

    /// The small relay of `tests/relay` (no race window, no closes, no `goodbye`), as the
    /// protocol test used before the relay's logic existed.
    ///
    /// TODO(device-side fix): only `a_reset_brings_a_removed_device_back` and
    /// `a_removed_device_learns_of_a_reset_at_its_daily_login` use it. Through the relay's
    /// logic a removed device that learns of its removal from the relay alone (`goodbye`, a
    /// refused login) logs in again on `syncNow` and never reports `reinstated`, and one reset
    /// case does not converge (`relay/server/README.md`, "Known gaps"). Once the device's
    /// machine is fixed, move both tests to [`Relay::new`] and drop this.
    pub fn test_relay(devices: usize) -> Self {
        Self {
            small: Some(super::relay::Relay::new(devices)),
            ..Self::new(devices)
        }
    }

    /// Room for one more device's connection; returns its place.
    pub fn add_device(&mut self) -> usize {
        if let Some(relay) = &mut self.small {
            relay.add_device();
        }
        self.devices += 1;
        self.devices - 1
    }

    /// Device `at` connects: the relay sends a `challenge` at once.
    pub fn connect(&mut self, at: usize, now: u64, random: &impl RandomSource) -> Out {
        if let Some(relay) = &mut self.small {
            return relay.connect(at, random);
        }
        let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, u8::try_from(at).unwrap()));
        let outputs = self
            .logic
            .connect(at as u64, address, None, now, random)
            .expect("the relay is open");
        to_devices(outputs)
    }

    pub fn disconnect(&mut self, at: usize, now: u64) {
        if let Some(relay) = &mut self.small {
            return relay.disconnect(at);
        }
        self.logic.close(at as u64, now);
    }

    /// A message from device `at`: the reply to it, and what it leads to.
    pub fn receive(
        &mut self,
        at: usize,
        bytes: &[u8],
        now: u64,
        random: &impl RandomSource,
    ) -> Out {
        if let Some(relay) = &mut self.small {
            return relay.receive(at, bytes, random);
        }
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
        }
        to_devices(self.logic.receive(at as u64, bytes, now, random))
    }

    /// Time moves on: pushes held back, and connections the relay closes.
    pub fn tick(&mut self, now: u64) -> Out {
        if self.small.is_some() {
            return Vec::new();
        }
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
