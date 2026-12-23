//! Opening the key file (`spec/encryption.md` section 5.2): reading both copies, unlocking with
//! the file key or a slot, and picking the newest whole copy.

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::grant::{SUITE_1, check_values_match};
use crate::key::Key;
use crate::labels::slot_challenge;
use crate::passphrase::passphrase_secret;
use crate::seal::open_key;

use super::change::UnlockedKeyFile;
use super::format::{
    Contents, CopyPosition, CopyRead, KEY_FILE_LENGTH, ReadableCopy, Slot, SlotKind, read_copy,
};

/// What unlocks the key file: the file key itself, or the secret of one of its slots.
#[derive(Clone, Copy)]
pub enum Unlock<'a> {
    /// The file key, given by the app with no slot.
    FileKey(&'a Key),
    /// The 32-byte wrapping key of the key slot (kind 1) with this id.
    Key {
        /// The slot's id.
        slot_id: [u8; 8],
        /// The wrapping key, from the app or the platform's key store.
        wrapping_key: &'a Key,
    },
    /// The passphrase of the passphrase slot (kind 2) with this id.
    Passphrase {
        /// The slot's id.
        slot_id: [u8; 8],
        /// The passphrase, normalised to NFC before it is stretched.
        passphrase: &'a str,
    },
    /// The answer to a challenge of the challenge slot (kind 3) with this id: 32 bytes from a
    /// key the platform keeps. The challenge is one that [`KeyFile::challenges`] gives; only the
    /// copies whose slot has that challenge are tried with this answer.
    Challenge {
        /// The slot's id.
        slot_id: [u8; 8],
        /// The challenge that was answered.
        challenge: [u8; 32],
        /// The 32-byte answer.
        answer: &'a Key,
    },
}

impl Unlock<'_> {
    /// Whether this unlock is for `slot` of `copy`: its id and kind, and for a challenge slot,
    /// the challenge that was answered.
    fn is_for(&self, copy: &ReadableCopy, slot: &Slot) -> bool {
        match *self {
            Self::Challenge {
                slot_id, challenge, ..
            } => {
                slot.id == slot_id
                    && slot.kind == SlotKind::Challenge
                    && slot_challenge(&copy.file_id, &slot_id) == challenge
            }
            _ => self.slot() == Some((slot.id, slot.kind)),
        }
    }

    /// The slot this unlock is for, and its kind; `None` for the file key.
    fn slot(&self) -> Option<([u8; 8], SlotKind)> {
        match *self {
            Self::FileKey(_) => None,
            Self::Key { slot_id, .. } => Some((slot_id, SlotKind::Key)),
            Self::Passphrase { slot_id, .. } => Some((slot_id, SlotKind::Passphrase)),
            Self::Challenge { slot_id, .. } => Some((slot_id, SlotKind::Challenge)),
        }
    }
}

/// A key file's bytes, read but not unlocked (section 5.2, steps 1 and 2): at least one copy is
/// readable and of suite 1. Its slots tell the caller which secrets can unlock it; they are not
/// authenticated until [`KeyFile::unlock`] succeeds.
pub struct KeyFile {
    /// Each copy, A then B, if it is readable and of suite 1.
    copies: [Option<ReadableCopy>; 2],
    /// Whether each copy, A then B, should be rewritten once a whole copy is found: it is not
    /// readable, so a stop tore it or it was changed. A copy too new or of an unknown suite is
    /// left alone.
    repairable: [bool; 2],
}

