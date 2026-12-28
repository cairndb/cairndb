//! A batch's content and payload (`spec/encryption.md` section 9.1): its transactions, each
//! after its length, and the same bytes as they travel, compressed when that makes the sealed
//! batch smaller (4.6).

use cairndb_crypto::padded_length;

use super::format::{BODY_START, MAX_TRANSACTION_BYTES};
use crate::compression::{Compression, compress_block, decompress_block};
use crate::error::Error;

/// The most bytes a batch's content takes: 5 MiB (`spec/sync.md` section 14). It holds the 4 MiB
/// of encodings a sender puts in one batch, with a length for each.
pub const MAX_CONTENT_BYTES: usize = 5 << 20;

/// The fewest bytes a transaction's canonical encoding can take, rounded down: its six parts
/// with an empty `saw` and one write. A shorter one is refused, so that a batch cannot claim
/// many tiny transactions, each costing memory of its own.
pub(crate) const MIN_TRANSACTION_BYTES: usize = 40;

/// How a device packs its transactions into a batch: two of the options of sync (`spec/sync.md`
/// section 16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packing {
    /// `compressBeforeEncryption`: whether the content is compressed when that makes the sealed
    /// batch smaller.
    pub compress: bool,
    /// `paddingMinimum`, already checked: what the batch is padded to decides whether
    /// compressing it makes it smaller.
    pub padding_minimum: u64,
}

/// A batch's transactions with the payload that carries them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    transactions: Vec<Vec<u8>>,
    payload: Payload,
}

/// A batch's content as it travels, which the signature covers. One received is not decompressed
/// before its signature is checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Payload {
    pub(super) compression: Compression,
    /// The content's length before compression.
    pub(super) content_length: u32,
    pub(super) bytes: Vec<u8>,
}

/// The content (9.1): each of the `transactions` after its length.
fn lay_out(transactions: &[Vec<u8>]) -> Vec<u8> {
    let length = transactions.iter().map(|t| 4 + t.len()).sum();
    let mut content = Vec::with_capacity(length);
    for transaction in transactions {
        content.extend_from_slice(&count(transaction.len()).to_be_bytes());
        content.extend_from_slice(transaction);
    }
    content
}

impl Content {
    /// Packs `transactions`, in their canonical encodings.
    ///
    /// # Panics
    ///
    /// When `transactions` is empty, or the encodings come to more than
    /// [`MAX_TRANSACTION_BYTES`] together, or, with a length for each, to more than
    /// [`MAX_CONTENT_BYTES`]: the sender groups its transactions within these bounds
    /// ([`Gatherer`](super::Gatherer)).
    #[must_use]
    pub fn pack(transactions: Vec<Vec<u8>>, packing: Packing) -> Self {
        assert!(
            !transactions.is_empty(),
            "a batch holds a transaction or more"
        );
        let encodings: usize = transactions.iter().map(Vec::len).sum();
        assert!(
            encodings <= MAX_TRANSACTION_BYTES,
            "a batch holds at most 4 MiB of transactions"
        );
        let length = encodings + 4 * transactions.len();
        assert!(
            length <= MAX_CONTENT_BYTES,
            "a batch's content is at most 5 MiB"
        );
        let content = lay_out(&transactions);
        let padded = |payload: &[u8]| {
            let body = u64::from(count(BODY_START + payload.len()));
            padded_length(4 + body, packing.padding_minimum)
        };
        // Below the minimum, no form is smaller than another: nothing is worth trying.
        let compressed = (packing.compress && padded(&content) > padded(&[]))
            .then(|| compress_block(&content))
            .filter(|block| padded(block) < padded(&content));
        let (compression, bytes) = match compressed {
            Some(block) => (Compression::LZ4, block),
            None => (Compression::PLAIN, content),
        };
        Self {
            transactions,
            payload: Payload {
                compression,
                content_length: count(length),
                bytes,
            },
        }
    }

    /// The `transactions` as a payload that is not compressed: one of the two forms in which
    /// [`Content::pack`] gives them, whatever the options were. The other is
    /// [`Content::compressed`]. Within the bounds of [`Content::pack`].
    pub(super) fn plain(transactions: Vec<Vec<u8>>) -> Self {
        let bytes = lay_out(&transactions);
        Self {
            transactions,
            payload: Payload {
                compression: Compression::PLAIN,
                content_length: count(bytes.len()),
                bytes,
            },
        }
    }

    /// This plain content, compressed.
    pub(super) fn compressed(mut self) -> Self {
        self.payload.compression = Compression::LZ4;
        self.payload.bytes = compress_block(&self.payload.bytes);
        self
    }

