//! Creating and changing the key file (`spec/encryption.md` section 5.1): new slots, removing a
//! slot, and the copies to write, in the order that keeps a whole copy at every point.

use std::convert::Infallible;

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::grant::SUITE_1;
use crate::key::Key;
use crate::passphrase::{PassphraseCost, passphrase_secret};
use crate::random::RandomSource;
use crate::seal::{NONCE_LENGTH, seal};

use super::format::{
    COPY_LENGTH, Contents, CopyPosition, KEY_FILE_LENGTH, MAX_SLOT_IDENTIFIER_LENGTH, MAX_SLOTS,
    SEALED_KEY_LENGTH, Slot, SlotKind, page_size_is_valid,
};

/// A key slot to add, with the secret that will unlock it.
#[derive(Clone, Copy)]
pub enum NewSlot<'a> {
    /// A key slot (kind 1), unlocked by a 32-byte wrapping key.
    Key {
        /// What the binding uses to find the wrapping key again, at most 1,024 bytes.
        identifier: &'a [u8],
        /// The wrapping key.
        wrapping_key: &'a Key,
    },
    /// A passphrase slot (kind 2), stretched with Argon2id at `cost`.
    Passphrase {
        /// The passphrase, normalised to NFC before it is stretched.
        passphrase: &'a str,
        /// The cost: the `passphraseCost` option, within the limits of section 5.1.
        cost: PassphraseCost,
    },
    /// A challenge slot (kind 3), unlocked by a key's answer to the slot's challenge. The
    /// challenge is [`slot_challenge`](crate::slot_challenge) of the file id and
    /// [`SlotRandomness::slot_id`], so the caller makes the randomness first.
    Challenge {
        /// What the binding uses to find the key again, at most 1,024 bytes.
        identifier: &'a [u8],
        /// The key's 32-byte answer to the challenge.
        answer: &'a Key,
    },
}

/// The random bytes one new slot needs: its id, a passphrase slot's salt and the seal's nonce.
/// It is used by one slot only: adding the slot takes it.
pub struct SlotRandomness {
    slot_id: [u8; 8],
    salt: [u8; 16],
    nonce: [u8; NONCE_LENGTH],
}

impl SlotRandomness {
    /// Draws the slot id (8 bytes), the salt (16 bytes, used only by a passphrase slot) and the
    /// seal's nonce (24 bytes) from `random`, in that order.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn generate<R: RandomSource + ?Sized>(random: &R) -> Result<Self, R::Error> {
        let mut randomness = Self {
            slot_id: [0; 8],
            salt: [0; 16],
            nonce: [0; NONCE_LENGTH],
        };
        random.fill_random(&mut randomness.slot_id)?;
        random.fill_random(&mut randomness.salt)?;
        random.fill_random(&mut randomness.nonce)?;
        Ok(randomness)
    }

    /// As [`SlotRandomness::generate`], with the slot id given rather than drawn: a challenge
    /// slot whose challenge is answered before the key file is made keeps the id its challenge
    /// was computed from. The salt and then the nonce are drawn.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn with_slot_id<R: RandomSource + ?Sized>(
        slot_id: [u8; 8],
        random: &R,
    ) -> Result<Self, R::Error> {
        let mut randomness = Self {
            slot_id,
            salt: [0; 16],
            nonce: [0; NONCE_LENGTH],
        };
        random.fill_random(&mut randomness.salt)?;
        random.fill_random(&mut randomness.nonce)?;
        Ok(randomness)
    }

    /// The id the new slot will have.
    #[must_use]
    pub fn slot_id(&self) -> [u8; 8] {
        self.slot_id
    }
}

/// A key file being created (section 5.7, step 1): both copies with one sequence number, 1
/// unless its database is already made ([`NewKeyFile::for_a_made_database`]).
pub struct NewKeyFile {
    contents: Contents,
}

impl NewKeyFile {
    /// A key file with no slot for `file_key` (random) and `file_id` (random, made with the file
    /// key), for a database of `page_size`.
    ///
    /// # Errors
    ///
    /// [`Error::PageSize`] when `page_size` is not a power of two from 512 to 65,536.
    pub fn new(file_key: Key, file_id: [u8; 16], page_size: u32) -> Result<Self, Error> {
        if !page_size_is_valid(page_size) {
            return Err(Error::PageSize);
        }
        Ok(Self {
            contents: Contents {
                file_key,
                file_id,
                page_size,
                sequence: 1,
                slots: Vec::new(),
            },
        })
    }

    /// The key file of a database that is already made, a copy of another: it starts at sequence
    /// number 2, so that it is never taken for one whose database is still being made
    /// ([`KeyFile::is_as_created`](super::KeyFile::is_as_created)).
    #[must_use]
    pub fn for_a_made_database(mut self) -> Self {
        self.contents.sequence = 2;
        self
    }

