//! The key file (`spec/encryption.md` sections 5.1 and 5.2): the 8,192 bytes beside an encrypted
//! database that hold its file key, sealed in key slots, and its settings, in two copies.
//!
//! Pure functions over bytes: the caller reads and writes the file. [`KeyFile::read`] reads both
//! copies and [`KeyFile::unlock`] picks the newest whole one; [`NewKeyFile`] makes the bytes of a
//! new key file; an [`UnlockedKeyFile`] gives each change as a [`KeyFileChange`]: one new copy and
//! the order in which to write it over the two copies.

mod change;
mod format;
mod open;

pub use change::{KeyFileChange, NewKeyFile, NewSlot, SlotRandomness, UnlockedKeyFile};
pub use format::{
    COPY_LENGTH, CopyPosition, KEY_FILE_LENGTH, KEY_FILE_MAGIC, MAX_SLOT_IDENTIFIER_LENGTH,
    MAX_SLOTS, Slot, SlotKind,
};
pub use open::{KeyFile, Unlock};
