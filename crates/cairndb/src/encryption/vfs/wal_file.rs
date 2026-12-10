//! The WAL of an encrypted database file (`spec/encryption.md` section 5.4): each frame, its
//! 24-byte header and its page, sealed as one unit under the page key, bound to the frame's index
//! and the salts of the WAL header; and finding a valid frame of page 1 for a torn page 1 (5.5).
//!
//! SQLite writes a frame in parts: its header, then its page, each possibly split where SQLite
//! syncs in the middle of a padded commit. The parts of a frame not yet on disk are held back
//! until the frame is whole, and sealed together; a part written over a frame on disk (SQLite
//! rewriting a frame's checksums) is merged into that frame, which is sealed again.

use std::ffi::c_int;

use cairndb_crypto::{PAGE_RESERVED_BYTES, WAL_FRAME_HEADER_LENGTH};
use rusqlite::ffi;

use super::{BaseFile, FileState, Inner, OsRandom};

/// The length of the WAL file's header, which the layer writes as SQLite gives it.
const WAL_HEADER_LENGTH: u64 = 32;
const WAL_HEADER_BYTES: usize = 32;
const FRAME_HEADER: usize = WAL_FRAME_HEADER_LENGTH;

/// What the layer keeps of one open WAL file.
#[derive(Default)]
pub(super) struct WalState {
    /// The first part of a frame SQLite is writing, held until the frame is whole.
    pending: Option<Pending>,
    /// Bytes 16 to 23 of the WAL header on disk, once read or written.
    salts: Option<[u8; 8]>,
    /// Whether a dropped frame was looked for already, since the file was opened.
    looked_for_dropped: bool,
}

/// The first `filled` bytes of frame `index`, as SQLite wrote them.
struct Pending {
    index: u64,
    frame: Vec<u8>,
    filled: usize,
}

/// What reading one frame found.
enum Frame {
    /// The frame opened: the buffer holds its header and plain page.
    Opened,
    /// The frame is beyond the end of the file, or cut short by it: the buffer is zeros.
    Missing,
    /// The frame is on disk but does not open: the buffer is zeros.
    NotOpened,
}

impl WalState {
    /// Reads `buf.len()` bytes at `offset` of the WAL.
    pub(super) fn read(
        &mut self,
        state: &FileState,
        inner: &Inner,
        buf: &mut [u8],
        offset: u64,
    ) -> c_int {
        let code = self.flush(state, inner);
        if code != ffi::SQLITE_OK {
            return code;
        }
        if offset < WAL_HEADER_LENGTH {
            if offset + buf.len() as u64 > WAL_HEADER_LENGTH {
                return ffi::SQLITE_IOERR_READ;
            }
            let code = inner.read(buf, offset);
            if code == ffi::SQLITE_OK && offset == 0 && buf.len() >= 24 {
                self.salts = Some(buf[16..24].try_into().expect("8 bytes"));
            }
            return code;
        }
        let frame_size = frame_size(state);
        let Some((index, within)) = frame_place(frame_size, offset, buf.len()) else {
            return ffi::SQLITE_IOERR_READ;
        };
        let salts = match self.salts(inner) {
            Ok(salts) => salts,
            Err(code) => return code,
        };
        let mut frame = vec![0u8; frame_size];
        let found = match read_frame(state, inner, index, salts, &mut frame) {
            Ok(found) => found,
            Err(code) => return code,
        };
        buf.copy_from_slice(&frame[within..within + buf.len()]);
        match found {
            Frame::Opened => ffi::SQLITE_OK,
            Frame::Missing => ffi::SQLITE_IOERR_SHORT_READ,
            // SQLite rebuilds its index by reading whole frames in order: a frame that does
            // not open ends the log there, as a frame with a bad checksum does.
            Frame::NotOpened if within == 0 && buf.len() == frame_size => {
                self.look_for_dropped(state, inner, index, salts);
                ffi::SQLITE_OK
            }
            // A page of a frame SQLite has indexed: a zero page is never given as data.
            Frame::NotOpened => ffi::SQLITE_IOERR_DATA,
        }
    }