    /// Reads the transactions of a payload whose signature was checked (9.4 step 5).
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedSuite`] when this version does not know the compression;
    /// [`Error::Tampered`] when the content's length is 0 or above [`MAX_CONTENT_BYTES`], which
    /// is checked before memory is set aside for it, when the payload does not give exactly that
    /// many bytes, or when these are not transactions.
    pub(super) fn unpack(payload: Payload) -> Result<Self, Error> {
        if !payload.compression.is_known() {
            return Err(Error::UnsupportedSuite);
        }
        let length = usize::try_from(payload.content_length).map_err(|_| Error::Tampered)?;
        if !(1..=MAX_CONTENT_BYTES).contains(&length) {
            return Err(Error::Tampered);
        }
        let transactions = if payload.compression == Compression::PLAIN {
            if payload.bytes.len() != length {
                return Err(Error::Tampered);
            }
            split(&payload.bytes)?
        } else {
            split(&decompress_block(&payload.bytes, length)?)?
        };
        Ok(Self {
            transactions,
            payload,
        })
    }

    /// The transactions' canonical encodings, in order.
    pub(super) fn transactions(&self) -> &[Vec<u8>] {
        &self.transactions
    }

    /// The transactions' canonical encodings, taken out.
    pub(super) fn into_transactions(self) -> Vec<Vec<u8>> {
        self.transactions
    }

    /// The content as it travels.
    pub(super) fn payload(&self) -> &Payload {
        &self.payload
    }
}

/// The transactions `content` is made of, or [`Error::Tampered`] if it is not used up exactly by
/// transactions of allowed lengths.
fn split(content: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut rest = content;
    let mut transactions = Vec::new();
    while !rest.is_empty() {
        let (length, after) = rest.split_first_chunk::<4>().ok_or(Error::Tampered)?;
        let length = usize::try_from(u32::from_be_bytes(*length)).map_err(|_| Error::Tampered)?;
        if !(MIN_TRANSACTION_BYTES..=MAX_TRANSACTION_BYTES).contains(&length) {
            return Err(Error::Tampered);
        }
        let (transaction, after) = after.split_at_checked(length).ok_or(Error::Tampered)?;
        transactions.push(transaction.to_vec());
        rest = after;
    }
    Ok(transactions)
}

/// A length as a `u32`. A batch's content is at most 5 MiB, so it fits.
fn count(n: usize) -> u32 {
    u32::try_from(n).expect("a batch's lengths are under 4 GiB")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Counter;
    use cairndb_crypto::RandomSource;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    const ON: Packing = Packing {
        compress: true,
        padding_minimum: 4096,
    };
    const OFF: Packing = Packing {
        compress: false,
        ..ON
    };

    fn text(length: usize) -> Vec<u8> {
        b"the same words again "
            .iter()
            .copied()
            .cycle()
            .take(length)
            .collect()
    }

    /// Bytes that do not get smaller: a SHA-256 for each 32.
    fn noise(length: usize) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        (0..length.div_ceil(32))
            .flat_map(|n| Sha256::digest(n.to_be_bytes()))
            .take(length)
            .collect()
    }

    fn compression(content: &Content) -> Compression {
        content.payload().compression
    }

    #[test]
    fn a_content_is_compressed_when_the_sealed_batch_gets_smaller() {
        let packed = Content::pack(vec![text(20_000), noise(100)], ON);
        assert_eq!(compression(&packed), Compression::LZ4);
        assert_eq!(packed.payload().content_length, 20_108);
        assert!(packed.payload().bytes.len() < 1_000);
        assert_eq!(Content::unpack(packed.payload().clone()), Ok(packed));

        let plain = Content::pack(vec![text(20_000)], OFF);
        assert_eq!(compression(&plain), Compression::PLAIN);
        assert_eq!(plain.payload().bytes.len(), 20_004);
        assert_eq!(Content::unpack(plain.payload().clone()), Ok(plain));

        // 680 bytes of content fit in the least a batch is padded to; one more does not.
        assert_eq!(
            compression(&Content::pack(vec![text(676)], ON)),
            Compression::PLAIN
        );
        assert_eq!(
            compression(&Content::pack(vec![text(677)], ON)),
            Compression::LZ4
        );
        let larger = Packing {
            padding_minimum: 65_536,
            ..ON
        };
        assert_eq!(
            compression(&Content::pack(vec![text(20_000)], larger)),
            Compression::PLAIN
        );
        // Noise does not compress; and a few bytes less that padding fills again are no gain.
        assert_eq!(
            compression(&Content::pack(vec![noise(20_000)], ON)),
            Compression::PLAIN
        );
        let hardly = [text(800), noise(100_000)].concat();
        assert!(compress_block(&hardly).len() < hardly.len());
        assert_eq!(
            compression(&Content::pack(vec![hardly], ON)),
            Compression::PLAIN
        );
    }

    /// Damaged payloads of both forms never panic, and what is taken is transactions.
    #[test]
    fn random_payloads_are_read_or_refused() {
        let random = Counter::new();
        let good = Content::pack(vec![text(300), noise(80), text(900)], ON);
        assert_eq!(compression(&good), Compression::LZ4);
        let mut taken = 0;
        for case in 0..if cfg!(target_family = "wasm") {
            2_000
        } else {
            20_000
        } {
            let mut payload = good.payload().clone();
            let mut draw = [0; 32];
            random.fill_random(&mut draw).unwrap();
            let draw: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(draw).into();
            let at = usize::from(u16::from_be_bytes([draw[0], draw[1]])) % payload.bytes.len();
            match case % 4 {
                0 => payload.bytes[at] ^= draw[2],
                1 => payload.bytes.truncate(at),
                2 => {
                    payload.content_length =
                        u32::from_be_bytes([draw[2] % 2, draw[3], draw[4], draw[5]]);
                }
                _ => payload.compression = Compression::PLAIN,
            }
            match Content::unpack(payload) {
                Ok(content) => {
                    taken += 1;
                    assert_ne!(content.transactions().len(), 0);
                }
                Err(error) => assert_eq!(error, Error::Tampered),
            }
        }
        assert!(taken > 0, "some change only the text");
    }
}
