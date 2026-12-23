//! A snapshot's content as its stream holds it (`spec/sync.md` section 8.4, "Compressed
//! content"): written and read a block at a time, so that neither side holds the whole content
//! beside its compressed form.

use std::io::{self, Read, Write};

use zeroize::Zeroizing;

use crate::compression::{Compression, compress_block, decompress_block};
use crate::error::Error;

/// The content bytes in each block but the last, which may hold fewer.
const BLOCK_BYTES: usize = 1 << 20;

/// The bytes that give a block's stored length.
const LENGTH_BYTES: usize = 4;

/// What a snapshot's header says of its content: the fields `compression` and `contentSize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentForm {
    /// How the content is compressed in the stream.
    pub compression: Compression,
    /// The content's length before compression.
    pub size: u64,
}

/// Compresses a content as it is written, block by block, and writes the blocks to `out`.
#[derive(Debug)]
pub struct ContentWriter<W: Write> {
    out: W,
    block: Zeroizing<Vec<u8>>,
    size: u64,
}

impl<W: Write> ContentWriter<W> {
    /// Writes the blocks to `out`.
    #[must_use]
    pub fn new(out: W) -> Self {
        Self {
            out,
            block: Zeroizing::new(Vec::with_capacity(BLOCK_BYTES)),
            size: 0,
        }
    }

    /// Writes the last block, and gives `out` back with the form of what it holds.
    ///
    /// # Errors
    ///
    /// The error of `out`.
    pub fn finish(mut self) -> io::Result<(W, ContentForm)> {
        self.write_block()?;
        let form = ContentForm {
            compression: Compression::LZ4,
            size: self.size,
        };
        Ok((self.out, form))
    }

    fn write_block(&mut self) -> io::Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        let compressed = Zeroizing::new(compress_block(&self.block));
        let stored = if compressed.len() < self.block.len() {
            &compressed
        } else {
            &self.block
        };
        let length = u32::try_from(stored.len()).expect("a block is at most 1 MiB");
        self.out.write_all(&length.to_be_bytes())?;
        self.out.write_all(stored)?;
        self.block.clear();
        Ok(())
    }
}

impl<W: Write> Write for ContentWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.block.len() == BLOCK_BYTES {
            self.write_block()?;
        }
        let taken = bytes.len().min(BLOCK_BYTES - self.block.len());
        self.block.extend_from_slice(&bytes[..taken]);
        self.size += taken as u64;
        Ok(taken)
    }

    /// Flushes `out`. A block is written once it is full, or by [`ContentWriter::finish`].
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Reads a content from the decrypted stream, one block in memory at a time. It gives exactly
/// the bytes the header's `contentSize` says, or an error: never a content cut short.
#[derive(Debug)]
pub struct ContentReader<'a> {
    form: ContentForm,
    /// The stream not read yet.
    stream: &'a [u8],
    /// The content bytes of the blocks not decoded yet.
    left: u64,
    block: Zeroizing<Vec<u8>>,
    /// The bytes of `block` given already.
    given: usize,
    damaged: bool,
}

impl<'a> ContentReader<'a> {
    /// Reads the content of `form` from `stream`.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedSuite`] when this version does not know the compression.
    pub fn new(form: ContentForm, stream: &'a [u8]) -> Result<Self, Error> {
        if !form.compression.is_known() {
            return Err(Error::UnsupportedSuite);
        }
        Ok(Self {
            form,
            stream,
            left: form.size,
            block: Zeroizing::default(),
            given: 0,
            // A content is never empty, and one that is not compressed is the stream itself.
            damaged: form.size == 0
                || (form.compression == Compression::PLAIN && form.size != stream.len() as u64),
        })
    }

    /// Whether the stream was found not to hold a content of its form. The errors of
    /// [`Read::read`] come from this alone.
    #[must_use]
    pub fn is_damaged(&self) -> bool {
        self.damaged
    }

    /// Decodes the next block. The last one must end the stream.
    fn next_block(&mut self) -> Result<(), Error> {
        let length = usize::try_from(self.left).map_or(BLOCK_BYTES, |left| left.min(BLOCK_BYTES));
        let (stored, rest) = self
            .stream
            .split_first_chunk::<LENGTH_BYTES>()
            .ok_or(Error::Tampered)?;
        let stored = usize::try_from(u32::from_be_bytes(*stored)).map_err(|_| Error::Tampered)?;
        if stored == 0 || stored > length {
            return Err(Error::Tampered);
        }
        let (stored, rest) = rest.split_at_checked(stored).ok_or(Error::Tampered)?;
        self.block = Zeroizing::new(if stored.len() == length {
            stored.to_vec()
        } else {
            decompress_block(stored, length)?
        });
        self.given = 0;
        self.left -= length as u64;
        self.stream = rest;
        if self.left == 0 && !rest.is_empty() {
            return Err(Error::Tampered);
        }
        Ok(())
    }
}

