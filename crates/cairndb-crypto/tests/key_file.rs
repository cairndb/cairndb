//! The key file (`spec/encryption.md` sections 5.1 and 5.2): the vectors `keyfile-001` (its
//! copies byte for byte, unlocked by each slot) and `keyfile-002` (opening it after damage),
//! creating a key file, changing it in the order that keeps a whole copy, and its limits. They
//! run natively and in WebAssembly.

mod support;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::cell::RefCell;

use cairndb_crypto::{
    COPY_LENGTH, CopyPosition, Error, KEY_FILE_LENGTH, Key, KeyFile, KeyFileChange, NewKeyFile,
    NewSlot, PassphraseCost, SlotKind, SlotRandomness, Unlock, UnlockedKeyFile,
};
use serde_json::Value;
use support::Fixed;

const KEYFILE_001: &str = include_str!("../../../spec/vectors/encryption/keyfile-001.json");
const KEYFILE_002: &str = include_str!("../../../spec/vectors/encryption/keyfile-002.json");

#[test]
fn keyfile_001_unlocks_with_each_slot_and_the_file_key() {
    let vector = vector(KEYFILE_001);
    let bytes = hex(&vector["file"]);
    assert_eq!(bytes.len(), KEY_FILE_LENGTH);
    let key_file = KeyFile::read(&bytes).unwrap();
    assert_eq!(key_file.file_id().as_slice(), hex(&vector["fileId"]));
    let slots = &vector["slots"];
    let listed: Vec<_> = key_file.slots().iter().map(|slot| slot.id()).collect();
    assert_eq!(listed, [0, 1, 2].map(|i| slot_id(&slots[i])));
    assert_eq!(
        key_file.slots()[1].passphrase_cost(),
        Some(PassphraseCost::MINIMUM)
    );
    assert_eq!(key_file.slots()[0].identifier(), Some(&[][..]));
    assert_eq!(key_file.slots()[1].identifier(), None);

    let file_key = key(&vector["fileKey"]);
    let wrapping_key = key(&slots[0]["wrappingKey"]);
    let answer = key(&slots[2]["response"]);
    let unlocks = [
        Unlock::FileKey(&file_key),
        Unlock::Key {
            slot_id: slot_id(&slots[0]),
            wrapping_key: &wrapping_key,
        },
        Unlock::Passphrase {
            slot_id: slot_id(&slots[1]),
            passphrase: slots[1]["passphrase"].as_str().unwrap(),
        },
        Unlock::Challenge {
            slot_id: slot_id(&slots[2]),
            challenge: hex(&slots[2]["challenge"]).try_into().unwrap(),
            answer: &answer,
        },
    ];
    assert_eq!(
        key_file.challenges(slot_id(&slots[2])),
        [<[u8; 32]>::try_from(hex(&slots[2]["challenge"])).unwrap()]
    );
    for unlock in unlocks {
        let unlocked = key_file.unlock(unlock).unwrap();
        assert_eq!(unlocked.file_key().as_bytes(), file_key.as_bytes());
        assert_eq!(unlocked.file_id().as_slice(), hex(&vector["fileId"]));
        assert_eq!(u64::from(unlocked.page_size()), vector["pageSize"]);
        assert_eq!(unlocked.sequence(), vector["copyA"]["sequence"]);
        assert_eq!(unlocked.read_from(), CopyPosition::A);
        assert_eq!(unlocked.slots().len(), 3);
        // Copy B is older: the key file is to be rewritten.
        assert!(unlocked.needs_repair());
    }
}

