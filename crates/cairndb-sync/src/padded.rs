//! The padded plaintext that sealed batches and reports share (`spec/encryption.md` sections 4.4
//! and 9.2, `spec/sync.md` section 8.1): `length (u32) || inner`, followed by zeros up to
//! `max(padme(4 + length), minimum)`.

use cairndb_crypto::padded_length;

/// `length (u32) || inner`, padded with zeros. `minimum` is the app's `paddingMinimum`, which
/// its owner has checked.
///
/// # Panics
///
/// When `inner` is 4 GiB or longer: callers bound it far below that (5 MiB for a batch).
pub(crate) fn pad(inner: &[u8], minimum: u64) -> Vec<u8> {
    let length = u32::try_from(inner.len()).expect("a padded object's content is under 4 GiB");
    let padded = padded_length(4 + u64::from(length), minimum)
        .and_then(|padded| usize::try_from(padded).ok())
        .expect("the padded length of under 4 GiB fits in memory's lengths");
    let mut plaintext = Vec::with_capacity(padded);
    plaintext.extend_from_slice(&length.to_be_bytes());
    plaintext.extend_from_slice(inner);
    plaintext.resize(padded, 0);
    plaintext
}

/// The `inner` of a padded plaintext, or `None` if its length does not fit or its padding is
/// not all zeros. No particular padded length is required: the sender's minimum is its own.
pub(crate) fn unpad(plaintext: &[u8]) -> Option<&[u8]> {
    let (length, rest) = plaintext.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    if length > rest.len() {
        return None;
    }
    let (inner, padding) = rest.split_at(length);
    padding.iter().all(|&byte| byte == 0).then_some(inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn padding_reads_back_and_is_checked() {
        let plaintext = pad(b"abc", 4096);
        assert_eq!(plaintext.len(), 4096);
        assert_eq!(unpad(&plaintext), Some(&b"abc"[..]));

        let mut changed = plaintext.clone();
        changed[100] = 1;
        assert_eq!(unpad(&changed), None, "padding that is not zeros");
        let mut long = plaintext.clone();
        long[..4].copy_from_slice(&4093u32.to_be_bytes());
        assert_eq!(unpad(&long), None, "a length that does not fit");
        assert_eq!(unpad(&plaintext[..3]), None, "no length");
        assert_eq!(
            unpad(&plaintext[..7]),
            Some(&b"abc"[..]),
            "no padding at all"
        );
    }
}