impl Read for ContentReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let damaged = || io::Error::new(io::ErrorKind::InvalidData, Error::Tampered);
        if self.damaged {
            return Err(damaged());
        }
        if self.form.compression == Compression::PLAIN {
            return self.stream.read(out);
        }
        let used_up = self.given == self.block.len() && self.left > 0 && !out.is_empty();
        if used_up && self.next_block().is_err() {
            self.damaged = true;
            return Err(damaged());
        }
        let read = (&self.block[self.given..]).read(out)?;
        self.given += read;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    use super::*;

    /// `length` bytes whose blocks compress, but for the second, which is noise.
    fn sample(length: usize) -> Vec<u8> {
        let text = b"a record, much like the last one; "
            .iter()
            .copied()
            .cycle();
        let mut content: Vec<u8> = text.take(length).collect();
        for (n, bytes) in content.chunks_mut(32).enumerate() {
            if (BLOCK_BYTES..2 * BLOCK_BYTES).contains(&(n * 32)) {
                bytes.copy_from_slice(&Sha256::digest(n.to_be_bytes())[..bytes.len()]);
            }
        }
        content
    }

    /// Written in pieces of `piece` bytes.
    fn compressed(content: &[u8], piece: usize) -> (Vec<u8>, ContentForm) {
        let mut writer = ContentWriter::new(Vec::new());
        for bytes in content.chunks(piece) {
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap()
    }

    fn read(form: ContentForm, stream: &[u8]) -> Option<Vec<u8>> {
        let mut reader = ContentReader::new(form, stream).unwrap();
        let mut content = Vec::new();
        let result = reader.read_to_end(&mut content);
        assert_eq!(result.is_err(), reader.is_damaged());
        result.ok().map(|_| content)
    }

    #[test]
    fn contents_read_back_as_written() {
        for length in [1, 5, BLOCK_BYTES - 1, BLOCK_BYTES, BLOCK_BYTES + 1, 5 << 19] {
            let content = sample(length);
            let (stream, form) = compressed(&content, 70_001);
            assert_eq!(form.size, length as u64);
            assert!(read(form, &stream) == Some(content.clone()), "{length}");
            assert_eq!(
                compressed(&content, 1 << 30).0,
                stream,
                "whatever the pieces"
            );
            let plain = ContentForm {
                compression: Compression::PLAIN,
                ..form
            };
            assert!(read(plain, &content) == Some(content), "{length}, plain");
        }
        // The block of noise is stored as it is, the others as LZ4 blocks.
        let (stream, _) = compressed(&sample(5 << 19), 1 << 16);
        assert!(stream.len() > BLOCK_BYTES && stream.len() < BLOCK_BYTES + 20_000);
    }

    #[test]
    fn a_stream_that_is_not_the_content_is_refused() {
        let content = sample(5 << 19);
        let (stream, form) = compressed(&content, 1 << 16);
        let first =
            4 + usize::try_from(u32::from_be_bytes(stream[..4].try_into().unwrap())).unwrap();
        let sized = |size: usize| ContentForm {
            size: size as u64,
            ..form
        };
        let with_length = |length: usize| {
            let length = u32::try_from(length).unwrap().to_be_bytes();
            [&length, &stream[4..]].concat()
        };
        for (why, form, stream) in [
            ("nothing", form, Vec::new()),
            ("the first block alone", form, stream[..first].to_vec()),
            ("cut off", form, stream[..stream.len() - 1].to_vec()),
            ("cut off in a length", form, stream[..first + 3].to_vec()),
            ("a byte more", form, [&stream[..], &[0]].concat()),
            (
                "a block more",
                form,
                [&stream[..], &stream[..first]].concat(),
            ),
            ("a size of 0", sized(0), stream.clone()),
            ("a size of 0, and no stream", sized(0), Vec::new()),
            ("one byte fewer", sized(content.len() - 1), stream.clone()),
            ("one byte more", sized(content.len() + 1), stream.clone()),
            ("the first block's size", sized(BLOCK_BYTES), stream.clone()),
            (
                "the largest size",
                ContentForm {
                    size: u64::MAX,
                    ..form
                },
                stream.clone(),
            ),
            ("a stored length of 0", form, with_length(0)),
            ("a stored length one lower", form, with_length(first - 5)),
            ("one above a block's", form, with_length(BLOCK_BYTES + 1)),
            (
                "the highest stored length",
                form,
                with_length(u32::MAX as usize),
            ),
        ] {
            assert!(read(form, &stream).is_none(), "{why}");
        }
        let plain = |size: usize| ContentForm {
            compression: Compression::PLAIN,
            ..sized(size)
        };
        assert!(read(plain(content.len() - 1), &content).is_none());
        assert!(read(plain(content.len() + 1), &content).is_none());
        assert!(read(plain(0), &[]).is_none());
        let unknown = ContentForm {
            compression: Compression::from_number(2),
            ..form
        };
        let error = ContentReader::new(unknown, &stream).unwrap_err();
        assert_eq!(error, Error::UnsupportedSuite);
    }

    /// Changed bytes never panic, and never give another number of bytes than the header says.
    #[test]
    fn damaged_streams_give_a_whole_content_or_an_error() {
        let content = sample(3_000);
        let (stream, form) = compressed(&content, 1 << 16);
        for at in 0..stream.len() {
            for bit in 0..8 {
                let mut damaged = stream.clone();
                damaged[at] ^= 1 << bit;
                if let Some(read) = read(form, &damaged) {
                    assert_eq!(read.len(), content.len());
                }
            }
        }
    }
}
