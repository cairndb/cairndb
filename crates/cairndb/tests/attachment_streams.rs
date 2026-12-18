//! The core restates the length of an attachment's encrypted stream, since it cannot use the
//! cryptography crate (`crates/cairndb-core/src/attachment/stream_length.rs`). This test,
//! which sees both crates, checks the two agree for every padding minimum.

#![cfg(feature = "encryption")]

use std::convert::Infallible;

use cairndb_core::attachments::stream_length;
use cairndb_crypto::{Key, RandomSource, encrypt_stream};

/// Random bytes that are not random: the stream's length does not depend on them.
struct Zeros;

impl RandomSource for Zeros {
    type Error = Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Infallible> {
        bytes.fill(0);
        Ok(())
    }
}

#[test]
fn the_cores_stream_lengths_are_the_cryptography_crates() {
    let key = Key::from_bytes([7; 32]);
    let sizes = [
        0_usize, 1, 100, 4_087, 4_088, 4_089, 65_527, 65_528, 65_536, 150_000, 300_000,
    ];
    for minimum in (12..=20).map(|shift| 1_u64 << shift) {
        for size in sizes {
            let content = vec![1_u8; size];
            let stream = encrypt_stream(&key, &content, minimum, &Zeros).unwrap();
            assert_eq!(
                stream_length(size as u64, minimum),
                Some(stream.len() as u64),
                "size {size}, minimum {minimum}"
            );
        }
    }
}
