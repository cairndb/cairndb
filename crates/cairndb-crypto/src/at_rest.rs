//! Pages and WAL frames of an encrypted database file (`spec/encryption.md` sections 5.3 and
//! 5.4): sealed in place with the page key, the nonce and the tag in the page's reserved bytes.
//!
//! Pages and frames carry no key commitment: only one device holds the file key. The associated
//! data binds each to its file id and its place (the page number, or the frame's index and the
//! WAL header's salts), so a page or frame cannot be moved to another place or another file.

use chacha20poly1305::{AeadInOut, KeyInit, Tag, XChaCha20Poly1305, XNonce};

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::grant::SUITE_1;
use crate::key::Key;
use crate::kind::AtRestKind;
use crate::random::RandomSource;
use crate::seal::NONCE_LENGTH;

/// The bytes reserved at the end of every page of an encrypted database: the nonce (24) and the
/// tag (16).
pub const PAGE_RESERVED_BYTES: usize = 40;

/// The length of a WAL frame's header, which is sealed with its page.
pub const WAL_FRAME_HEADER_LENGTH: usize = 24;

const TAG_LENGTH: usize = 16;

/// The key that seals the pages and WAL frames of one database file:
/// `derive(file key, "file-pages", file id)`. Its key is wiped when it is dropped.
pub struct PageKey {
    cipher: XChaCha20Poly1305,
    file_id: [u8; 16],
}

impl PageKey {
    /// The page key of the file with `file_key` and `file_id`.
    #[must_use]
    pub fn new(file_key: &Key, file_id: [u8; 16]) -> Self {
        let key = derive(file_key.as_bytes(), DeriveLabel::FilePages, &file_id);
        Self {
            // Borrowed, not copied, so that no copy of the key outlives `key`.
            cipher: XChaCha20Poly1305::new(<&chacha20poly1305::Key>::from(key.as_bytes())),
            file_id,
        }
    }

    /// Seals page `number` (page 1 first) in place: `page` is the plain page, whose last
    /// [`PAGE_RESERVED_BYTES`] bytes are zeros, and becomes the bytes on disk, `C || N || T`.
    /// The nonce is 24 bytes from `random`.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; `page` is then unchanged.
    ///
    /// # Panics
    ///
    /// When `page` is not longer than [`PAGE_RESERVED_BYTES`], or its reserved bytes are not
    /// zeros: the caller checks the page first.
    pub fn seal_page<R: RandomSource + ?Sized>(
        &self,
        number: u32,
        page: &mut [u8],
        random: &R,
    ) -> Result<(), R::Error> {
        self.seal(&self.page_aad(number), page, random)
    }

    /// Opens page `number` in place: `page` holds the bytes on disk, and becomes the plain page
    /// with its reserved bytes as zeros.
    ///
    /// # Errors
    ///
    /// [`Error::Tag`] when the page does not open (changed, damaged, torn, of another file or
    /// another place, or sealed under another key); `page` is then unchanged.
    ///
    /// # Panics
    ///
    /// When `page` is not longer than [`PAGE_RESERVED_BYTES`].
    pub fn open_page(&self, number: u32, page: &mut [u8]) -> Result<(), Error> {
        self.open(&self.page_aad(number), page)
    }

    /// Seals WAL frame `index` (the first frame after the WAL header is 0) in place: `frame` is
    /// the frame header followed by the plain page, whose last [`PAGE_RESERVED_BYTES`] bytes are
    /// zeros. `salts` are bytes 16 to 23 of the WAL header as it is on disk.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; `frame` is then unchanged.
    ///
    /// # Panics
    ///
    /// As [`PageKey::seal_page`].
    pub fn seal_frame<R: RandomSource + ?Sized>(
        &self,
        index: u32,
        salts: &[u8; 8],
        frame: &mut [u8],
        random: &R,
    ) -> Result<(), R::Error> {
        self.seal(&self.frame_aad(index, *salts), frame, random)
    }

    /// Opens WAL frame `index` in place, as [`PageKey::open_page`] opens a page.
    ///
    /// # Errors
    ///
    /// [`Error::Tag`] when the frame does not open; `frame` is then unchanged.
    ///
    /// # Panics
    ///
    /// When `frame` is not longer than [`PAGE_RESERVED_BYTES`].
    pub fn open_frame(&self, index: u32, salts: &[u8; 8], frame: &mut [u8]) -> Result<(), Error> {
        self.open(&self.frame_aad(index, *salts), frame)
    }

