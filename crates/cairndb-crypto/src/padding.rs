//! Padding (`spec/encryption.md` section 4.4): the Padmé rule, with a minimum.

/// The default padding minimum, in bytes. An app may raise it (option `paddingMinimum`).
pub const DEFAULT_PADDING_MINIMUM: u64 = 4096;

/// Whether an app's padding minimum is allowed (`spec/encryption.md` section 11): a power of
/// two from 4,096 to 1,048,576 bytes.
#[must_use]
pub fn padding_minimum_allowed(minimum: u64) -> bool {
    minimum.is_power_of_two() && (4_096..=1 << 20).contains(&minimum)
}

/// The Padmé length of `length`: `length` rounded up so that its size shows less, by at most
/// about 12 %. For 0 and 1 it is `length` itself. `None` when the result does not fit in a
/// `u64` (only for lengths within 2^57 of `u64::MAX`).
#[must_use]
pub fn padme(length: u64) -> Option<u64> {
    if length < 2 {
        return Some(length);
    }
    let e = length.ilog2();
    let s = e.ilog2() + 1;
    let mask = (1u64 << (e - s)) - 1;
    Some(length.checked_add(mask)? & !mask)
}

/// The padded length of `length`: `max(padme(length), minimum)`. `None` when it does not fit in
/// a `u64`.
///
/// `minimum` is the app's `paddingMinimum` option, which the caller has already checked: a power
/// of two from 4,096 to 1,048,576 (`spec/encryption.md` section 11). This function does not
/// check it.
#[must_use]
pub fn padded_length(length: u64, minimum: u64) -> Option<u64> {
    padme(length).map(|padded| padded.max(minimum))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn the_largest_lengths_do_not_overflow() {
        assert_eq!(padme(u64::MAX), None);
        assert_eq!(padme(1 << 63), Some(1 << 63));
    }

    #[test]
    fn padme_is_at_least_the_length_and_at_most_12_percent_more() {
        for length in (2..100_000).chain([1 << 20, (1 << 20) + 1, 123_456_789]) {
            let padded = padme(length).unwrap();
            assert!(padded >= length);
            assert!(
                (padded - length) * 100 <= length * 12,
                "{length} -> {padded}"
            );
        }
    }
}
