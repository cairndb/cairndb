//! The bytes of one copy of the key file (`spec/encryption.md` section 5.1): reading a copy,
//! checking that it is readable, and writing one with its MAC.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::derive::{DeriveLabel, derive};
use crate::grant::SUITE_1;
use crate::key::{KEY_LENGTH, Key};
use crate::passphrase::PassphraseCost;
use crate::seal::SEAL_OVERHEAD;

/// The length of the key file, in bytes: copy A then copy B.
pub const KEY_FILE_LENGTH: usize = 2 * COPY_LENGTH;
/// The length of one copy of the key file, in bytes.
pub const COPY_LENGTH: usize = 4096;
/// The most slots a key file has.
pub const MAX_SLOTS: usize = 16;
/// The longest identifier a key or challenge slot has, in bytes.
pub const MAX_SLOT_IDENTIFIER_LENGTH: usize = 1024;

/// The bytes each copy of a key file starts with.
pub const KEY_FILE_MAGIC: &[u8; 8] = b"CAIRNKEY";
const VERSION: u16 = 1;
/// Magic, version, suite and body length.
const HEADER_LENGTH: usize = 8 + 2 + 2 + 2;
const MAC_LENGTH: usize = 32;
/// Sequence number, file id, page size, reserved bytes, key check value and number of slots.
const BODY_FIXED_LENGTH: usize = 8 + 16 + 4 + 1 + 32 + 1;
/// Kind, slot id and length of the parameters.
const SLOT_FIXED_LENGTH: usize = 1 + 8 + 2;
/// The file key, sealed.
pub(crate) const SEALED_KEY_LENGTH: usize = KEY_LENGTH + SEAL_OVERHEAD;
/// The reserved bytes per page of suite 1: a nonce and a tag.
pub(crate) const RESERVED_BYTES: u8 = 40;
/// Memory (`u32`), passes (`u32`), lanes (`u8`) and salt (16 bytes).
const PASSPHRASE_PARAMETERS_LENGTH: usize = 4 + 4 + 1 + 16;

/// Which copy of the key file: A in its first 4,096 bytes, B in its last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CopyPosition {
    /// Copy A, bytes 0 to 4,095.
    A,
    /// Copy B, bytes 4,096 to 8,191.
    B,
}

impl CopyPosition {
    /// Where the copy starts in the key file, in bytes.
    #[must_use]
    pub fn offset(self) -> u64 {
        match self {
            Self::A => 0,
            Self::B => COPY_LENGTH as u64,
        }
    }

    /// The other copy.
    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    pub(crate) fn range(self) -> std::ops::Range<usize> {
        match self {
            Self::A => 0..COPY_LENGTH,
            Self::B => COPY_LENGTH..KEY_FILE_LENGTH,
        }
    }
}

/// What a key slot holds, by its kind byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SlotKind {
    /// Kind 1: unlocked by a 32-byte wrapping key handed to CairnDB.
    Key,
    /// Kind 2: unlocked by a passphrase, through Argon2id.
    Passphrase,
    /// Kind 3: unlocked by a key's 32-byte answer to the slot's challenge.
    Challenge,
    /// A kind this version does not know. Such a slot is kept as it is when the key file
    /// changes, but cannot be unlocked.
    Unknown(u8),
}

impl SlotKind {
    fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Self::Key,
            2 => Self::Passphrase,
            3 => Self::Challenge,
            other => Self::Unknown(other),
        }
    }

    pub(crate) fn byte(self) -> u8 {
        match self {
            Self::Key => 1,
            Self::Passphrase => 2,
            Self::Challenge => 3,
            Self::Unknown(byte) => byte,
        }
    }
}

/// One key slot of a key file: one way to unlock the file key.
///
/// Before the key file is unlocked, a slot's fields are not yet authenticated: they serve only
/// to find the secret that unlocks it (a key store item, a passkey).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub(crate) kind: SlotKind,
    pub(crate) id: [u8; 8],
    pub(crate) parameters: Vec<u8>,
    pub(crate) sealed: [u8; SEALED_KEY_LENGTH],
}

impl Slot {
    /// The slot's kind.
    #[must_use]
    pub fn kind(&self) -> SlotKind {
        self.kind
    }

