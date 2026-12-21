//! Tests of the downloads that reads ask for and how they end (`spec/sync.md` section 7.10,
//! "Downloading").

use super::AttachmentManifest;
use super::api;
use super::content_tests::{open, prepare};
use crate::{Error, ErrorKind};

/// Two attachments may name one address with two lengths: each is asked for, and ends, on its
/// own.
#[test]
fn one_address_at_two_lengths_is_two_downloads() {
    let db = open(b'A', false);
    let (_, one) = prepare(&db, 1, "one");
    let (_, content) = prepare(&db, 2, "two");
    let other = AttachmentManifest {
        address: one.address,
        length: one.length + 4_096,
        ..content
    };
    api::want_download(&db, &one);
    api::want_download(&db, &other);
    let wanted = [(one.address, one.length), (one.address, other.length)];
    assert_eq!(api::take_wanted(&db), wanted);
    api::mark_missing(&db, &one.address, one.length, true);
    assert!(!api::is_asked(&db, &one));
    assert!(api::is_asked(&db, &other));
    assert!(api::is_missing(&db, &one.address, one.length));
    assert!(!api::is_missing(&db, &other.address, other.length));
}

/// The error of a download the device could not store stays until the stream is asked for
/// again, or a new host starts.
#[test]
fn a_failed_download_is_forgotten_when_asked_again_or_by_a_new_host() {
    let db = open(b'A', false);
    let (_, one) = prepare(&db, 1, "one");
    let full = Error::new(ErrorKind::Storage, "no room");
    let fail = || {
        api::want_download(&db, &one);
        assert!(api::failure(&db, &one).is_none());
        api::download_failed(&db, &one.address, one.length, &full);
        assert!(!api::is_asked(&db, &one));
        assert!(api::failure(&db, &one).is_some());
    };
    fail();
    fail();
    api::forget_asked(&db);
    assert!(api::failure(&db, &one).is_none());
}
