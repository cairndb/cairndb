//! A's database filled with batches, and requests for them whose replies are large.

use std::collections::BTreeMap;
use std::net::TcpStream;

use cairndb_sync::batch::Header;
use cairndb_sync::protocol::{Body as Wire, Message as WireMessage, Outcome, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::{SYNC_ID, request};

/// Fills A's database with 5 MiB of batches, 1 MiB each, so that a `fetchBatches` with `maxBytes`
/// 4 MiB is answered with 4 of them.
pub fn store_batches(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    for number in 1..=5 {
        let header = Header {
            suite: 1,
            sync_id: SYNC_ID,
            device_id: [1; 16],
            number,
            epoch: 1,
        };
        let mut batch = header.to_bytes().to_vec();
        batch.resize(1 << 20, 7);
        let put = Wire::PutBatches {
            sync_id: SYNC_ID,
            batches: vec![batch],
        };
        let stored = Outcome {
            code: 0,
            value: Value::Uint(0),
        };
        assert_eq!(
            request(socket, 100 + u32::try_from(number).unwrap(), put),
            Wire::Results {
                results: vec![stored]
            }
        );
    }
}

/// A `fetchBatches` of the 4 batches that fit in 4 MiB.
pub fn fetch() -> Wire {
    Wire::FetchBatches {
        sync_id: SYNC_ID,
        since: BTreeMap::new(),
        max_bytes: 4 << 20,
    }
}

/// Sends `count` requests of [`fetch`], with ids from 1, and reads no reply.
pub fn ask_for_batches(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>, count: u32) {
    for id in 1..=count {
        let request = WireMessage::new(id, fetch()).encode();
        socket.write(Message::Binary(request.into())).unwrap();
    }
    socket.flush().unwrap();
}
