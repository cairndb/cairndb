//! Kind bytes (`spec/encryption.md` section 4.5): the first byte of every sealed object, and of
//! the associated data of every page and WAL frame.

use crate::error::Error;

/// The kind byte of a sealed object. Kinds from `0x05` come later, so the enum is
/// `non_exhaustive`; a byte that is not the expected kind is still refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectKind {
    /// A sealed batch, `0x01`.
    Batch,
    /// A grant, `0x02`.
    Grant,
    /// An attachment's stream, and so a snapshot's content, `0x03`.
    Attachment,
    /// A report, `0x04`.
    Report,
}

impl ObjectKind {
    /// The kind's byte.
    #[must_use]
    pub fn byte(self) -> u8 {
        match self {
            Self::Batch => 0x01,
            Self::Grant => 0x02,
            Self::Attachment => 0x03,
            Self::Report => 0x04,
        }
    }

    /// Checks that `object` starts with this kind's byte. A receiver checks it before anything
    /// else.
    ///
    /// # Errors
    ///
    /// [`Error::WrongKind`] when `object` is empty or starts with another byte.
    pub fn check(self, object: &[u8]) -> Result<(), Error> {
        match object.first() {
            Some(&byte) if byte == self.byte() => Ok(()),
            _ => Err(Error::WrongKind),
        }
    }
}

/// The kind byte that starts the associated data of a page or a WAL frame. The encrypting layer
/// builds that associated data itself, so it only needs the byte. These are sealed with
/// the file key, which no other object uses, so their bytes form a separate list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtRestKind {
    /// A database page, `0x01`.
    Page,
    /// A WAL frame, `0x02`.
    WalFrame,
}

impl AtRestKind {
    /// The kind's byte.
    #[must_use]
    pub fn byte(self) -> u8 {
        match self {
            Self::Page => 0x01,
            Self::WalFrame => 0x02,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn a_kind_byte_is_checked() {
        assert_eq!(ObjectKind::Batch.check(&[0x01, 9]), Ok(()));
        assert_eq!(ObjectKind::Grant.check(&[0x01, 9]), Err(Error::WrongKind));
        assert_eq!(ObjectKind::Report.check(&[]), Err(Error::WrongKind));
        assert_eq!(AtRestKind::Page.byte(), 0x01);
        assert_eq!(AtRestKind::WalFrame.byte(), 0x02);
    }
}