#[test]
fn keyfile_001_copy_a_is_copy_b_with_the_challenge_slot_added() {
    let vector = vector(KEYFILE_001);
    let mut bytes = hex(&vector["file"]);
    let copy_a = bytes[..COPY_LENGTH].to_vec();
    // Copy A's MAC changed: copy B (sequence 5, two slots) is read.
    bytes[446] ^= 1;
    let file_key = key(&vector["fileKey"]);
    let unlocked = KeyFile::read(&bytes)
        .unwrap()
        .unlock(Unlock::FileKey(&file_key))
        .unwrap();
    assert_eq!(
        (unlocked.read_from(), unlocked.sequence()),
        (CopyPosition::B, 5)
    );

    let slot = &vector["slots"][2];
    let answer = key(&slot["response"]);
    let randomness = randomness(&slot_id(slot), &hex(&slot["nonce"]));
    let change = unlocked
        .add_slot(
            NewSlot::Challenge {
                identifier: &hex(&slot["params"]),
                answer: &answer,
            },
            randomness,
        )
        .unwrap();
    assert_eq!(change.copy().as_slice(), copy_a);
    assert_eq!(change.order(), [CopyPosition::A, CopyPosition::B]);
}

#[test]
fn a_new_key_file_seals_its_slots_as_keyfile_001_does() {
    let vector = vector(KEYFILE_001);
    let slots = &vector["slots"];
    let mut new = NewKeyFile::new(
        key(&vector["fileKey"]),
        hex(&vector["fileId"]).try_into().unwrap(),
        4096,
    )
    .unwrap();
    let wrapping_key = key(&slots[0]["wrappingKey"]);
    let id = new
        .add_slot(
            NewSlot::Key {
                identifier: &[],
                wrapping_key: &wrapping_key,
            },
            randomness(&slot_id(&slots[0]), &hex(&slots[0]["nonce"])),
        )
        .unwrap();
    assert_eq!(id, slot_id(&slots[0]));
    let passphrase_randomness = Fixed(RefCell::new(
        [
            hex(&slots[1]["slotId"]),
            hex(&slots[1]["salt"]),
            hex(&slots[1]["nonce"]),
        ]
        .concat(),
    ));
    new.add_slot(
        NewSlot::Passphrase {
            passphrase: slots[1]["passphrase"].as_str().unwrap(),
            cost: PassphraseCost::MINIMUM,
        },
        SlotRandomness::generate(&passphrase_randomness).unwrap(),
    )
    .unwrap();

    let bytes = new.to_bytes();
    assert_eq!(bytes[..COPY_LENGTH], bytes[COPY_LENGTH..]);
    let unlocked = KeyFile::read(&*bytes)
        .unwrap()
        .unlock(Unlock::Key {
            slot_id: slot_id(&slots[0]),
            wrapping_key: &wrapping_key,
        })
        .unwrap();
    assert_eq!(
        (unlocked.sequence(), unlocked.read_from()),
        (1, CopyPosition::A)
    );
    assert!(!unlocked.needs_repair());
    // The slots are those of keyfile-001's copy B, byte for byte.
    let copy_b = KeyFile::read(&hex(&vector["file"])[COPY_LENGTH..].repeat(2)).unwrap();
    let expected: Vec<_> = copy_b.slots().into_iter().cloned().collect();
    assert_eq!(unlocked.slots(), expected.as_slice());
}

#[test]
fn keyfile_002() {
    let base = vector(KEYFILE_001);
    let vector = vector(KEYFILE_002);
    for case in vector["cases"].as_array().unwrap() {
        let note = case["note"].as_str().unwrap();
        let mut bytes = hex(&base["file"]);
        for offset in case["flip"].as_array().into_iter().flatten() {
            bytes[index(offset)] ^= 1;
        }
        for set in case["set"].as_array().into_iter().flatten() {
            let at = index(&set[0]);
            let value = hex(&set[1]);
            bytes[at..at + value.len()].copy_from_slice(&value);
        }
        if let Some(length) = case.get("truncate") {
            bytes.truncate(index(length));
        }

        let result = KeyFile::read(&bytes).and_then(|key_file| unlock(&key_file, &base, case));
        let expect = &case["expect"];
        if let Some(error) = expect.get("error") {
            assert_eq!(
                result.map(|_| ()).unwrap_err().name(),
                error.as_str().unwrap(),
                "{note}"
            );
        } else {
            let unlocked = result.unwrap_or_else(|error| panic!("{note}: {error:?}"));
            assert_eq!(unlocked.sequence(), expect["sequence"], "{note}");
            let from = if expect["fromCopy"] == "A" {
                CopyPosition::A
            } else {
                CopyPosition::B
            };
            assert_eq!(unlocked.read_from(), from, "{note}");
            if let Some(needs_repair) = expect.get("needsRepair") {
                assert_eq!(unlocked.needs_repair(), *needs_repair, "{note}");
            }
            assert_eq!(
                unlocked.file_key().as_bytes(),
                key(&base["fileKey"]).as_bytes()
            );
        }
    }
}