    /// Writes `buf` at `offset` of the WAL.
    pub(super) fn write(
        &mut self,
        state: &FileState,
        inner: &Inner,
        buf: &[u8],
        offset: u64,
    ) -> c_int {
        if offset < WAL_HEADER_LENGTH {
            let code = self.flush(state, inner);
            if code != ffi::SQLITE_OK {
                return code;
            }
            if offset + buf.len() as u64 > WAL_HEADER_LENGTH {
                return ffi::SQLITE_IOERR_WRITE;
            }
            let code = inner.write(buf, offset);
            self.salts = (code == ffi::SQLITE_OK && offset == 0 && buf.len() >= 24)
                .then(|| buf[16..24].try_into().expect("8 bytes"));
            return code;
        }
        let frame_size = frame_size(state);
        let Some((index, within)) = frame_place(frame_size, offset, buf.len()) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        // The next part of the frame being written.
        if let Some(pending) = &mut self.pending
            && pending.index == index
            && pending.filled == within
        {
            pending.frame[within..within + buf.len()].copy_from_slice(buf);
            pending.filled += buf.len();
            if pending.filled < frame_size {
                return ffi::SQLITE_OK;
            }
            let mut pending = self.pending.take().expect("held");
            return self.write_frame(state, inner, index, &mut pending.frame);
        }
        // The first part of a frame, unless it is the whole frame.
        if within == 0 && buf.len() < frame_size {
            let code = self.flush(state, inner);
            if code != ffi::SQLITE_OK {
                return code;
            }
            if self.pending.is_none() {
                let mut frame = vec![0u8; frame_size];
                frame[..buf.len()].copy_from_slice(buf);
                self.pending = Some(Pending {
                    index,
                    frame,
                    filled: buf.len(),
                });
                return ffi::SQLITE_OK;
            }
        }
        let mut frame = vec![0u8; frame_size];
        let code = self.flush(state, inner);
        if code != ffi::SQLITE_OK {
            return code;
        }
        if !(within == 0 && buf.len() == frame_size) {
            // Part of a frame written again (a page changed again in one transaction): the
            // frame on disk is opened, changed and sealed again, never over unknown bytes.
            let code = self.read_whole_frame(state, inner, index, &mut frame);
            if code != ffi::SQLITE_OK {
                return code;
            }
        }
        frame[within..within + buf.len()].copy_from_slice(buf);
        self.write_frame(state, inner, index, &mut frame)
    }

    /// Writes the part of a frame held back, if its frame is on disk and opens (SQLite rewriting
    /// the checksums of frames it wrote): the frame on disk is opened, the part put over it, and
    /// the frame sealed again. Otherwise the part is of a new frame, written past the end or over
    /// a frame of an earlier run of the WAL (which does not open with the current salts): it
    /// stays held, across a sync in the middle of a padded commit, until the rest of the frame
    /// comes, and is sealed only whole, from SQLite's own bytes.
    pub(super) fn flush(&mut self, state: &FileState, inner: &Inner) -> c_int {
        let Some(pending) = self.pending.take() else {
            return ffi::SQLITE_OK;
        };
        let salts = match self.salts(inner) {
            Ok(salts) => salts,
            Err(code) => return code,
        };
        let mut frame = vec![0u8; frame_size(state)];
        match read_frame(state, inner, pending.index, salts, &mut frame) {
            Ok(Frame::Opened) => {
                frame[..pending.filled].copy_from_slice(&pending.frame[..pending.filled]);
                self.write_frame(state, inner, pending.index, &mut frame)
            }
            Ok(Frame::Missing | Frame::NotOpened) => {
                self.pending = Some(pending);
                ffi::SQLITE_OK
            }
            Err(code) => code,
        }
    }

    /// Forgets a part of a frame that never became whole: the WAL is being cut or closed.
    pub(super) fn discard(&mut self) {
        self.pending = None;
    }

    /// Reads frame `index` for a change: it must open, or the write fails.
    fn read_whole_frame(
        &mut self,
        state: &FileState,
        inner: &Inner,
        index: u64,
        frame: &mut [u8],
    ) -> c_int {
        let salts = match self.salts(inner) {
            Ok(salts) => salts,
            Err(code) => return code,
        };
        match read_frame(state, inner, index, salts, frame) {
            Ok(Frame::Opened) => ffi::SQLITE_OK,
            Ok(Frame::Missing | Frame::NotOpened) => ffi::SQLITE_IOERR_WRITE,
            Err(code) => code,
        }
    }

    fn write_frame(
        &mut self,
        state: &FileState,
        inner: &Inner,
        index: u64,
        frame: &mut [u8],
    ) -> c_int {
        let salts = match self.salts(inner) {
            Ok(salts) => salts,
            Err(code) => return code,
        };
        let Ok(frame_index) = u32::try_from(index) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        if frame[frame.len() - PAGE_RESERVED_BYTES..]
            .iter()
            .any(|&b| b != 0)
        {
            return ffi::SQLITE_IOERR_WRITE;
        }
        if state
            .page_key
            .seal_frame(frame_index, &salts, frame, &OsRandom)
            .is_err()
        {
            return ffi::SQLITE_IOERR_WRITE;
        }
        inner.write(frame, frame_offset(frame.len(), index))
    }

    /// The salts of the WAL header on disk.
    fn salts(&mut self, inner: &Inner) -> Result<[u8; 8], c_int> {
        if let Some(salts) = self.salts {
            return Ok(salts);
        }
        let mut header = [0u8; WAL_HEADER_BYTES];
        match inner.read(&mut header, 0) {
            ffi::SQLITE_OK => {
                let salts = header[16..24].try_into().expect("8 bytes");
                self.salts = Some(salts);
                Ok(salts)
            }
            // No header yet: no frame can open.
            ffi::SQLITE_IOERR_SHORT_READ => Ok([0; 8]),
            code => Err(code),
        }
    }