    /// The slot's id, 8 random bytes.
    #[must_use]
    pub fn id(&self) -> [u8; 8] {
        self.id
    }

    /// The identifier a binding uses to find a key or challenge slot's secret again (a key store
    /// item's name, a passkey's credential id); `None` for other kinds. CairnDB does not
    /// interpret it.
    #[must_use]
    pub fn identifier(&self) -> Option<&[u8]> {
        matches!(self.kind, SlotKind::Key | SlotKind::Challenge).then_some(&self.parameters)
    }

    /// A passphrase slot's Argon2id cost, not yet checked against the limits; `None` for other
    /// kinds and for a passphrase slot whose parameters are not 25 bytes.
    #[must_use]
    pub fn passphrase_cost(&self) -> Option<PassphraseCost> {
        self.passphrase_parameters().map(|(cost, _)| cost)
    }

    /// A passphrase slot's cost and salt.
    pub(crate) fn passphrase_parameters(&self) -> Option<(PassphraseCost, [u8; 16])> {
        if self.kind != SlotKind::Passphrase {
            return None;
        }
        let parameters: &[u8; PASSPHRASE_PARAMETERS_LENGTH] =
            self.parameters.as_slice().try_into().ok()?;
        let (memory, rest) = parameters.split_first_chunk::<4>()?;
        let (passes, rest) = rest.split_first_chunk::<4>()?;
        let (lanes, salt) = rest.split_first_chunk::<1>()?;
        let cost = PassphraseCost {
            memory_kib: u32::from_be_bytes(*memory),
            passes: u32::from_be_bytes(*passes),
            lanes: lanes[0],
        };
        Some((cost, salt.try_into().ok()?))
    }

    /// The parameters of a new passphrase slot.
    pub(crate) fn passphrase_parameter_bytes(cost: PassphraseCost, salt: &[u8; 16]) -> Vec<u8> {
        let mut parameters = Vec::with_capacity(PASSPHRASE_PARAMETERS_LENGTH);
        parameters.extend_from_slice(&cost.memory_kib.to_be_bytes());
        parameters.extend_from_slice(&cost.passes.to_be_bytes());
        parameters.push(cost.lanes);
        parameters.extend_from_slice(salt);
        parameters
    }

    /// The associated data of the sealed file key: `"CAIRNKEY" || suite id || file id || kind ||
    /// slot id || p || parameters`.
    pub(crate) fn associated_data(&self, suite: u16, file_id: &[u8; 16]) -> Vec<u8> {
        let mut aad = Vec::with_capacity(8 + 2 + 16 + SLOT_FIXED_LENGTH + self.parameters.len());
        aad.extend_from_slice(KEY_FILE_MAGIC);
        aad.extend_from_slice(&suite.to_be_bytes());
        aad.extend_from_slice(file_id);
        self.write_head(&mut aad);
        aad.extend_from_slice(&self.parameters);
        aad
    }

    /// The context of the slot key: file id, slot id.
    pub(crate) fn slot_key_context(&self, file_id: &[u8; 16]) -> [u8; 24] {
        let mut context = [0; 24];
        context[..16].copy_from_slice(file_id);
        context[16..].copy_from_slice(&self.id);
        context
    }

    /// The slot's length in a copy, in bytes.
    pub(crate) fn encoded_length(&self) -> usize {
        SLOT_FIXED_LENGTH + self.parameters.len() + SEALED_KEY_LENGTH
    }

    /// Kind, slot id and the length of the parameters.
    fn write_head(&self, bytes: &mut Vec<u8>) {
        bytes.push(self.kind.byte());
        bytes.extend_from_slice(&self.id);
        let length =
            u16::try_from(self.parameters.len()).expect("slot parameters are at most 1,024 bytes");
        bytes.extend_from_slice(&length.to_be_bytes());
    }
}

/// What reading one copy found (`spec/encryption.md` section 5.2, step 1).
pub(crate) enum CopyRead {
    /// The copy is readable. Its suite may be one this version does not know.
    Readable(ReadableCopy),
    /// The copy has the magic and a version higher than this version knows.
    TooNew,
    /// The copy is not readable: torn, cut short or changed.
    NotReadable,
}