#[test]
fn keyfile_002_errors_are_the_expected_cases() {
    let base = vector(KEYFILE_001);
    let bytes = hex(&base["file"]);
    let slots = &base["slots"];
    let unlock_with = |bytes: &[u8], wrapping_key: &Key| {
        KeyFile::read(bytes)?.unlock(Unlock::Key {
            slot_id: slot_id(&slots[0]),
            wrapping_key,
        })
    };
    let right = key(&slots[0]["wrappingKey"]);
    let wrong = Key::from_bytes([9; 32]);
    assert_eq!(unlock_with(&bytes, &wrong).unwrap_err(), Error::WrongKey);

    let mut both_macs = bytes.clone();
    both_macs[446] ^= 1;
    // Copy B's MAC follows its 14-byte header and its body of 0x13d bytes.
    both_macs[COPY_LENGTH + 14 + 0x13d] ^= 1;
    assert_eq!(
        unlock_with(&both_macs, &right).unwrap_err(),
        Error::KeyFileDamaged
    );

    let mut tags = bytes.clone();
    tags[175] ^= 1;
    tags[4271] ^= 1;
    assert_eq!(
        unlock_with(&tags, &right).unwrap_err(),
        Error::KeyFileDamaged
    );

    let mut cost = bytes.clone();
    cost[202..206].copy_from_slice(&1024u32.to_be_bytes());
    cost[4298..4302].copy_from_slice(&1024u32.to_be_bytes());
    let key_file = KeyFile::read(&cost).unwrap();
    let unlocked = key_file.unlock(Unlock::Passphrase {
        slot_id: slot_id(&slots[1]),
        passphrase: "correct horse battery staple",
    });
    assert_eq!(unlocked.unwrap_err(), Error::CostOutOfLimits);

    assert_eq!(
        KeyFile::read(&[]).unwrap_err(),
        Error::KeyFileUnreadable,
        "an empty file"
    );
    let unknown_slot = KeyFile::read(&bytes).unwrap().unlock(Unlock::Key {
        slot_id: slot_id(&slots[1]),
        wrapping_key: &right,
    });
    assert_eq!(
        unknown_slot.unwrap_err(),
        Error::NoSuchSlot,
        "the passphrase slot's id with a wrapping key"
    );
}

#[test]
fn a_change_writes_the_copy_not_read_first() {
    let (bytes, file_key) = new_key_file();
    let mut bytes = bytes;

    // A change from a key file whose copies are both whole is read from copy A: copy B first.
    let change = add_key_slot(&bytes, &file_key, 2);
    assert_eq!(change.order(), [CopyPosition::B, CopyPosition::A]);
    write(&mut bytes, &change, 1);
    let unlocked = open(&bytes, &file_key);
    assert_eq!(
        (
            unlocked.read_from(),
            unlocked.sequence(),
            unlocked.needs_repair()
        ),
        (CopyPosition::B, 2, true)
    );
    write(&mut bytes, &change, 2);
    let unlocked = open(&bytes, &file_key);
    assert_eq!(
        (
            unlocked.read_from(),
            unlocked.sequence(),
            unlocked.needs_repair()
        ),
        (CopyPosition::A, 2, false)
    );

    // Copy A torn by an earlier stop: copy B is read, and copy A is written first.
    bytes[100] ^= 0xff;
    let unlocked = open(&bytes, &file_key);
    assert_eq!(
        (unlocked.read_from(), unlocked.needs_repair()),
        (CopyPosition::B, true)
    );
    let repair = unlocked.repair().unwrap();
    assert_eq!(repair.order(), [CopyPosition::A, CopyPosition::B]);
    write(&mut bytes, &repair, 2);
    let unlocked = open(&bytes, &file_key);
    assert_eq!(
        (
            unlocked.read_from(),
            unlocked.sequence(),
            unlocked.needs_repair()
        ),
        (CopyPosition::A, 3, false)
    );
}