impl KeyFile {
    /// Reads a key file's bytes: copy A from its first 4,096 bytes, copy B from the next 4,096.
    /// Bytes past 8,192 are not read.
    ///
    /// # Errors
    ///
    /// [`Error::FormatTooNew`] when no copy is readable and one has a version higher than 1;
    /// [`Error::UnsupportedSuite`] when no readable copy is of suite 1 and one is of another
    /// suite; [`Error::KeyFileUnreadable`] when no copy is readable.
    pub fn read(bytes: &[u8]) -> Result<Self, Error> {
        let bytes = &bytes[..bytes.len().min(KEY_FILE_LENGTH)];
        let read = |position: CopyPosition| {
            let range = position.range();
            read_copy(&bytes[range.start.min(bytes.len())..range.end.min(bytes.len())])
        };
        let reads = [read(CopyPosition::A), read(CopyPosition::B)];

        let readable = reads
            .iter()
            .any(|read| matches!(read, CopyRead::Readable(_)));
        let too_new = reads.iter().any(|read| matches!(read, CopyRead::TooNew));
        if !readable {
            return Err(if too_new {
                Error::FormatTooNew
            } else {
                Error::KeyFileUnreadable
            });
        }
        let repairable = [0, 1].map(|i| matches!(reads[i], CopyRead::NotReadable));
        let copies = reads.map(|read| match read {
            CopyRead::Readable(copy) if copy.suite == SUITE_1 => Some(copy),
            _ => None,
        });
        if copies.iter().all(Option::is_none) {
            return Err(Error::UnsupportedSuite);
        }
        Ok(Self { copies, repairable })
    }

    /// The file id of the newest readable copy (copy A if both have the same sequence number).
    /// Not authenticated until the file is unlocked; a challenge slot's challenges come from
    /// [`KeyFile::challenges`], since each copy has its own.
    #[must_use]
    pub fn file_id(&self) -> [u8; 16] {
        self.newest_readable().file_id
    }

    /// Whether this is a key file as its creation wrote it: both copies readable, with sequence
    /// number 1. Its database may still be being made; one changed since had its database made
    /// (section 5.7). Not authenticated until the file is unlocked.
    #[must_use]
    pub fn is_as_created(&self) -> bool {
        self.copies
            .iter()
            .all(|copy| copy.as_ref().is_some_and(|copy| copy.sequence == 1))
    }

    /// The slots of the newest readable copy (copy A if both have the same sequence number),
    /// then those of the other copy whose ids it does not have. Not authenticated until the file
    /// is unlocked. A slot that only the older copy has may be one a change removed: it unlocks
    /// only if the newest whole copy still has it, so it fails with `wrongKey` once that copy
    /// is whole.
    #[must_use]
    pub fn slots(&self) -> Vec<&Slot> {
        let newest = self.newest_readable();
        let mut slots: Vec<&Slot> = newest.slots.iter().collect();
        for copy in self.copies.iter().flatten() {
            for slot in &copy.slots {
                if slots.iter().all(|known| known.id != slot.id) {
                    slots.push(slot);
                }
            }
        }
        slots
    }

    /// The distinct challenges of the challenge slot with `slot_id`, one per readable copy that
    /// has it, the newest copy's first: `SHA-256("cairndb/s1/slot-challenge" || 0x00 || file id
    /// || slot id)` with that copy's file id. There is one unless a copy was changed; the caller
    /// answers the first, and tries the next if the unlock fails with `wrongKey`.
    #[must_use]
    pub fn challenges(&self, slot_id: [u8; 8]) -> Vec<[u8; 32]> {
        let mut challenges = Vec::new();
        for copy in self.by_sequence() {
            let has_slot = copy
                .slots
                .iter()
                .any(|slot| slot.id == slot_id && slot.kind == SlotKind::Challenge);
            let challenge = slot_challenge(&copy.file_id, &slot_id);
            if has_slot && !challenges.contains(&challenge) {
                challenges.push(challenge);
            }
        }
        challenges
    }

