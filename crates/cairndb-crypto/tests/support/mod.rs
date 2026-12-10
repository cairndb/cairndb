//! What the tests share: a random source that gives fixed bytes.

use std::cell::RefCell;

/// A random source that gives the bytes it was made with, so that a seal matches a vector.
pub struct Fixed(pub RefCell<Vec<u8>>);

impl cairndb_crypto::RandomSource for Fixed {
    type Error = &'static str;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let mut source = self.0.borrow_mut();
        if source.len() < bytes.len() {
            return Err("no random bytes left");
        }
        bytes.copy_from_slice(&source.drain(..bytes.len()).collect::<Vec<_>>());
        Ok(())
    }
}