    /// `0x01 || suite id || file id || n (u32)`.
    fn page_aad(&self, number: u32) -> [u8; 23] {
        let mut aad = [0; 23];
        aad[0] = AtRestKind::Page.byte();
        aad[1..3].copy_from_slice(&SUITE_1.to_be_bytes());
        aad[3..19].copy_from_slice(&self.file_id);
        aad[19..].copy_from_slice(&number.to_be_bytes());
        aad
    }

    /// `0x02 || suite id || file id || i (u32) || salts`.
    fn frame_aad(&self, index: u32, salts: [u8; 8]) -> [u8; 31] {
        let mut aad = [0; 31];
        aad[0] = AtRestKind::WalFrame.byte();
        aad[1..3].copy_from_slice(&SUITE_1.to_be_bytes());
        aad[3..19].copy_from_slice(&self.file_id);
        aad[19..23].copy_from_slice(&index.to_be_bytes());
        aad[23..].copy_from_slice(&salts);
        aad
    }

    fn seal<R: RandomSource + ?Sized>(
        &self,
        aad: &[u8],
        unit: &mut [u8],
        random: &R,
    ) -> Result<(), R::Error> {
        let (body, reserved) = split(unit);
        assert!(
            reserved.iter().all(|&b| b == 0),
            "the reserved bytes of a page to seal are zeros"
        );
        let mut nonce = [0; NONCE_LENGTH];
        random.fill_random(&mut nonce)?;
        let tag = self
            .cipher
            .encrypt_inout_detached(&XNonce::from(nonce), aad, body.into())
            .expect("XChaCha20-Poly1305 encrypts any page");
        reserved[..NONCE_LENGTH].copy_from_slice(&nonce);
        reserved[NONCE_LENGTH..].copy_from_slice(&tag);
        Ok(())
    }

    fn open(&self, aad: &[u8], unit: &mut [u8]) -> Result<(), Error> {
        let (body, reserved) = split(unit);
        let nonce: [u8; NONCE_LENGTH] = reserved[..NONCE_LENGTH].try_into().expect("24 bytes");
        let tag: [u8; TAG_LENGTH] = reserved[NONCE_LENGTH..].try_into().expect("16 bytes");
        // The tag is checked before anything is decrypted, so `body` is unchanged on failure.
        self.cipher
            .decrypt_inout_detached(&XNonce::from(nonce), aad, body.into(), &Tag::from(tag))
            .map_err(|_| Error::Tag)?;
        reserved.fill(0);
        Ok(())
    }
}

impl std::fmt::Debug for PageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageKey").finish_non_exhaustive()
    }
}

/// A page or frame, cut into the part that is encrypted and its reserved bytes.
fn split(unit: &mut [u8]) -> (&mut [u8], &mut [u8]) {
    assert!(
        unit.len() > PAGE_RESERVED_BYTES,
        "a page is longer than its reserved bytes"
    );
    let at = unit.len() - PAGE_RESERVED_BYTES;
    unit.split_at_mut(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    struct Zeros;

    impl RandomSource for Zeros {
        type Error = std::convert::Infallible;

        fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
            bytes.fill(0);
            Ok(())
        }
    }

    #[test]
    fn a_page_opens_only_in_its_place_and_file() {
        let key = PageKey::new(&Key::from_bytes([1; 32]), [2; 16]);
        let mut page = vec![7u8; 512];
        page[512 - PAGE_RESERVED_BYTES..].fill(0);
        let plain = page.clone();
        key.seal_page(3, &mut page, &Zeros).unwrap();
        assert_ne!(page, plain);

        let mut moved = page.clone();
        assert_eq!(key.open_page(4, &mut moved), Err(Error::Tag));
        assert_eq!(moved, page, "unchanged on failure");
        let other_file = PageKey::new(&Key::from_bytes([1; 32]), [3; 16]);
        assert_eq!(other_file.open_page(3, &mut moved), Err(Error::Tag));
        let mut frame = page.clone();
        assert_eq!(key.open_frame(3, &[0; 8], &mut frame), Err(Error::Tag));

        key.open_page(3, &mut page).unwrap();
        assert_eq!(page, plain);
    }

    #[test]
    #[should_panic(expected = "reserved bytes")]
    fn a_page_whose_reserved_bytes_are_not_zeros_is_not_sealed() {
        let key = PageKey::new(&Key::from_bytes([1; 32]), [2; 16]);
        let _ = key.seal_page(1, &mut [1u8; 512], &Zeros);
    }
}
