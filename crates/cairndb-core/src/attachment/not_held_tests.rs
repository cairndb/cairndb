//! Tests of the look for content the device does not hold (`spec/sync.md` section 7.10,
//! "Downloading").

use std::collections::BTreeMap;

use super::api::{self, AttachmentPlace};
use super::content_tests::{note, open, prepare, put, set_syncs};
use crate::Database;

/// Every stream not held, of content up to `up_to` bytes, a page of `scan` at a time.
fn not_held(db: &Database, up_to: u64, scan: usize) -> Vec<([u8; 32], u64)> {
    let mut found = Vec::new();
    let mut after: Option<AttachmentPlace> = None;
    loop {
        let page = api::not_held(db, up_to, after.as_ref(), scan).unwrap();
        found.extend(page.found);
        match page.next {
            Some(next) => after = Some(next),
            None => return found,
        }
    }
}

/// B, which took in A's records: each attachment shown is found once, whatever the page, up to
/// the size asked; a version replaced, one removed and one whose content is held are not.
#[test]
fn content_shown_and_not_held_is_found_a_page_at_a_time() {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    set_syncs(&b);
    for key in ["n1", "n2", "n3"] {
        a.insert("notes", &note(key)).unwrap();
    }
    let (_, old) = prepare(&a, 1, "old");
    let (_, new) = prepare(&a, 2, "new");
    let (_, large) = prepare(&a, 3, "larger");
    let (_, removed) = prepare(&a, 4, "gone");
    put(&mut a, "n1", "a", &old);
    put(&mut a, "n1", "a", &new);
    put(&mut a, "n2", "b", &large);
    put(&mut a, "n3", "c", &removed);
    a.write(|tx| api::remove(tx, "notes", "n3", "c")).unwrap();
    assert!(!api::take_named(&b));
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    assert!(api::take_named(&b));
    assert!(!api::take_named(&b));
    let (new, large) = ((new.address, new.length), (large.address, large.length));
    for scan in [1, 2, 100] {
        assert_eq!(not_held(&b, u64::MAX, scan), [new, large], "{scan}");
        assert_eq!(not_held(&b, 3, scan), [new], "{scan}");
    }
    // A holds them all; in a local-only collection nothing is looked for.
    set_syncs(&a);
    assert_eq!(not_held(&a, u64::MAX, 100), []);
    let mut local = open(b'L', true);
    set_syncs(&local);
    local.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&local, 5, "here");
    put(&mut local, "n1", "a", &m);
    local
        .conn
        .execute("DELETE FROM cairn_contents", [])
        .unwrap();
    assert_eq!(not_held(&local, u64::MAX, 100), []);
}

/// With `attachmentStore` `none` kept in the file, there is no remote store: nothing is to
/// upload and nothing is released.
#[test]
fn without_a_store_nothing_is_uploaded_or_released() {
    let mut db = open(b'A', false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let (_, m) = prepare(&db, 1, "one");
    put(&mut db, "n1", "a", &m);
    assert_eq!(api::to_upload(&db, 10).unwrap().len(), 1);
    assert!(api::uploading(&db, &m.address).unwrap());
    let none = crate::SyncChange::Meta(crate::SyncMeta::AttachmentStore, Some(b"none"));
    db.write_sync(&[none]).unwrap();
    assert!(!api::has_store(&db).unwrap());
    assert_eq!(api::to_upload(&db, 10).unwrap(), []);
    assert_eq!(api::upload_totals(&db).unwrap(), (0, 0));
    assert!(!api::uploading(&db, &m.address).unwrap());
    api::uploaded(&db, &m.address).unwrap();
    assert!(!api::release(&db, &m.address).unwrap());
    let sync = crate::SyncChange::Meta(crate::SyncMeta::AttachmentStore, None);
    db.write_sync(&[sync]).unwrap();
    assert!(api::release(&db, &m.address).unwrap());
}