#[test]
fn a_stop_at_any_byte_of_a_change_leaves_a_whole_copy() {
    let (bytes, file_key) = new_key_file();
    let change = add_key_slot(&bytes, &file_key, 2);
    for step in 0..2 {
        let mut written = bytes.clone();
        if step == 1 {
            write(&mut written, &change, 1);
        }
        let target = usize::try_from(change.order()[step].offset()).unwrap();
        for cut in (0..=COPY_LENGTH).step_by(97).chain([COPY_LENGTH]) {
            let mut torn = written.clone();
            torn[target..target + cut].copy_from_slice(&change.copy()[..cut]);
            let unlocked = open(&torn, &file_key);
            assert!(
                (unlocked.sequence() == 1 && step == 0) || unlocked.sequence() == 2,
                "step {step}, cut {cut}"
            );
        }
    }
}

#[test]
fn removing_slots() {
    let (bytes, file_key) = new_key_file();
    let unlocked = open(&bytes, &file_key);
    let only = unlocked.slots()[0].id();
    assert_eq!(
        open(&bytes, &file_key)
            .remove_slot([0xee; 8], false)
            .unwrap_err(),
        Error::NoSuchSlot
    );
    assert_eq!(
        unlocked.remove_slot(only, false).unwrap_err(),
        Error::LastSlot
    );
    let change = open(&bytes, &file_key).remove_slot(only, true).unwrap();
    let mut bytes = bytes;
    write(&mut bytes, &change, 2);
    let unlocked = open(&bytes, &file_key);
    assert_eq!(unlocked.slots(), &[]);
    let wrapping_key = Key::from_bytes([1; 32]);
    assert_eq!(
        KeyFile::read(&bytes)
            .unwrap()
            .unlock(Unlock::Key {
                slot_id: only,
                wrapping_key: &wrapping_key
            })
            .unwrap_err(),
        Error::NoSuchSlot
    );
}

#[test]
fn the_key_files_limits() {
    let file_key = Key::from_bytes([3; 32]);
    assert_eq!(
        NewKeyFile::new(file_key.clone(), [4; 16], 1000).err(),
        Some(Error::PageSize)
    );
    assert_eq!(
        NewKeyFile::new(file_key.clone(), [4; 16], 131_072).err(),
        Some(Error::PageSize)
    );
    let wrapping_key = Key::from_bytes([1; 32]);
    let key_slot = |identifier| NewSlot::Key {
        identifier,
        wrapping_key: &wrapping_key,
    };

    // 16 slots of the size of a passphrase slot fit; a 17th does not.
    let mut new = NewKeyFile::new(file_key.clone(), [4; 16], 4096).unwrap();
    for i in 0..16 {
        new.add_slot(key_slot(&[7; 25]), randomness(&[i; 8], &[0; 24]))
            .unwrap();
    }
    assert_eq!(
        new.add_slot(key_slot(&[]), randomness(&[99; 8], &[0; 24])),
        Err(Error::SlotLimit)
    );

    // Identifiers of 1,024 bytes: three fit, a fourth passes 4,096 bytes; 1,025 bytes is refused.
    let mut new = NewKeyFile::new(file_key.clone(), [4; 16], 4096).unwrap();
    assert_eq!(
        new.add_slot(key_slot(&[7; 1025]), randomness(&[0; 8], &[0; 24])),
        Err(Error::SlotLimit)
    );
    for i in 0..3 {
        new.add_slot(key_slot(&[7; 1024]), randomness(&[i; 8], &[0; 24]))
            .unwrap();
    }
    assert_eq!(
        new.add_slot(key_slot(&[7; 1024]), randomness(&[3; 8], &[0; 24])),
        Err(Error::SlotLimit)
    );
    assert_eq!(
        new.add_slot(key_slot(&[]), randomness(&[2; 8], &[0; 24])),
        Err(Error::SlotIdTaken)
    );
    // The largest copy is still readable.
    let bytes = new.to_bytes();
    assert_eq!(open(&*bytes, &file_key).slots().len(), 3);

    let mut new = NewKeyFile::new(file_key, [4; 16], 4096).unwrap();
    let weak = PassphraseCost {
        memory_kib: 1024,
        ..PassphraseCost::MINIMUM
    };
    assert_eq!(
        new.add_slot(
            NewSlot::Passphrase {
                passphrase: "x",
                cost: weak
            },
            randomness(&[0; 8], &[0; 24])
        ),
        Err(Error::CostOutOfLimits)
    );
}

