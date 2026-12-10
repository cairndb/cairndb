//! The pages of an encrypted database file (`spec/encryption.md` section 5.3), and the header
//! read of a torn page 1 (5.5).
//!
//! Every read and write is of whole pages: a page is read and opened, the bytes asked for are
//! copied out of it or into it, and a changed page is sealed again with a new nonce.

use std::ffi::c_int;

use cairndb_crypto::PAGE_RESERVED_BYTES;
use rusqlite::ffi;

use super::{FileState, Inner, OsRandom, wal_file};

/// Reads `buf.len()` bytes at `offset` of the database file.
pub(super) fn read(state: &FileState, inner: &Inner, buf: &mut [u8], offset: u64) -> c_int {
    let page_size = state.page_size;
    let mut page = vec![0u8; page_size];
    let mut done = 0;
    let mut short = false;
    while done < buf.len() {
        let (index, within, n) = place(page_size, offset, done, buf.len());
        match read_page(state, inner, index, &mut page) {
            Ok(true) => buf[done..done + n].copy_from_slice(&page[within..within + n]),
            Ok(false) => {
                buf[done..done + n].fill(0);
                short = true;
            }
            // SQLite reads the first 100 bytes at open only to learn the page size and reserved
            // bytes, and reads page 1 itself through the WAL if the WAL holds it.
            Err(ffi::SQLITE_IOERR_DATA) if index == 0 && offset + buf.len() as u64 <= 100 => {
                return header_of_torn_page_one(state, buf, offset);
            }
            Err(code) => return code,
        }
        done += n;
    }
    if short {
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        ffi::SQLITE_OK
    }
}

/// Writes `buf` at `offset` of the database file. SQLite writes whole pages; a part of a page
/// is written by reading the page, changing it and sealing it again.
pub(super) fn write(state: &FileState, inner: &Inner, buf: &[u8], offset: u64) -> c_int {
    let page_size = state.page_size;
    let mut page = vec![0u8; page_size];
    let mut done = 0;
    while done < buf.len() {
        let (index, within, n) = place(page_size, offset, done, buf.len());
        if n == page_size {
            page.copy_from_slice(&buf[done..done + n]);
        } else {
            // A page beyond the end starts as zeros; one that does not open is never sealed
            // again over unknown bytes.
            if let Err(code) = read_page(state, inner, index, &mut page) {
                return code;
            }
            page[within..within + n].copy_from_slice(&buf[done..done + n]);
        }
        let code = write_page(state, inner, index, &mut page);
        if code != ffi::SQLITE_OK {
            return code;
        }
        done += n;
    }
    ffi::SQLITE_OK
}

/// The page (from 0), the offset within it and the length of the part of a read or write of
/// `length` bytes at `offset` that starts `done` bytes in.
fn place(page_size: usize, offset: u64, done: usize, length: usize) -> (u64, usize, usize) {
    let position = offset + done as u64;
    let page_size_64 = page_size as u64;
    let index = position / page_size_64;
    let within = usize::try_from(position % page_size_64).expect("less than a page");
    (index, within, (page_size - within).min(length - done))
}

/// Reads page `index` (from 0) into `page` and opens it. `Ok(false)`: beyond the end of the
/// file, and `page` is zeros. A page that does not open, or a torn last page, is
/// `SQLITE_IOERR_DATA`, and its bytes are never given to SQLite.
fn read_page(state: &FileState, inner: &Inner, index: u64, page: &mut [u8]) -> Result<bool, c_int> {
    let number = page_number(index).ok_or(ffi::SQLITE_IOERR_READ)?;
    let start = index * page.len() as u64;
    let code = inner.read(page, start);
    if code == ffi::SQLITE_IOERR_SHORT_READ {
        page.fill(0);
        return if start >= inner.size()? {
            Ok(false)
        } else {
            Err(ffi::SQLITE_IOERR_DATA)
        };
    }
    if code != ffi::SQLITE_OK {
        return Err(code);
    }
    if state.page_key.open_page(number, page).is_err() {
        page.fill(0);
        return Err(ffi::SQLITE_IOERR_DATA);
    }
    Ok(true)
}

/// Seals page `index` (from 0) and writes it. A page whose reserved bytes are not zeros, or a
/// page 1 whose page size or reserved bytes differ from the key file's, is refused: SQLite was
/// set up wrongly, and nothing is written.
fn write_page(state: &FileState, inner: &Inner, index: u64, page: &mut [u8]) -> c_int {
    let Some(number) = page_number(index) else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    if page[page.len() - PAGE_RESERVED_BYTES..]
        .iter()
        .any(|&b| b != 0)
    {
        return ffi::SQLITE_IOERR_WRITE;
    }
    if number == 1 {
        let size = match u16::from_be_bytes([page[16], page[17]]) {
            1 => 65_536,
            size => usize::from(size),
        };
        if size != page.len() || usize::from(page[20]) != PAGE_RESERVED_BYTES {
            return ffi::SQLITE_IOERR_WRITE;
        }
    }
    if state.page_key.seal_page(number, page, &OsRandom).is_err() {
        return ffi::SQLITE_IOERR_WRITE;
    }
    inner.write(page, index * page.len() as u64)
}

/// SQLite's page number (from 1) of page `index` (from 0).
fn page_number(index: u64) -> Option<u32> {
    u32::try_from(index.checked_add(1)?).ok()
}

/// Answers SQLite's read within the first 100 bytes when page 1 does not open (section 5.5):
/// with a header made from the key file, but only if the WAL holds a valid frame of page 1.
/// Otherwise the read fails, and the open with it.
fn header_of_torn_page_one(state: &FileState, buf: &mut [u8], offset: u64) -> c_int {
    match wal_file::holds_page_one(state) {
        Ok(true) => {
            let header = sqlite_header(state.page_size);
            let start = usize::try_from(offset).expect("within the first 100 bytes");
            buf.copy_from_slice(&header[start..start + buf.len()]);
            state.note(
                "pageOneHealed",
                "page 1 of the database file did not open, and the WAL holds it: the database \
                 opened from the WAL, and the next checkpoint writes page 1 again"
                    .to_owned(),
            );
            ffi::SQLITE_OK
        }
        Ok(false) => ffi::SQLITE_IOERR_DATA,
        Err(code) => code,
    }
}

/// The first 100 bytes of a database file in WAL mode with this page size and 40 reserved
/// bytes per page; every other byte zero (section 5.5).
pub(super) fn sqlite_header(page_size: usize) -> [u8; 100] {
    let mut header = [0u8; 100];
    header[..16].copy_from_slice(b"SQLite format 3\0");
    let size = u16::try_from(page_size).unwrap_or(1);
    header[16..18].copy_from_slice(&size.to_be_bytes());
    header[18..24].copy_from_slice(&[2, 2, 40, 64, 32, 32]);
    header
}

#[cfg(test)]
mod tests {
    use super::sqlite_header;

    #[test]
    fn header_001() {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../spec/vectors/encryption/header-001.json"
        ))
        .unwrap();
        let cases = vector["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 4);
        for case in cases {
            let page_size = usize::try_from(case["pageSize"].as_u64().unwrap()).unwrap();
            let text = case["header"].as_str().unwrap();
            let expected: Vec<u8> = (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
                .collect();
            assert_eq!(sqlite_header(page_size).as_slice(), expected, "{page_size}");
        }
    }
}
