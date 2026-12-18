//! The memory an import takes for one line, measured by counting this program's allocations.
//! One test only, so no other test allocates meanwhile.

#![allow(unsafe_code, reason = "a counting allocator over the system one")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use cairndb_core::{Database, ErrorKind, ImportOptions, Location, Schema, TestPlatform};
use serde_json::json;

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes straight to the system allocator with the same arguments; the
// counters only observe the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps `GlobalAlloc::alloc`'s contract, which `System` shares.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = NOW.fetch_add(layout.size(), SeqCst) + layout.size();
            PEAK.fetch_max(now, SeqCst);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: `p` came from `alloc` above with this `layout`.
        unsafe { System.dealloc(p, layout) };
        NOW.fetch_sub(layout.size(), SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MAX: usize = 1 << 20;
const HEADER: &str =
    r#"{"cairndbExport":1,"collections":["items"],"database":"shop","schemaVersion":1}"#;

/// Imports `values` (the JSON of a record's values) padded to just under [`MAX`] bytes, and
/// gives the result and the most memory it took, as a multiple of [`MAX`].
fn import(values: &str) -> (Result<(), ErrorKind>, f64) {
    let schema = json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } } } });
    let mut db = Database::open(
        Location::Memory,
        "shop",
        &[Schema::from_json(&schema).unwrap()],
        Box::new(Arc::new(TestPlatform::new(1_000, 1))),
    )
    .unwrap();
    let mut line = format!(r#"{{"collection":"items","key":"a","values":{values}}}"#);
    assert!(line.len() < MAX, "{} bytes", line.len());
    line.extend(std::iter::repeat_n(' ', MAX - 1 - line.len()));
    let input = format!("{HEADER}\n{line}\n");
    let options = ImportOptions::default().with_max_line_bytes(MAX);
    let base = NOW.load(SeqCst);
    PEAK.store(base, SeqCst);
    let result = db
        .import_with(&options, &mut Cursor::new(input.as_bytes()))
        .map(|_| ())
        .map_err(|e| e.kind());
    #[allow(clippy::cast_precision_loss)]
    let times = (PEAK.load(SeqCst) - base) as f64 / MAX as f64;
    (result, times)
}

/// As many values as the limit allows, less a few for the line around them.
fn many() -> usize {
    MAX / 16 - 16
}

#[test]
fn a_line_takes_at_most_about_twenty_times_its_limit() {
    // Unknown fields are refused before anything of them is copied: about the parsed line only.
    let keys: Vec<String> = (0..many() / 2).map(|i| format!(r#""{i:x}":0"#)).collect();
    let (result, times) = import(&format!(r#"{{"zzz":{{{}}}}}"#, keys.join(",")));
    assert_eq!(result, Err(ErrorKind::InvalidValue));
    assert!(
        times < 6.0,
        "an unknown object took {times:.1} times the limit"
    );

    // The worst case known: a set of many short strings, stored.
    let tags: Vec<String> = (0..many()).map(|i| format!(r#""{i:x}""#)).collect();
    let (result, times) = import(&format!(r#"{{"tags":[{}]}}"#, tags.join(",")));
    assert_eq!(result, Ok(()));
    assert!(times < 20.0, "a set took {times:.1} times the limit");
}