    /// After frame `index` did not open while SQLite rebuilt its index: if a later frame opens
    /// with the current salts, frames were changed or removed in the middle of the log, not torn
    /// at its end, and the database went back to the last commit before them. The layer tells
    /// the core, which logs `walFrameDropped` (section 5.4).
    fn look_for_dropped(&mut self, state: &FileState, inner: &Inner, index: u64, salts: [u8; 8]) {
        if std::mem::replace(&mut self.looked_for_dropped, true) {
            return;
        }
        let frame_size = frame_size(state);
        let Ok(size) = inner.size() else { return };
        let frames = size.saturating_sub(WAL_HEADER_LENGTH) / frame_size as u64;
        let mut frame = vec![0u8; frame_size];
        for later in index + 1..frames {
            if let Ok(Frame::Opened) = read_frame(state, inner, later, salts, &mut frame) {
                state.note(
                    "walFrameDropped",
                    format!(
                        "WAL frame {index} did not open and frame {later} after it did: the \
                         database went back to the last commit before frame {index}"
                    ),
                );
                return;
            }
        }
    }
}

/// Whether the WAL beside the database file holds a frame of page 1 in its valid part: the
/// longest run of frames from the first that open with the current salts and whose SQLite
/// checksums chain from the WAL header, up to the last commit frame in that run (section 5.5).
pub(super) fn holds_page_one(state: &FileState) -> Result<bool, c_int> {
    let Some(file) = BaseFile::open_wal(&state.name)? else {
        return Ok(false);
    };
    let inner = file.inner();
    let mut header = [0u8; WAL_HEADER_BYTES];
    if inner.read(&mut header, 0) != ffi::SQLITE_OK {
        return Ok(false);
    }
    let word = |bytes: &[u8], at: usize| {
        u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
    };
    let magic = word(&header, 0);
    if magic & !1 != 0x377f_0682
        || word(&header, 4) != 3_007_000
        || usize::try_from(word(&header, 8)).ok() != Some(state.page_size)
    {
        return Ok(false);
    }
    let big_endian = magic & 1 == 1;
    let mut sums = checksum(big_endian, &header[..24], (0, 0));
    if sums != (word(&header, 24), word(&header, 28)) {
        return Ok(false);
    }
    let salts: [u8; 8] = header[16..24].try_into().expect("8 bytes");
    let mut frame = vec![0u8; frame_size(state)];
    let mut page_one = false;
    for index in 0.. {
        match read_frame(state, &inner, index, salts, &mut frame)? {
            Frame::Opened => {}
            Frame::Missing | Frame::NotOpened => break,
        }
        if frame[8..16] != salts {
            break;
        }
        sums = checksum(big_endian, &frame[..8], sums);
        sums = checksum(big_endian, &frame[FRAME_HEADER..], sums);
        if sums != (word(&frame, 16), word(&frame, 20)) {
            break;
        }
        page_one |= word(&frame, 0) == 1;
        if word(&frame, 4) != 0 && page_one {
            return Ok(true);
        }
    }
    Ok(false)
}

/// SQLite's WAL checksum of `data` (a multiple of 8 bytes), carried on from `sums`.
fn checksum(big_endian: bool, data: &[u8], sums: (u32, u32)) -> (u32, u32) {
    let (mut s1, mut s2) = sums;
    for pair in data.as_chunks::<8>().0 {
        let word = |at: usize| {
            let bytes: [u8; 4] = pair[at..at + 4].try_into().expect("4 bytes");
            if big_endian {
                u32::from_be_bytes(bytes)
            } else {
                u32::from_le_bytes(bytes)
            }
        };
        s1 = s1.wrapping_add(word(0)).wrapping_add(s2);
        s2 = s2.wrapping_add(word(4)).wrapping_add(s1);
    }
    (s1, s2)
}

/// Reads frame `index` into `frame` and opens it with `salts`.
fn read_frame(
    state: &FileState,
    inner: &Inner,
    index: u64,
    salts: [u8; 8],
    frame: &mut [u8],
) -> Result<Frame, c_int> {
    let frame_index = u32::try_from(index).map_err(|_| ffi::SQLITE_IOERR_READ)?;
    let code = inner.read(frame, frame_offset(frame.len(), index));
    if code == ffi::SQLITE_IOERR_SHORT_READ {
        frame.fill(0);
        return Ok(Frame::Missing);
    }
    if code != ffi::SQLITE_OK {
        return Err(code);
    }
    if state
        .page_key
        .open_frame(frame_index, &salts, frame)
        .is_err()
    {
        frame.fill(0);
        return Ok(Frame::NotOpened);
    }
    Ok(Frame::Opened)
}

fn frame_size(state: &FileState) -> usize {
    FRAME_HEADER + state.page_size
}

fn frame_offset(frame_size: usize, index: u64) -> u64 {
    WAL_HEADER_LENGTH + index * frame_size as u64
}

/// The frame (from 0) and the offset within it of a read or write of `length` bytes at
/// `offset`, past the WAL header; `None` if it does not fit in one frame.
fn frame_place(frame_size: usize, offset: u64, length: usize) -> Option<(u64, usize)> {
    let position = offset - WAL_HEADER_LENGTH;
    let index = position / frame_size as u64;
    let within = usize::try_from(position % frame_size as u64).ok()?;
    (within + length <= frame_size).then_some((index, within))
}
