//! Hostile messages against the memory a message takes once read (`spec/sync.md` section 14): deep
//! nesting, many tiny items, and large declared lengths with short bodies. Each is read under an
//! allocator that counts the most bytes held at once, which must stay within a small multiple of
//! the message's own size.
//!
//! One test only: the allocator counts every thread of this binary.

#![cfg(not(target_family = "wasm"))]
// Counting what is allocated needs a global allocator, which is `unsafe` to write. It is sound:
// every call goes to the system allocator unchanged, and only atomic counters are added.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use cairndb_sync::Error;
use cairndb_sync::protocol::{MAX_MESSAGE_BYTES, Message};

/// The system allocator, counting the bytes held now and the most held since the last reset.
/// Each block is counted with what a common allocator adds to it: its size rounded up to 16
/// bytes, and 16 more.
struct Counting;

/// What a block of `size` bytes takes with what the allocator adds.
const fn block(size: usize) -> usize {
    size.next_multiple_of(16) + 16
}

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged; only counters are added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is passed on.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let size = block(layout.size());
            let held = HELD.fetch_add(size, Ordering::SeqCst) + size;
            PEAK.fetch_max(held, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed on.
        unsafe { System.dealloc(pointer, layout) };
        HELD.fetch_sub(block(layout.size()), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The result of reading `bytes`, and the most bytes the read held at once beyond what was held
/// before it.
fn read(bytes: &[u8]) -> (Result<Message, Error>, usize) {
    let before = HELD.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let result = Message::decode(bytes);
    let peak = PEAK.load(Ordering::SeqCst) - before;
    (result, peak)
}

/// The most a read may hold: 4 bytes for each byte of the message, plus 256 KiB, as
/// `Message::decode` promises.
fn allowed(bytes: &[u8]) -> usize {
    4 * bytes.len() + (256 << 10)
}

/// A CBOR head of major type `major` with a 4-byte argument (not in its shortest form when the
/// argument is small; used here only for large ones).
fn head32(major: u8, n: u32) -> Vec<u8> {
    let mut head = vec![(major << 5) | 0x1a];
    head.extend_from_slice(&n.to_be_bytes());
    head
}

/// A shortest-form CBOR head.
fn head(major: u8, n: u64) -> Vec<u8> {
    let major = major << 5;
    match n {
        0..24 => vec![major | u8::try_from(n).unwrap()],
        24..0x100 => vec![major | 0x18, u8::try_from(n).unwrap()],
        0x100..0x1_0000 => [
            vec![major | 0x19],
            u16::try_from(n).unwrap().to_be_bytes().to_vec(),
        ]
        .concat(),
        0x1_0000..0x1_0000_0000 => head32(major >> 5, u32::try_from(n).unwrap()),
        _ => [vec![major | 0x1b], n.to_be_bytes().to_vec()].concat(),
    }
}

/// `[type, 1, syncId, list]`, then `tail`, with a list of `count` copies of `item`.
fn with_list(type_number: u64, item: &[u8], count: usize, tail: &[u8]) -> Vec<u8> {
    let mut bytes = vec![if tail.is_empty() { 0x84 } else { 0x85 }];
    bytes.extend(head(0, type_number));
    bytes.push(0x01);
    bytes.push(0x50);
    bytes.extend([7; 16]);
    bytes.extend(head(4, u64::try_from(count).unwrap()));
    for _ in 0..count {
        bytes.extend_from_slice(item);
    }
    bytes.extend_from_slice(tail);
    bytes
}

/// How many `item`s fill a message to just under 6 MiB.
fn filling(item: &[u8]) -> usize {
    (MAX_MESSAGE_BYTES - 64) / item.len()
}

#[test]
#[allow(clippy::too_many_lines)] // one list of cases
fn hostile_messages_stay_within_a_small_multiple_of_their_size() {
    let mut cases: Vec<(&str, Vec<u8>, Result<(), Error>)> = Vec::new();

    // Deep nesting: 6 MiB of arrays, each holding the next.
    cases.push((
        "arrays nested 6 million deep",
        vec![0x81; MAX_MESSAGE_BYTES],
        Err(Error::Malformed),
    ));
    // An error whose value nests arrays, and a `heads` whose database nests them.
    let mut nested_value = vec![0x84, 0x18, 99, 0x01, 0x01];
    nested_value.extend(vec![0x81; MAX_MESSAGE_BYTES - 6]);
    nested_value.push(0x80);
    cases.push((
        "an error value nested deep",
        nested_value,
        Err(Error::Malformed),
    ));

    // Many tiny items: empty byte strings as batches, entries and reports; `[0, 0]` results.
    let empty = [0x40];
    let n = filling(&empty);
    cases.push((
        "batches: millions of empty byte strings",
        with_list(23, &empty, n, &[0xf4]),
        Err(Error::TooLarge),
    ));
    cases.push((
        "entries: millions of empty byte strings",
        with_list(14, &empty, n, &[0xf4]),
        Err(Error::TooLarge),
    ));
    // Byte strings of 7 bytes: each takes a block of 32 bytes and its 24-byte handle.
    let seven = [0x47, 1, 2, 3, 4, 5, 6, 7];
    cases.push((
        "batches: a million 7-byte strings",
        with_list(23, &seven, filling(&seven), &[0xf4]),
        Err(Error::TooLarge),
    ));
    let mut results = vec![0x83, 0x0c, 0x01];
    let pair = [0x82, 0x00, 0x00];
    let count = filling(&pair);
    results.extend(head(4, u64::try_from(count).unwrap()));
    for _ in 0..count {
        results.extend_from_slice(&pair);
    }
    cases.push(("results: millions of [0, 0]", results, Err(Error::TooLarge)));
    // A `heads` of a million databases, each as small as it can be.
    let database = [[0x85, 0x50].as_slice(), &[1; 16], &[0xa0, 0x80, 0x00, 0xf6]].concat();
    let count = filling(&database);
    let mut heads = vec![0x83, 0x18, 25, 0x00];
    heads.extend(head(4, u64::try_from(count).unwrap()));
    for _ in 0..count {
        heads.extend_from_slice(&database);
    }
    cases.push(("heads: many tiny databases", heads, Err(Error::TooLarge)));
    // The same, each database with one batch head: a tree node for each.
    let database = [
        [0x85, 0x50].as_slice(),
        &[1; 16],
        &[0xa1, 0x50],
        &[2; 16],
        &[0x00, 0x80, 0x00, 0xf6],
    ]
    .concat();
    let count = filling(&database);
    let mut heads = vec![0x83, 0x18, 25, 0x00];
    heads.extend(head(4, u64::try_from(count).unwrap()));
    for _ in 0..count {
        heads.extend_from_slice(&database);
    }
    cases.push((
        "heads: many databases of one batch head",
        heads,
        Err(Error::TooLarge),
    ));
    // A real `heads`: 256 databases, each with a few batch heads and entry heads.
    let mut database = vec![0x85, 0x50];
    database.extend([1; 16]);
    database.push(0xa3);
    for id in 1..=3u8 {
        database.push(0x50);
        database.extend([id; 16]);
        database.extend([0x19, 0x01, 0x00]);
    }
    database.push(0x82);
    for hash in 1..=2u8 {
        database.extend([0x58, 0x20]);
        database.extend([hash; 32]);
    }
    database.extend([0x05, 0xf6]);
    let mut heads = vec![0x83, 0x18, 25, 0x00, 0x99, 0x01, 0x00];
    for _ in 0..256 {
        heads.extend_from_slice(&database);
    }
    cases.push(("heads: 256 real databases", heads, Ok(())));
    // A `fetchBatches` whose vector fills the message, in order: read, and within the bound.
    let count = filling(&[0; 19]);
    let mut since = vec![0x85, 0x16, 0x01, 0x50];
    since.extend([7; 16]);
    since.extend(head(5, u64::try_from(count).unwrap()));
    for i in 0..count {
        since.push(0x50);
        since.extend([0; 8]);
        since.extend(u64::try_from(i).unwrap().to_be_bytes());
        since.extend([0x18, 0x20]);
    }
    since.push(0x01);
    cases.push(("fetchBatches: a vector filling 6 MiB", since, Ok(())));
    // Many fixed ids: a `databases` reply of 6 MiB of sync ids, read within the bound.
    let id = [[0x50].as_slice(), &[3; 16]].concat();
    let count = filling(&id);
    let mut databases = vec![0x83, 0x06, 0x01];
    databases.extend(head(4, u64::try_from(count).unwrap()));
    for _ in 0..count {
        databases.extend_from_slice(&id);
    }
    cases.push(("databases: 6 MiB of sync ids", databases, Ok(())));

    // Large declared lengths with short bodies.
    let short = |claimed: u32| {
        let mut bytes = vec![0x85, 0x17, 0x01, 0x50];
        bytes.extend([7; 16]);
        bytes.extend(head32(4, claimed));
        bytes.extend([0x40; 8]);
        bytes
    };
    cases.push((
        "batches claiming 4 billion",
        short(u32::MAX),
        Err(Error::Malformed),
    ));
    let mut long_bytes = vec![0x84, 0x18, 30, 0x01, 0x50];
    long_bytes.extend([7; 16]);
    long_bytes.extend([0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    long_bytes.extend([0; 32]);
    cases.push((
        "a report claiming 2^64 bytes",
        long_bytes,
        Err(Error::Malformed),
    ));
    let mut long_map = vec![0x85, 0x16, 0x01, 0x50];
    long_map.extend([7; 16]);
    long_map.extend(head32(5, u32::MAX));
    long_map.extend([0; 16]);
    cases.push((
        "a vector claiming 4 billion pairs",
        long_map,
        Err(Error::Malformed),
    ));
    // A claimed length that fits the bytes left, of items that are not there in that form.
    let claimed = MAX_MESSAGE_BYTES - 32;
    let mut zeros = vec![0x85, 0x17, 0x01, 0x50];
    zeros.extend([7; 16]);
    zeros.extend(head32(4, u32::try_from(claimed).unwrap()));
    zeros.resize(MAX_MESSAGE_BYTES, 0);
    cases.push((
        "batches claiming every byte left",
        zeros,
        Err(Error::TooLarge),
    ));

    for (name, bytes, expected) in cases {
        let (result, peak) = read(&bytes);
        assert_eq!(result.map(|_| ()), expected, "{name}");
        assert!(
            peak <= allowed(&bytes),
            "{name}: held {peak} bytes for a message of {}",
            bytes.len()
        );
    }
}
