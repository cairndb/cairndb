//! Tests of the look for content the device does not hold (`spec/sync.md` section 7.10,
//! "Downloading").

use std::collections::BTreeMap;

use super::api::{self, AttachmentPlace, Downloaded};
use super::content_tests::{note, open, prepare, put, set_syncs};
use super::read::ROWS_READ;
use crate::{Database, ErrorKind};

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

/// Content found damaged is no copy: an equal version of it that is not held is looked for. Its
/// bytes stay whatever comes of a download, until good ones are whole.
#[test]
fn damaged_content_is_not_held_and_stays_until_good_bytes_came() {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    set_syncs(&b);
    a.insert("notes", &note("n1")).unwrap();
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    let (_, of_a) = prepare(&a, 1, "same");
    let (_, of_b) = prepare(&b, 2, "same");
    put(&mut a, "n1", "a", &of_a);
    put(&mut b, "n1", "a", &of_b);
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    assert_eq!(not_held(&b, u64::MAX, 100), [], "an equal version is held");
    assert!(api::check_stored(&b, &of_b.address).unwrap());
    let good = vec![2; usize::try_from(of_b.length).unwrap()];
    let held = |b: &Database| {
        let mut out = Vec::new();
        while out.len() < good.len() {
            let before = out.len();
            api::read(b, &of_b.address, before as u64, &mut out).unwrap();
            assert!(out.len() > before, "the content is gone");
        }
        out
    };
    b.conn
        .execute(
            "UPDATE cairn_content_parts SET bytes = zeroblob(length(bytes))",
            [],
        )
        .unwrap();
    let damaged = held(&b);
    assert!(!api::check_stored(&b, &of_b.address).unwrap());
    assert!(api::is_damaged(&b, &of_b.address));
    assert_eq!(not_held(&b, u64::MAX, 100).len(), 1);

    let part = |b: &Database, offset: u64, bytes: &[u8]| {
        api::download_part(b, &of_b.address, of_b.length, offset, bytes)
    };
    let begin = |b: &Database| api::download_begin(b, &of_b.address, of_b.length).unwrap();
    assert_eq!(begin(&b), 0);
    assert_eq!(part(&b, 0, &good[..10]).unwrap(), Downloaded::More(10));
    assert_eq!(begin(&b), 10, "it goes on");
    assert_eq!(
        part(&b, 0, &good).unwrap_err().kind(),
        ErrorKind::InvalidValue
    );
    assert_eq!(part(&b, 10, &damaged[10..]).unwrap(), Downloaded::Mismatch);
    assert_eq!(held(&b), damaged);
    assert_eq!(begin(&b), 0);
    part(&b, 0, &good[..10]).unwrap();
    api::download_drop(&b, &of_b.address, of_b.length).unwrap();
    assert_eq!((begin(&b), held(&b)), (0, damaged));
    assert_eq!(part(&b, 0, &good).unwrap(), Downloaded::Whole);
    assert_eq!(held(&b), good);
    assert!(!api::is_damaged(&b, &of_b.address));
    assert_eq!(not_held(&b, u64::MAX, 100), []);
    let rows: i64 = b
        .conn
        .query_row("SELECT COUNT(*) FROM cairn_contents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);

    // The good bytes are in place, but the storage said that putting them there failed: they are
    // the content now, and ending the repair leaves them.
    let row = b
        .conn
        .query_row("SELECT content FROM cairn_contents", [], |r| r.get(0))
        .unwrap();
    let forget = |b: &Database| {
        let damaged = &mut b.transfers.borrow_mut().damaged;
        damaged.insert(of_b.address, Some(row));
    };
    forget(&b);
    b.end_replacement(&of_b.address).unwrap();
    assert_eq!(held(&b), good);
    forget(&b);
    let done = api::download_finish(&b, &of_b.address, of_b.length).unwrap();
    assert_eq!(done, None);
    assert!(!api::is_damaged(&b, &of_b.address));
    assert_eq!(held(&b), good);
}

/// Device B with a record of `count` attachments, whose content it does not hold.
fn with_many(count: u8) -> Database {
    let mut a = open(b'A', false);
    let mut b = open(b'B', false);
    set_syncs(&b);
    a.insert("notes", &note("n1")).unwrap();
    for n in 0..count {
        let (_, m) = prepare(&a, n, &format!("content {n}"));
        put(&mut a, "n1", &format!("a{n:03}"), &m);
    }
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    b
}

/// How many attachment rows `step` reads.
fn rows_read(step: impl FnOnce()) -> usize {
    ROWS_READ.set(0);
    step();
    ROWS_READ.get()
}

/// A list of a record's attachments, a look for content not held, and a step for each one read a
/// number of rows in step with the attachments, not with their square.
#[test]
fn many_attachments_of_one_record_cost_in_step_with_their_number() {
    const MANY: u8 = 60;
    let count = usize::from(MANY);
    let mut b = with_many(MANY);
    let all = api::all_manifests(&b, "notes", "n1").unwrap();
    assert_eq!(all.len(), count);
    assert_eq!(
        all.iter().map(|(info, _)| info).collect::<Vec<_>>(),
        api::attachments(&b, "notes", "n1")
            .unwrap()
            .iter()
            .collect::<Vec<_>>()
    );
    for (info, manifests) in &all {
        let one = api::manifests(&b, "notes", "n1", &info.id).unwrap();
        assert_eq!((manifests.len(), one.len()), (1, 1));
        assert_eq!(manifests[0].address, one[0].address);
    }
    let list = rows_read(|| drop(api::all_manifests(&b, "notes", "n1").unwrap()));
    assert_eq!(list, count, "a list");
    for scan in [7, 1_000] {
        let look = rows_read(|| assert_eq!(not_held(&b, u64::MAX, scan).len(), count));
        assert_eq!(look, count, "a look, {scan} at a time");
    }
    let removals = rows_read(|| {
        b.write(|tx| {
            for (info, _) in &all {
                api::remove(tx, "notes", "n1", &info.id)?;
            }
            Ok(())
        })
        .unwrap();
    });
    assert_eq!(removals, count, "removing each");
}
