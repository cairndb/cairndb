//! What stands for a long output of a step where its value is not kept
//! (`spec/storage.md` section 13).
//!
//! A step can give each of many small writes a value as large as the record. So a long value is
//! kept only while no later write replaces it, and is otherwise worked out again by running the
//! step. The stand-in names the value it stands for: a function or merge rule that now fails,
//! is missing or gives something else is noticed, whichever step it feeds.

use std::borrow::Cow;

use sha2::{Digest, Sha256};

/// The longest value, in bytes, that is always kept with its write.
pub(crate) const KEPT: usize = 256;

/// The first byte of a stand-in: no CBOR item starts with it.
const MARK: u8 = 0xff;

/// Stands for the base of a conflict that cannot be worked out again and is not one write's
/// value: the mark alone.
pub(crate) const UNKNOWN: &[u8] = &[MARK];

/// The stand-in of `value`: the mark, then the SHA-256 of the value.
pub(crate) fn of(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(33);
    out.push(MARK);
    out.extend_from_slice(&Sha256::digest(value));
    out
}

/// Whether `stored` is a stand-in, not a value.
pub(crate) fn is_one(stored: &[u8]) -> bool {
    stored.first() == Some(&MARK)
}

/// `stored`, a value or a stand-in, as it is where long values are not kept: two of these are
/// equal exactly when the values are.
pub(crate) fn short(stored: &[u8]) -> Cow<'_, [u8]> {
    if stored.len() > KEPT {
        Cow::Owned(of(stored))
    } else {
        Cow::Borrowed(stored)
    }
}