    /// Unlocks the key file (section 5.2, steps 3 to 6). The copies are tried newest first, by
    /// their sequence numbers: the first file key that a copy gives (the key given, or the
    /// plaintext of the slot the secret opens) and that makes a copy's MAC match is the file key,
    /// since every copy of one key file has the same file key. Every readable copy is then
    /// checked with it, and the newest whole copy is taken. A copy that fails in any way
    /// (changed, damaged, a slot that cannot be stretched on this device) is skipped. When a slot
    /// unlocks, the newest whole copy must still have that slot: a slot removed by a change that
    /// a stop interrupted does not open the key file.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSuchSlot`] when no readable copy has a slot of the unlock's id and kind (and,
    ///   for a challenge slot, the challenge given).
    /// - [`Error::WrongKey`] when no copy is whole and nothing was found damaged: the key or the
    ///   slot's secret is wrong; or when the slot that unlocked is not in the newest whole copy.
    /// - When no copy is whole but the key is right (a slot's commitment matched, or a copy's
    ///   key check value): [`Error::CostOutOfLimits`] when a passphrase slot's cost is outside
    ///   the limits of section 5.1 (it is never run), [`Error::KeyFileDamaged`] otherwise (a
    ///   passphrase slot whose parameters are not 25 bytes counts as damaged). Both are
    ///   `storage`.
    /// - When no copy gave a key: [`Error::OutOfMemory`] when the device cannot give a
    ///   passphrase slot's memory, [`Error::PassphraseTooLong`] for a passphrase too long to
    ///   stretch.
    pub fn unlock(&self, unlock: Unlock<'_>) -> Result<UnlockedKeyFile, Error> {
        let mut damage = None;
        let mut failure = None;
        let mut stretched = Stretched::default();
        let mut slot_found = false;
        let mut file_key = None;

        for copy in self.by_sequence() {
            let candidate = if let Unlock::FileKey(key) = unlock {
                key.clone()
            } else {
                let Some(slot) = copy.slots.iter().find(|slot| unlock.is_for(copy, slot)) else {
                    continue;
                };
                slot_found = true;
                match open_slot(copy, slot, unlock, &mut stretched) {
                    // The slot opened: the secret is right, so if no copy is whole, the file is
                    // damaged, whatever its key check value holds.
                    Ok(SlotOpened::Key(key)) => {
                        damage.get_or_insert(Error::KeyFileDamaged);
                        key
                    }
                    Ok(SlotOpened::WrongSecret) => continue,
                    Ok(SlotOpened::Damaged(error)) => {
                        damage.get_or_insert(error);
                        continue;
                    }
                    Err(error) => {
                        failure.get_or_insert(error);
                        continue;
                    }
                }
            };
            if self
                .copies
                .iter()
                .flatten()
                .any(|c| c.mac_matches(&candidate))
            {
                file_key = Some(candidate);
                break;
            }
            let check = derive(
                candidate.as_bytes(),
                DeriveLabel::FileKeyCheck,
                &copy.file_id,
            );
            if check_values_match(check.as_bytes(), &copy.key_check) {
                damage.get_or_insert(Error::KeyFileDamaged);
            }
        }

        let Some(file_key) = file_key else {
            if unlock.slot().is_some() && !slot_found {
                return Err(Error::NoSuchSlot);
            }
            return Err(damage.or(failure).unwrap_or(Error::WrongKey));
        };
        let (position, copy) = self.newest_whole(&file_key).ok_or(Error::KeyFileDamaged)?;
        if let Some((slot_id, kind)) = unlock.slot()
            && !copy.slots.iter().any(|s| s.id == slot_id && s.kind == kind)
        {
            return Err(Error::WrongKey);
        }
        let other = position.other();
        let needs_repair = match &self.copies[index(other)] {
            Some(other_copy) => other_copy.bytes != copy.bytes,
            None => self.repairable[index(other)],
        };
        Ok(UnlockedKeyFile {
            contents: Contents {
                file_key,
                file_id: copy.file_id,
                page_size: copy.page_size,
                sequence: copy.sequence,
                slots: copy.slots.clone(),
            },
            read_from: position,
            needs_repair,
        })
    }

