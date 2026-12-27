//! The bytes that go between the devices and the relay, by message, for `compression.rs` and the
//! tables of `sizes.rs`. They are the bytes of the messages and of the blobs' content: TLS,
//! WebSocket frames and HTTP headers are not in them.

use super::*;

/// Which way bytes went, as the device sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Way {
    Up,
    Down,
}

/// The messages of one type a device sent or was sent.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Count {
    pub(crate) messages: u64,
    pub(crate) bytes: u64,
}

/// The bytes counted since [`Traffic::reset`], by device, way and type of message.
#[derive(Debug, Default)]
pub(crate) struct Traffic {
    counts: BTreeMap<(usize, Way, &'static str), Count>,
}

impl Traffic {
    /// Counts a message; an empty one stands for a closed connection.
    pub(crate) fn message(&mut self, at: usize, way: Way, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.add(at, way, name(bytes), bytes.len());
        }
    }

    pub(crate) fn request(&mut self, at: usize, blob: &Blob) {
        if let Blob::Put { bytes, .. } | Blob::PutPart { bytes, .. } = blob {
            self.add(at, Way::Up, "blob", bytes.len());
        }
    }

    pub(crate) fn answer(&mut self, at: usize, answer: &BlobAnswer) {
        if let BlobAnswer::Bytes(bytes) | BlobAnswer::Part { bytes, .. } = answer {
            self.add(at, Way::Down, "blob", bytes.len());
        }
    }

    pub(crate) fn reset(&mut self) {
        self.counts.clear();
    }

    /// All the bytes device `at` moved one way.
    pub(crate) fn total(&self, at: usize, way: Way) -> u64 {
        self.of(at, way).map(|(_, count)| count.bytes).sum()
    }

    /// What device `at` moved one way, by type of message.
    pub(crate) fn of(&self, at: usize, way: Way) -> impl Iterator<Item = (&'static str, Count)> {
        self.counts
            .range((at, way, "")..)
            .take_while(move |((a, w, _), _)| (*a, *w) == (at, way))
            .map(|((_, _, name), count)| (*name, *count))
    }

    fn add(&mut self, at: usize, way: Way, name: &'static str, bytes: usize) {
        let count = self.counts.entry((at, way, name)).or_default();
        count.messages += 1;
        count.bytes += bytes as u64;
    }
}

/// The name of a message's type (`spec/sync.md` section 5.2), the first item of its array.
fn name(message: &[u8]) -> &'static str {
    let kind = match message {
        [_, 0x18, kind, ..] | [_, kind, ..] => *kind,
        _ => return "?",
    };
    match kind {
        12 => "results",
        20 => "putBatches",
        22 => "fetchBatches",
        23 => "batches",
        25 => "heads",
        30 => "putReport",
        31 => "fetchReports",
        32 => "reports",
        60 => "ping",
        61 => "pong",
        98 => "ok",
        1..=6 => "login",
        11 => "appendEntries",
        10..=16 => "device list",
        40..=42 => "snapshot header",
        50..=52 => "pairing",
        _ => "other",
    }
}