    /// Adds a slot, and returns its id.
    ///
    /// # Errors
    ///
    /// As [`UnlockedKeyFile::add_slot`].
    pub fn add_slot(
        &mut self,
        slot: NewSlot<'_>,
        randomness: SlotRandomness,
    ) -> Result<[u8; 8], Error> {
        add_slot(&mut self.contents, slot, randomness)
    }

    /// The file id.
    #[must_use]
    pub fn file_id(&self) -> [u8; 16] {
        self.contents.file_id
    }

    /// The key file's 8,192 bytes: both copies, the same. The caller writes them to a
    /// file with another name, syncs it, renames it to the key file's name and syncs the folder,
    /// all before the first byte of the database file is written.
    #[must_use]
    pub fn to_bytes(&self) -> Box<[u8; KEY_FILE_LENGTH]> {
        let copy = self.contents.encode();
        let mut bytes = Box::new([0; KEY_FILE_LENGTH]);
        bytes[CopyPosition::A.range()].copy_from_slice(&*copy);
        bytes[CopyPosition::B.range()].copy_from_slice(&*copy);
        bytes
    }
}

/// An unlocked key file: the file key and the settings of its newest whole copy (section 5.2,
/// step 5).
///
/// A change (adding or removing a slot, or a repair) starts from the key file as it was just
/// read, so each takes the unlocked key file; the next change reads the key file again.
pub struct UnlockedKeyFile {
    pub(crate) contents: Contents,
    pub(crate) read_from: CopyPosition,
    pub(crate) needs_repair: bool,
}

impl UnlockedKeyFile {
    /// The file key.
    #[must_use]
    pub fn file_key(&self) -> &Key {
        &self.contents.file_key
    }

    /// The file id.
    #[must_use]
    pub fn file_id(&self) -> [u8; 16] {
        self.contents.file_id
    }

    /// The database's page size.
    #[must_use]
    pub fn page_size(&self) -> u32 {
        self.contents.page_size
    }

    /// The sequence number of the copy read.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.contents.sequence
    }

    /// The slots of the copy read.
    #[must_use]
    pub fn slots(&self) -> &[Slot] {
        &self.contents.slots
    }

    /// Which copy was the newest whole copy.
    #[must_use]
    pub fn read_from(&self) -> CopyPosition {
        self.read_from
    }

    /// Whether the other copy differs from the one read (it is damaged, torn, older, or not
    /// written yet by a change that a stop interrupted), so the key file should be rewritten
    /// with [`UnlockedKeyFile::repair`] and `keyFileRepaired` logged. A copy too new or of a
    /// suite this version does not know is left alone.
    #[must_use]
    pub fn needs_repair(&self) -> bool {
        self.needs_repair
    }

    /// Adds a slot: the next copy, with the slot after the others.
    ///
    /// # Errors
    ///
    /// - [`Error::SlotLimit`] when the key file has 16 slots, the identifier is over 1,024 bytes,
    ///   or the copy would not fit in its 4,096 bytes; [`Error::SlotIdTaken`] when a slot has the
    ///   new slot's id. Both are `invalidValue`; nothing is to be written.
    /// - For a passphrase slot: [`Error::CostOutOfLimits`] when the cost is outside the limits,
    ///   [`Error::OutOfMemory`] when the device cannot give its memory,
    ///   [`Error::PassphraseTooLong`] for a passphrase too long to stretch.
    /// - [`Error::KeyFileDamaged`] when the sequence number cannot grow.
    pub fn add_slot(
        mut self,
        slot: NewSlot<'_>,
        randomness: SlotRandomness,
    ) -> Result<KeyFileChange, Error> {
        add_slot(&mut self.contents, slot, randomness)?;
        self.change()
    }

    /// Removes the slot with `slot_id`: the next copy, without it. The file key does not change,
    /// so whoever kept the old key file and the slot's secret can still open the file.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchSlot`] when no slot has that id; [`Error::LastSlot`] when it is the last
    /// slot and `allow_no_slot` is false (only an app that opens the database by giving the file
    /// key itself, and asked for no slot, allows it); [`Error::KeyFileDamaged`] when the
    /// sequence number cannot grow.
    pub fn remove_slot(
        mut self,
        slot_id: [u8; 8],
        allow_no_slot: bool,
    ) -> Result<KeyFileChange, Error> {
        let slots = &mut self.contents.slots;
        let index = slots
            .iter()
            .position(|slot| slot.id == slot_id)
            .ok_or(Error::NoSuchSlot)?;
        if slots.len() == 1 && !allow_no_slot {
            return Err(Error::LastSlot);
        }
        slots.remove(index);
        self.change()
    }

    /// Rewrites the key file from the copy read, so that both copies are whole and the same
    /// (section 5.2): the next copy, with nothing else changed. A key file is raised from
    /// sequence number 1 the same way, once its database is made (section 5.7).
    ///
    /// # Errors
    ///
    /// [`Error::KeyFileDamaged`] when the sequence number cannot grow.
    pub fn repair(self) -> Result<KeyFileChange, Error> {
        self.change()
    }

    /// The next copy, to be written over the other copy first, then over the copy read.
    fn change(mut self) -> Result<KeyFileChange, Error> {
        self.contents.sequence = self
            .contents
            .sequence
            .checked_add(1)
            .ok_or(Error::KeyFileDamaged)?;
        Ok(KeyFileChange {
            copy: self.contents.encode(),
            first: self.read_from.other(),
        })
    }
}