    /// The newest copy whose MAC matches with `file_key`; copy A if both have the same sequence
    /// number.
    /// Two whole copies with one sequence number must be equal (section 5.2); if they are not
    /// (two changes made from one read and written in turn), copy A is used and the key file
    /// needs repair, which writes it to both copies.
    fn newest_whole(&self, file_key: &Key) -> Option<(CopyPosition, &ReadableCopy)> {
        let whole = |i: usize| {
            self.copies[i]
                .as_ref()
                .filter(|copy| copy.mac_matches(file_key))
        };
        match (whole(0), whole(1)) {
            (Some(a), Some(b)) if b.sequence > a.sequence => Some((CopyPosition::B, b)),
            (Some(a), _) => Some((CopyPosition::A, a)),
            (None, Some(b)) => Some((CopyPosition::B, b)),
            (None, None) => None,
        }
    }

    /// The readable copies of suite 1, newest first; copy A first if both have the same sequence
    /// number.
    fn by_sequence(&self) -> impl Iterator<Item = &ReadableCopy> {
        let [a, b] = &self.copies;
        let (first, second) = match (a, b) {
            (Some(a), Some(b)) if b.sequence > a.sequence => (Some(b), Some(a)),
            _ => (a.as_ref(), b.as_ref()),
        };
        first.into_iter().chain(second)
    }

    /// The newest readable copy of suite 1; copy A if both have the same sequence number.
    fn newest_readable(&self) -> &ReadableCopy {
        self.by_sequence()
            .next()
            .expect("a read key file has a readable copy of suite 1")
    }
}

impl std::fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyFile")
            .field("file_id", &self.file_id())
            .field("slots", &self.slots())
            .finish_non_exhaustive()
    }
}

fn index(position: CopyPosition) -> usize {
    match position {
        CopyPosition::A => 0,
        CopyPosition::B => 1,
    }
}

/// What opening one slot of one copy gave.
enum SlotOpened {
    /// The file key.
    Key(Key),
    /// The commitment did not match: the secret is not this slot's.
    WrongSecret,
    /// The slot is damaged (its commitment matched but its tag or length did not), or it is a
    /// passphrase slot outside the limits: the error to report if no copy is whole.
    Damaged(Error),
}

/// The secrets of passphrase slots already stretched, by their parameters, so that a slot found
/// in both copies is stretched once.
#[derive(Default)]
struct Stretched(Vec<(Vec<u8>, Key)>);

/// Opens `slot` of `copy` with the unlock's secret.
fn open_slot(
    copy: &ReadableCopy,
    slot: &Slot,
    unlock: Unlock<'_>,
    stretched: &mut Stretched,
) -> Result<SlotOpened, Error> {
    let secret = match unlock {
        Unlock::FileKey(_) => unreachable!("the file key opens no slot"),
        Unlock::Key { wrapping_key, .. } => wrapping_key.clone(),
        Unlock::Challenge { answer, .. } => answer.clone(),
        Unlock::Passphrase { passphrase, .. } => {
            let Some((cost, salt)) = slot.passphrase_parameters() else {
                return Ok(SlotOpened::Damaged(Error::KeyFileDamaged));
            };
            if cost.check().is_err() {
                return Ok(SlotOpened::Damaged(Error::CostOutOfLimits));
            }
            if let Some((_, secret)) = stretched.0.iter().find(|(p, _)| *p == slot.parameters) {
                secret.clone()
            } else {
                let secret = passphrase_secret(passphrase, cost, &salt)?;
                stretched.0.push((slot.parameters.clone(), secret.clone()));
                secret
            }
        }
    };
    let slot_key = derive(
        secret.as_bytes(),
        DeriveLabel::SlotKey,
        &slot.slot_key_context(&copy.file_id),
    );
    let aad = slot.associated_data(copy.suite, &copy.file_id);
    Ok(match open_key(&slot_key, &aad, &slot.sealed) {
        Ok(file_key) => SlotOpened::Key(file_key),
        Err(Error::Commitment) => SlotOpened::WrongSecret,
        Err(_) => SlotOpened::Damaged(Error::KeyFileDamaged),
    })
}