#[test]
fn copies_that_are_not_readable() {
    let (bytes, file_key) = new_key_file();
    let cases: [(&str, usize, u8); 6] = [
        ("magic", 0, b'X'),
        ("version 0", 9, 0),
        ("reserved bytes", 14 + 28, 39),
        ("page size", 14 + 24 + 2, 0x11),
        ("slot count", 14 + 61, 17),
        ("a byte after the MAC", COPY_LENGTH - 1, 1),
    ];
    for (note, at, value) in cases {
        let mut changed = bytes.clone();
        changed[at] = value;
        let unlocked = open(&changed, &file_key);
        assert_eq!(unlocked.read_from(), CopyPosition::B, "{note}");
        assert!(unlocked.needs_repair(), "{note}");
        changed[COPY_LENGTH + at] = value;
        assert_eq!(
            KeyFile::read(&changed).unwrap_err(),
            Error::KeyFileUnreadable,
            "{note}"
        );
    }
    // A slot kind this version does not know is kept, but does not unlock.
    let mut unknown = bytes;
    unknown[14 + 62] = 9;
    let key_file = KeyFile::read(&unknown).unwrap();
    assert_eq!(key_file.slots()[0].kind(), SlotKind::Unknown(9));
}

#[test]
fn a_slot_removed_by_an_interrupted_change_does_not_come_back() {
    let file_key = Key::from_bytes([3; 32]);
    let (x, y) = (Key::from_bytes([1; 32]), Key::from_bytes([2; 32]));
    let mut new = NewKeyFile::new(file_key.clone(), [4; 16], 4096).unwrap();
    for (id, wrapping_key) in [(1, &x), (2, &y)] {
        new.add_slot(
            NewSlot::Key {
                identifier: &[],
                wrapping_key,
            },
            randomness(&[id; 8], &[id; 24]),
        )
        .unwrap();
    }
    let mut bytes = new.to_bytes().to_vec();
    let change = open(&bytes, &file_key).remove_slot([1; 8], false).unwrap();
    // A stop after the first write: copy B (sequence 2) has no slot X; copy A still has it.
    write(&mut bytes, &change, 1);
    let key_file = KeyFile::read(&bytes).unwrap();
    let with_x = key_file.unlock(Unlock::Key {
        slot_id: [1; 8],
        wrapping_key: &x,
    });
    assert_eq!(with_x.unwrap_err(), Error::WrongKey);
    let unlocked = key_file
        .unlock(Unlock::Key {
            slot_id: [2; 8],
            wrapping_key: &y,
        })
        .unwrap();
    assert_eq!(
        (
            unlocked.read_from(),
            unlocked.sequence(),
            unlocked.needs_repair()
        ),
        (CopyPosition::B, 2, true)
    );
    write(&mut bytes, &unlocked.repair().unwrap(), 2);
    let repaired = open(&bytes, &file_key);
    assert_eq!(repaired.sequence(), 3);
    assert_eq!(
        repaired
            .slots()
            .iter()
            .map(cairndb_crypto::Slot::id)
            .collect::<Vec<_>>(),
        [[2; 8]]
    );
}

