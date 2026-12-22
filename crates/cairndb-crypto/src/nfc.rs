//! The Unicode normalisation of a passphrase (`spec/encryption.md` section 5.1, kind 2).
//!
//! The tables are those of `unicode-normalization`, and the result is that of its `nfc()`, which
//! the tests compare for every character. This crate does not call `nfc()` because that keeps the
//! tables of the compatibility forms in the program too, about 60 KB nothing here uses: the
//! WebAssembly file is a download.

use unicode_normalization::char::{canonical_combining_class, compose, decompose_canonical};
use zeroize::Zeroizing;

use crate::error::Error;

/// `text` in Unicode NFC. No copy of the text is left in memory but the one returned, which is
/// wiped when it is dropped.
///
/// # Errors
///
/// [`Error::OutOfMemory`] when the device cannot give the memory.
pub(crate) fn nfc(text: &str) -> Result<Zeroizing<String>, Error> {
    // Every buffer gets its full size first, so that none grows and frees a copy unwiped.
    let mut length = 0;
    for c in text.chars() {
        decompose_canonical(c, |_| length += 1);
    }
    let mut chars = Zeroizing::new(Vec::new());
    chars
        .try_reserve_exact(length)
        .map_err(|_| Error::OutOfMemory)?;
    for c in text.chars() {
        decompose_canonical(c, |d| chars.push(d));
    }
    order_marks(&mut chars);
    let kept = compose_in_place(&mut chars);
    let mut normalised = Zeroizing::new(String::new());
    normalised
        .try_reserve_exact(chars[..kept].iter().map(|c| c.len_utf8()).sum())
        .map_err(|_| Error::OutOfMemory)?;
    normalised.extend(&chars[..kept]);
    Ok(normalised)
}

/// Sorts each run of combining marks by combining class, keeping the order of equal ones (the
/// canonical ordering of the Unicode Standard, section 3.11).
fn order_marks(chars: &mut [char]) {
    for marks in chars.split_mut(|&c| canonical_combining_class(c) == 0) {
        // In place: a sort with a buffer would leave a copy of the marks in memory. Its time grows
        // with the square of the run, which is a few marks in any real passphrase (a megabyte of
        // nothing but marks takes seconds), and the passphrase is the app's own.
        for end in 1..marks.len() {
            let class = canonical_combining_class(marks[end]);
            let place = marks[..end].partition_point(|&c| canonical_combining_class(c) <= class);
            marks[place..=end].rotate_right(1);
        }
    }
}

/// Composes each character with the starter before it where Unicode has the two as one and no
/// mark between them blocks it (the canonical composition of the Unicode Standard, section
/// 3.11). Gives how many characters are left, at the front of `chars`.
fn compose_in_place(chars: &mut [char]) -> usize {
    let mut kept = 0;
    // The place of the last starter kept, and the class of the last mark kept after it.
    let mut starter = None;
    let mut last_class = None;
    for i in 0..chars.len() {
        let c = chars[i];
        let class = canonical_combining_class(c);
        if let Some(starter) = starter
            && last_class.is_none_or(|last| last < class)
            && let Some(composed) = compose(chars[starter], c)
        {
            chars[starter] = composed;
            continue;
        }
        if class == 0 {
            starter = Some(kept);
            last_class = None;
        } else {
            last_class = Some(class);
        }
        chars[kept] = c;
        kept += 1;
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::UnicodeNormalization;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[track_caller]
    fn check(text: &str) {
        let expected: String = text.nfc().collect();
        assert_eq!(*nfc(text).unwrap(), expected, "{}", text.escape_unicode());
    }

    /// The characters that normalisation changes, orders or composes, and a few it leaves.
    fn telling_characters() -> Vec<char> {
        let mut parts: Vec<char> = "aqZ1 \u{1100}\u{1161}\u{11a7}\u{11a8}\u{ac00}\u{ac01}"
            .chars()
            .collect();
        for c in '\u{80}'..=char::MAX {
            if canonical_combining_class(c) != 0 {
                parts.push(c);
            }
            let mut decomposed = Vec::new();
            decompose_canonical(c, |d| decomposed.push(d));
            if decomposed != [c] && !('\u{ac00}'..='\u{d7a3}').contains(&c) {
                parts.push(c);
                parts.extend(decomposed);
            }
        }
        parts.sort_unstable();
        parts.dedup();
        parts
    }

    #[test]
    fn every_character_normalises_as_the_library_does() {
        check("");
        for c in '\0'..=char::MAX {
            check(c.encode_utf8(&mut [0; 4]));
            // Its full decomposition composes again.
            let mut decomposed = String::new();
            decompose_canonical(c, |d| decomposed.push(d));
            check(&decomposed);
        }
    }

    #[test]
    fn strings_of_telling_characters_normalise_as_the_library_does() {
        let parts = telling_characters();
        assert!(parts.len() > 2_000, "{}", parts.len());
        // A small generator (xorshift): the same strings on every run.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % below as u64).unwrap()
        };
        for _ in 0..200_000 {
            let length = 1 + next(8);
            // Half of the strings use few characters, so that marks meet a starter they compose
            // with, and marks of equal class meet.
            let window = if next(2) == 0 { parts.len() } else { 40 };
            let from = next(parts.len() - window + 1);
            let text: String = (0..length).map(|_| parts[from + next(window)]).collect();
            check(&text);
        }
    }

    #[test]
    fn long_runs_of_marks_normalise_as_the_library_does() {
        check(&"a\u{301}\u{323}".repeat(100));
        check(&format!("e{}", "\u{301}\u{323}\u{327}".repeat(50)));
        check(&"\u{301}\u{323}".repeat(20));
    }
}
