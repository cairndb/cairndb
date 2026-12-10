//! BIP-39's encoding of bytes as words, with its English list (section 6.1).

use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use super::WordCount;
use crate::error::Error;

/// The BIP-39 English word list: 2,048 words, sorted, one per line.
const LIST: &str = include_str!("english.txt");

/// The words that encode `root` (16 or 32 bytes), separated by single spaces: its bits followed
/// by the first `bits / 32` bits of its SHA-256, 11 bits per word.
pub(super) fn encode(root: &[u8]) -> String {
    let list = list();
    let mut bits = Bits::new(root);
    // Built in one allocation (no word is longer than 8 letters), so no outgrown copy is freed
    // unwiped.
    let count = root.len() * 3 / 4;
    let mut words = String::with_capacity(count * 9);
    for i in 0..count {
        if i > 0 {
            words.push(' ');
        }
        words.push_str(list[bits.next_index()]);
    }
    words
}

/// Reads `words` into `root` and returns how many there were.
pub(super) fn decode(words: &str, root: &mut [u8; 32]) -> Result<WordCount, Error> {
    if !words
        .chars()
        .all(|c| c.is_ascii_alphabetic() || c.is_whitespace())
    {
        return Err(Error::WordCharacter);
    }
    let count = match words.split_whitespace().count() {
        12 => WordCount::Twelve,
        24 => WordCount::TwentyFour,
        _ => return Err(Error::WrongWordCount),
    };
    let list = list();
    let mut indexes = [0usize; 24];
    for (slot, word) in indexes.iter_mut().zip(words.split_whitespace()) {
        match index(&list, word) {
            Ok(index) => *slot = index,
            Err(error) => {
                indexes.zeroize();
                return Err(error);
            }
        }
    }

    // 11 bits per word: the root's bits, then its checksum's.
    let length = count.root_length();
    let mut bytes = [0u8; 33];
    for (i, &index) in indexes.iter().take(length * 3 / 4).enumerate() {
        for bit in 0..11 {
            if index >> (10 - bit) & 1 == 1 {
                let at = i * 11 + bit;
                bytes[at / 8] |= 0x80 >> (at % 8);
            }
        }
    }
    let checksum_bits = length / 4;
    let expected = Sha256::digest(&bytes[..length])[0] >> (8 - checksum_bits);
    let found = bytes[length] >> (8 - checksum_bits);
    root[..length].copy_from_slice(&bytes[..length]);
    bytes.zeroize();
    indexes.zeroize();
    if expected == found {
        Ok(count)
    } else {
        root.zeroize();
        Err(Error::WordChecksum)
    }
}

/// The list's index of `word`: a word of the list, or the first four letters of one (BIP-39
/// makes them unique), in any case of ASCII letters. The word is lowered into a buffer on the
/// stack, wiped after, since words are the root.
fn index(list: &[&str], word: &str) -> Result<usize, Error> {
    // No word of the list is longer than 8 letters, so a longer one is unknown.
    let mut buffer = [0u8; 8];
    let found = buffer
        .get_mut(..word.len())
        .and_then(|lowered| {
            lowered.copy_from_slice(word.as_bytes());
            lowered.make_ascii_lowercase();
            let lowered = std::str::from_utf8(lowered).ok()?;
            if let Ok(index) = list.binary_search(&lowered) {
                return Some(index);
            }
            if lowered.len() != 4 {
                return None;
            }
            let start = list.partition_point(|candidate| *candidate < lowered);
            list.get(start)
                .filter(|candidate| candidate.starts_with(lowered))
                .map(|_| start)
        })
        .ok_or(Error::UnknownWord);
    buffer.zeroize();
    found
}

fn list() -> Vec<&'static str> {
    LIST.lines().collect()
}

/// The bits of a root followed by its checksum, read 11 at a time.
struct Bits {
    bytes: [u8; 33],
    at: usize,
}

impl Bits {
    fn new(root: &[u8]) -> Self {
        let mut bytes = [0; 33];
        bytes[..root.len()].copy_from_slice(root);
        bytes[root.len()] = Sha256::digest(root)[0];
        Self { bytes, at: 0 }
    }

    fn next_index(&mut self) -> usize {
        let mut index = 0;
        for _ in 0..11 {
            let bit = self.bytes[self.at / 8] >> (7 - self.at % 8) & 1;
            index = index << 1 | usize::from(bit);
            self.at += 1;
        }
        index
    }
}

impl Drop for Bits {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    /// The list is BIP-39's own: the SHA-256 of `bip-0039/english.txt` in the BIP's repository,
    /// and 2,048 sorted words of at most 8 letters, each unique in its first four.
    #[test]
    fn the_list_is_bip_39_english() {
        assert_eq!(
            Sha256::digest(LIST.as_bytes()).as_slice(),
            [
                0x2f, 0x5e, 0xed, 0x53, 0xa4, 0x72, 0x7b, 0x4b, 0xf8, 0x88, 0x0d, 0x8f, 0x3f, 0x19,
                0x9e, 0xfc, 0x90, 0xe5, 0x85, 0x03, 0x64, 0x6d, 0x9f, 0xf8, 0xef, 0xf3, 0xa2, 0xed,
                0x3b, 0x24, 0xdb, 0xda
            ]
        );
        let list = list();
        assert_eq!(list.len(), 2048);
        assert!(list.iter().all(|word| word.len() <= 8));
        assert!(list.windows(2).all(|pair| pair[0] < pair[1]));
        let prefix = |word: &'static str| &word[..word.len().min(4)];
        assert!(
            list.windows(2)
                .all(|pair| prefix(pair[0]) != prefix(pair[1]))
        );
    }
}