#[test]
fn a_challenge_slot_opens_from_the_other_copy_when_a_file_id_is_changed() {
    let file_key = Key::from_bytes([3; 32]);
    let answer = Key::from_bytes([8; 32]);
    let mut new = NewKeyFile::new(file_key, [4; 16], 4096).unwrap();
    new.add_slot(
        NewSlot::Challenge {
            identifier: b"alias",
            answer: &answer,
        },
        randomness(&[1; 8], &[5; 24]),
    )
    .unwrap();
    let mut bytes = new.to_bytes().to_vec();
    bytes[22] ^= 1; // copy A's file id
    let key_file = KeyFile::read(&bytes).unwrap();
    let challenges = key_file.challenges([1; 8]);
    assert_eq!(challenges.len(), 2);
    let unlock = |challenge| {
        key_file.unlock(Unlock::Challenge {
            slot_id: [1; 8],
            challenge,
            answer: &answer,
        })
    };
    // The caller answers each challenge; the platform's key gives the same answer to both here,
    // but only the copy whose challenge was answered is tried.
    assert_eq!(unlock([0; 32]).unwrap_err(), Error::NoSuchSlot);
    // The first is the changed copy A's: its slot does not open with the answer.
    assert_eq!(unlock(challenges[0]).unwrap_err(), Error::WrongKey);
    let unlocked = unlock(challenges[1]).unwrap();
    assert_eq!(unlocked.read_from(), CopyPosition::B);
}

#[test]
fn a_challenge_answered_before_the_key_file_is_made_opens_its_slot() {
    // The slot id and file id are fixed first, so the challenge can be answered; the slot made
    // then has that id, and the answer opens it.
    let slot_id = [9; 8];
    let file_id = [4; 16];
    let challenge = cairndb_crypto::slot_challenge(&file_id, &slot_id);
    let answer = Key::from_bytes([8; 32]);
    let random = Fixed(RefCell::new([[0; 16].as_slice(), &[5; 24]].concat()));
    let mut new = NewKeyFile::new(Key::from_bytes([3; 32]), file_id, 4096).unwrap();
    let made = new
        .add_slot(
            NewSlot::Challenge {
                identifier: b"passkey",
                answer: &answer,
            },
            SlotRandomness::with_slot_id(slot_id, &random).unwrap(),
        )
        .unwrap();
    assert_eq!(made, slot_id);
    let key_file = KeyFile::read(&new.to_bytes()[..]).unwrap();
    assert_eq!(key_file.challenges(slot_id), vec![challenge]);
    key_file
        .unlock(Unlock::Challenge {
            slot_id,
            challenge,
            answer: &answer,
        })
        .unwrap();
}

#[test]
fn a_slot_that_opens_with_no_whole_copy_is_damage() {
    let (bytes, _) = new_key_file();
    let mut bytes = bytes;
    // The key check value of both copies changed, and so neither MAC matches.
    bytes[14 + 30] ^= 1;
    bytes[COPY_LENGTH + 14 + 30] ^= 1;
    let unlocked = KeyFile::read(&bytes).unwrap().unlock(Unlock::Key {
        slot_id: [1; 8],
        wrapping_key: &Key::from_bytes([1; 32]),
    });
    assert_eq!(unlocked.unwrap_err(), Error::KeyFileDamaged);
}

#[test]
fn two_unequal_whole_copies_of_one_sequence_open_from_copy_a_and_need_repair() {
    // Two changes made from one read and written in turn.
    let (bytes, file_key) = new_key_file();
    let one = add_key_slot(&bytes, &file_key, 2);
    let other = add_key_slot(&bytes, &file_key, 3);
    let mut both = bytes;
    write(&mut both, &one, 2);
    write(&mut both, &other, 1);
    let unlocked = open(&both, &file_key);
    assert_eq!(
        (
            unlocked.read_from(),
            unlocked.sequence(),
            unlocked.needs_repair()
        ),
        (CopyPosition::A, 2, true)
    );
    write(&mut both, &unlocked.repair().unwrap(), 2);
    let repaired = open(&both, &file_key);
    assert_eq!((repaired.sequence(), repaired.needs_repair()), (3, false));
    assert_eq!(repaired.slots()[1].id(), [2; 8]);
}