/// A readable copy of the key file, not yet authenticated.
pub(crate) struct ReadableCopy {
    pub(crate) suite: u16,
    pub(crate) sequence: u64,
    pub(crate) file_id: [u8; 16],
    pub(crate) page_size: u32,
    pub(crate) key_check: [u8; 32],
    pub(crate) slots: Vec<Slot>,
    /// The copy's 4,096 bytes.
    pub(crate) bytes: Box<[u8; COPY_LENGTH]>,
    /// How many bytes the MAC covers: every byte before it.
    pub(crate) mac_offset: usize,
}

impl ReadableCopy {
    /// Whether the MAC computed with `file_key` matches, checked in constant time.
    pub(crate) fn mac_matches(&self, file_key: &Key) -> bool {
        mac(file_key, &self.file_id)
            .chain_update(&self.bytes[..self.mac_offset])
            .verify_slice(&self.bytes[self.mac_offset..self.mac_offset + MAC_LENGTH])
            .is_ok()
    }
}

/// Reads one copy: `bytes` is what the key file holds at the copy's place, possibly cut short.
pub(crate) fn read_copy(bytes: &[u8]) -> CopyRead {
    let Ok(bytes) = <&[u8; COPY_LENGTH]>::try_from(bytes) else {
        return CopyRead::NotReadable;
    };
    let mut reader = Reader(bytes);
    if reader.take::<8>() != Some(KEY_FILE_MAGIC) {
        return CopyRead::NotReadable;
    }
    match reader.u16() {
        Some(VERSION) => {}
        Some(version) if version > VERSION => return CopyRead::TooNew,
        _ => return CopyRead::NotReadable,
    }
    read_version_1(bytes).map_or(CopyRead::NotReadable, CopyRead::Readable)
}

/// Reads a copy of version 1 after its magic and version, or `None` when it is not readable.
fn read_version_1(bytes: &[u8; COPY_LENGTH]) -> Option<ReadableCopy> {
    let mut header = Reader(&bytes[10..HEADER_LENGTH]);
    let suite = header.u16()?;
    let body_length = usize::from(header.u16()?);
    let mac_offset = HEADER_LENGTH + body_length;
    if mac_offset + MAC_LENGTH > COPY_LENGTH
        || bytes[mac_offset + MAC_LENGTH..].iter().any(|&b| b != 0)
    {
        return None;
    }

    let mut body = Reader(&bytes[HEADER_LENGTH..mac_offset]);
    let sequence = u64::from_be_bytes(*body.take()?);
    let file_id = *body.take()?;
    let page_size = u32::from_be_bytes(*body.take()?);
    let reserved = body.u8()?;
    let key_check = *body.take()?;
    let slot_count = usize::from(body.u8()?);
    if reserved != RESERVED_BYTES || !page_size_is_valid(page_size) || slot_count > MAX_SLOTS {
        return None;
    }
    let mut slots = Vec::with_capacity(slot_count);
    for _ in 0..slot_count {
        let kind = SlotKind::from_byte(body.u8()?);
        let id = *body.take()?;
        let length = usize::from(body.u16()?);
        if length > MAX_SLOT_IDENTIFIER_LENGTH {
            return None;
        }
        let parameters = body.slice(length)?.to_vec();
        let sealed = *body.take()?;
        slots.push(Slot {
            kind,
            id,
            parameters,
            sealed,
        });
    }
    if !body.0.is_empty() {
        return None;
    }
    Some(ReadableCopy {
        suite,
        sequence,
        file_id,
        page_size,
        key_check,
        slots,
        bytes: Box::new(*bytes),
        mac_offset,
    })
}

/// What a copy holds, ready to be written.
pub(crate) struct Contents {
    pub(crate) file_key: Key,
    pub(crate) file_id: [u8; 16],
    pub(crate) page_size: u32,
    pub(crate) sequence: u64,
    pub(crate) slots: Vec<Slot>,
}

