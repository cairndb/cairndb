//! A received entry cannot make the core reserve memory by the sizes it claims, nor build a
//! decoded form many times its size. The tests count every allocation of this test program, so
//! they live in a file of their own, and run one at a time.

#![allow(unsafe_code, reason = "a counting allocator over the system one")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use cairndb_core::{Database, Entry, ErrorKind, Location, Schema, TestPlatform};

struct Counting;

static IN_USE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes straight to the system allocator with the same arguments; the
// counters only observe the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps `GlobalAlloc::alloc`'s contract, which `System` shares.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = IN_USE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` above with this `layout`.
        unsafe { System.dealloc(ptr, layout) };
        IN_USE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Arrays nested 70 deep, each claiming nearly a million items, padded to 1 MB so that every
/// claim fits in the bytes that are left.
fn nested_length_claims() -> Vec<u8> {
    const SIZE: usize = 1 << 20;
    let mut bytes = Vec::with_capacity(SIZE);
    for _ in 0..70 {
        let claim = u32::try_from(SIZE - bytes.len() - 64 * 5).expect("fits");
        bytes.push(0x9a); // an array with a 4-byte count
        bytes.extend_from_slice(&claim.to_be_bytes());
    }
    bytes.resize(SIZE, 0x00);
    bytes
}

/// The tests measure the whole program's memory, so they must not run at the same time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Applies `bytes` as one entry, checks it is refused with `invalidEncoding`, and gives the
/// most memory the call held at once beyond what was in use before it.
fn refused_peak(bytes: Vec<u8>) -> usize {
    let _alone = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let schema = Schema::parse(
        r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
            "fields": {"id": {"type": "string"}}}}}"#,
    )
    .expect("schema");
    let platform = Box::new(TestPlatform::new(1000, 1));
    let mut db = Database::open(Location::Memory, "test", &[schema], platform).expect("opens");
    let entry = Entry::from_bytes(bytes);

    let before = IN_USE.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let report = db.apply(&[entry]).expect("apply runs");
    let peak = PEAK.load(Ordering::SeqCst) - before;

    assert_eq!(report.refused.len(), 1);
    assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidEncoding);
    peak
}

#[test]
fn nested_length_claims_reserve_little_memory() {
    let peak = refused_peak(nested_length_claims());
    assert!(
        peak < 16 << 20,
        "refusing a 1 MB entry took {} MB",
        peak >> 20
    );
}

#[test]
fn an_entry_larger_than_a_transaction_may_be_is_refused_before_it_is_decoded() {
    // 100 MB: a flat array of a hundred million zeros, which decoded would take some 3 GB.
    let mut bytes = vec![0x9a];
    let count = u32::try_from(100_000_000).expect("fits");
    bytes.extend_from_slice(&count.to_be_bytes());
    bytes.resize(100_000_005, 0x00);
    let peak = refused_peak(bytes);
    assert!(
        peak < 1 << 20,
        "refusing a 100 MB entry took {} MB",
        peak >> 20
    );
}