/// A key file with one key slot (wrapping key `[1; 32]`), and its file key.
fn new_key_file() -> (Vec<u8>, Key) {
    let file_key = Key::from_bytes([3; 32]);
    let mut new = NewKeyFile::new(file_key.clone(), [4; 16], 4096).unwrap();
    new.add_slot(
        NewSlot::Key {
            identifier: b"item",
            wrapping_key: &Key::from_bytes([1; 32]),
        },
        randomness(&[1; 8], &[5; 24]),
    )
    .unwrap();
    (new.to_bytes().to_vec(), file_key)
}

/// The change that adds a key slot with id `[id; 8]`.
fn add_key_slot(bytes: &[u8], file_key: &Key, id: u8) -> KeyFileChange {
    open(bytes, file_key)
        .add_slot(
            NewSlot::Key {
                identifier: &[],
                wrapping_key: &Key::from_bytes([id; 32]),
            },
            randomness(&[id; 8], &[6; 24]),
        )
        .unwrap()
}

/// The first `writes` writes of `change`.
fn write(bytes: &mut [u8], change: &KeyFileChange, writes: usize) {
    for position in &change.order()[..writes] {
        let start = usize::try_from(position.offset()).unwrap();
        bytes[start..start + COPY_LENGTH].copy_from_slice(change.copy());
    }
}

fn open(bytes: &[u8], file_key: &Key) -> UnlockedKeyFile {
    KeyFile::read(bytes)
        .unwrap()
        .unlock(Unlock::FileKey(file_key))
        .unwrap()
}

/// Unlocks `key_file` as a `keyfile-002` case says: with the file key, or with slot 1, 2 or 3 of
/// `keyfile-001`.
fn unlock(key_file: &KeyFile, base: &Value, case: &Value) -> Result<UnlockedKeyFile, Error> {
    if let Some(file_key) = case.get("fileKey") {
        return key_file.unlock(Unlock::FileKey(&key(file_key)));
    }
    let unlock = &case["unlock"];
    let slot = &base["slots"][index(&unlock["slot"]) - 1];
    let slot_id = slot_id(slot);
    if let Some(wrapping_key) = unlock.get("wrappingKey") {
        key_file.unlock(Unlock::Key {
            slot_id,
            wrapping_key: &key(wrapping_key),
        })
    } else if let Some(passphrase) = unlock.get("passphrase") {
        key_file.unlock(Unlock::Passphrase {
            slot_id,
            passphrase: passphrase.as_str().unwrap(),
        })
    } else {
        assert_eq!(unlock["platformHmacKey"], slot["platformHmacKey"]);
        key_file.unlock(Unlock::Challenge {
            slot_id,
            challenge: hex(&slot["challenge"]).try_into().unwrap(),
            answer: &key(&slot["response"]),
        })
    }
}

/// The randomness of a slot with this id and nonce (and a salt of zeros).
fn randomness(slot_id: &[u8], nonce: &[u8]) -> SlotRandomness {
    let random = Fixed(RefCell::new([slot_id, &[0; 16], nonce].concat()));
    SlotRandomness::generate(&random).unwrap()
}

fn slot_id(slot: &Value) -> [u8; 8] {
    hex(&slot["slotId"]).try_into().unwrap()
}

fn key(value: &Value) -> Key {
    Key::from_bytes(hex(value).try_into().unwrap())
}

fn index(value: &Value) -> usize {
    usize::try_from(value.as_u64().unwrap()).unwrap()
}

/// Parses a vector file's text.
fn vector(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// The bytes of a vector's hexadecimal string.
fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