impl Contents {
    /// The copy's length up to the end of its MAC, in bytes, with these slots.
    pub(crate) fn encoded_length_of<'a>(slots: impl IntoIterator<Item = &'a Slot>) -> usize {
        HEADER_LENGTH
            + BODY_FIXED_LENGTH
            + slots.into_iter().map(Slot::encoded_length).sum::<usize>()
            + MAC_LENGTH
    }

    /// The copy's 4,096 bytes, with its MAC, in suite 1.
    pub(crate) fn encode(&self) -> Box<[u8; COPY_LENGTH]> {
        let length = Self::encoded_length_of(&self.slots);
        assert!(
            length <= COPY_LENGTH && self.slots.len() <= MAX_SLOTS,
            "a key file's slots fit in its copy"
        );
        let body_length = u16::try_from(length - HEADER_LENGTH - MAC_LENGTH)
            .expect("the body fits in 4,096 bytes");
        let slot_count = u8::try_from(self.slots.len()).expect("at most 16 slots");
        let key_check = derive(
            self.file_key.as_bytes(),
            DeriveLabel::FileKeyCheck,
            &self.file_id,
        );

        let mut bytes = Vec::with_capacity(COPY_LENGTH);
        bytes.extend_from_slice(KEY_FILE_MAGIC);
        bytes.extend_from_slice(&VERSION.to_be_bytes());
        bytes.extend_from_slice(&SUITE_1.to_be_bytes());
        bytes.extend_from_slice(&body_length.to_be_bytes());
        bytes.extend_from_slice(&self.sequence.to_be_bytes());
        bytes.extend_from_slice(&self.file_id);
        bytes.extend_from_slice(&self.page_size.to_be_bytes());
        bytes.push(RESERVED_BYTES);
        bytes.extend_from_slice(key_check.as_bytes());
        bytes.push(slot_count);
        for slot in &self.slots {
            slot.write_head(&mut bytes);
            bytes.extend_from_slice(&slot.parameters);
            bytes.extend_from_slice(&slot.sealed);
        }
        let tag = mac(&self.file_key, &self.file_id)
            .chain_update(&bytes)
            .finalize()
            .into_bytes();
        bytes.extend_from_slice(&tag);
        bytes.resize(COPY_LENGTH, 0);
        Box::new(bytes.try_into().expect("the copy is 4,096 bytes"))
    }
}

/// Whether `page_size` is a power of two from 512 to 65,536.
pub(crate) fn page_size_is_valid(page_size: u32) -> bool {
    page_size.is_power_of_two() && (512..=65_536).contains(&page_size)
}

/// The MAC of a copy, keyed with `derive(file key, "key-file-mac", file id)`, before any byte.
fn mac(file_key: &Key, file_id: &[u8; 16]) -> Hmac<Sha256> {
    let mac_key = derive(file_key.as_bytes(), DeriveLabel::KeyFileMac, file_id);
    <Hmac<Sha256> as KeyInit>::new_from_slice(mac_key.as_bytes())
        .expect("HMAC takes a key of any length")
}

/// Reads fields from the front of a copy's bytes.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Option<&'a [u8; N]> {
        let (taken, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(taken)
    }

    fn slice(&mut self, length: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(taken)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|byte| byte[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take().map(|bytes| u16::from_be_bytes(*bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    /// Both copies of `keyfile-001`, read and written again, are the same bytes.
    #[test]
    fn keyfile_001_copies_are_written_byte_for_byte() {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../spec/vectors/encryption/keyfile-001.json"
        ))
        .unwrap();
        let hex = |name: &str| -> Vec<u8> {
            let text = vector[name].as_str().unwrap();
            (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
                .collect()
        };
        let file = hex("file");
        let file_key = Key::from_bytes(hex("fileKey").try_into().unwrap());
        for (position, copy_name) in [(CopyPosition::A, "copyA"), (CopyPosition::B, "copyB")] {
            let bytes = &file[position.range()];
            let CopyRead::Readable(copy) = read_copy(bytes) else {
                panic!("{copy_name} is readable");
            };
            assert!(copy.mac_matches(&file_key), "{copy_name}");
            assert_eq!(copy.sequence, vector[copy_name]["sequence"]);
            assert_eq!(copy.slots.len() as u64, vector[copy_name]["slots"]);
            assert_eq!(copy.key_check.as_slice(), hex("keyCheck"));
            let contents = Contents {
                file_key: file_key.clone(),
                file_id: copy.file_id,
                page_size: copy.page_size,
                sequence: copy.sequence,
                slots: copy.slots,
            };
            assert_eq!(contents.encode().as_slice(), bytes, "{copy_name}");
        }
    }
}