impl std::fmt::Debug for UnlockedKeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnlockedKeyFile")
            .field("file_id", &self.contents.file_id)
            .field("page_size", &self.contents.page_size)
            .field("sequence", &self.contents.sequence)
            .field("slots", &self.contents.slots)
            .field("read_from", &self.read_from)
            .field("needs_repair", &self.needs_repair)
            .finish_non_exhaustive()
    }
}

/// A change to the key file, as the caller writes it (section 5.1): the new copy, written first
/// over [`KeyFileChange::first`] and synced, then over the other copy and synced. A stop at any
/// point leaves a whole copy: the one not being written.
#[derive(Debug)]
pub struct KeyFileChange {
    copy: Box<[u8; COPY_LENGTH]>,
    first: CopyPosition,
}

impl KeyFileChange {
    /// The new copy's 4,096 bytes.
    #[must_use]
    pub fn copy(&self) -> &[u8; COPY_LENGTH] {
        &self.copy
    }

    /// The copies to write the new copy over, in order: the copy that was not read, then the one
    /// that was. Each write is synced before the next.
    #[must_use]
    pub fn order(&self) -> [CopyPosition; 2] {
        [self.first, self.first.other()]
    }

    /// The copy written first: the one that was not read.
    #[must_use]
    pub fn first(&self) -> CopyPosition {
        self.first
    }
}

/// Adds a slot to `contents`, and returns its id.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the randomness is taken so that no two slots use it"
)]
fn add_slot(
    contents: &mut Contents,
    slot: NewSlot<'_>,
    randomness: SlotRandomness,
) -> Result<[u8; 8], Error> {
    let SlotRandomness {
        slot_id,
        salt,
        nonce,
    } = randomness;
    let (kind, parameters) = match slot {
        NewSlot::Key { identifier, .. } => (SlotKind::Key, identifier.to_vec()),
        NewSlot::Challenge { identifier, .. } => (SlotKind::Challenge, identifier.to_vec()),
        NewSlot::Passphrase { cost, .. } => (
            SlotKind::Passphrase,
            Slot::passphrase_parameter_bytes(cost, &salt),
        ),
    };
    if contents.slots.len() >= MAX_SLOTS || parameters.len() > MAX_SLOT_IDENTIFIER_LENGTH {
        return Err(Error::SlotLimit);
    }
    if contents.slots.iter().any(|known| known.id == slot_id) {
        return Err(Error::SlotIdTaken);
    }
    let mut new = Slot {
        kind,
        id: slot_id,
        parameters,
        sealed: [0; SEALED_KEY_LENGTH],
    };
    let with_new = contents.slots.iter().chain([&new]);
    if Contents::encoded_length_of(with_new) > COPY_LENGTH {
        return Err(Error::SlotLimit);
    }

    let secret = match slot {
        NewSlot::Key { wrapping_key, .. } => wrapping_key.clone(),
        NewSlot::Challenge { answer, .. } => answer.clone(),
        NewSlot::Passphrase { passphrase, cost } => passphrase_secret(passphrase, cost, &salt)?,
    };
    let slot_key = derive(
        secret.as_bytes(),
        DeriveLabel::SlotKey,
        &new.slot_key_context(&contents.file_id),
    );
    let aad = new.associated_data(SUITE_1, &contents.file_id);
    let sealed = seal(
        &slot_key,
        &aad,
        contents.file_key.as_bytes(),
        &GivenNonce(nonce),
    )
    .unwrap_or_else(|never| match never {});
    new.sealed = sealed.try_into().expect("a sealed key is 104 bytes");
    contents.slots.push(new);
    Ok(slot_id)
}

/// The nonce of a slot's seal, drawn with the slot's other random bytes.
struct GivenNonce([u8; NONCE_LENGTH]);

impl RandomSource for GivenNonce {
    type Error = Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Infallible> {
        bytes.copy_from_slice(&self.0);
        Ok(())
    }
}
