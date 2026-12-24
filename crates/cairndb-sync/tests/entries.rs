//! The vector `entry-001` (`spec/vectors/sync`, kind `entries`): each kind's body, its
//! deterministic CBOR, the signed message, the hash and the whole entry; and B's device id
//! derived from its fingerprint. Then the forms a reader refuses, and the vector `entry-002`
//! (kind `invalidEntries`): entries a device refuses on receipt before it needs any key.

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use std::collections::BTreeMap;

use cairndb_sync::Error;
use cairndb_sync::device_list::{
    Body, DeviceList, Entry, EpochStart, KeyBytes, Kind, LastBatch, device_id,
};
use serde_json::Value;

fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn fixed<const N: usize>(value: &Value) -> [u8; N] {
    hex(value).try_into().unwrap()
}

fn keys(value: &Value) -> KeyBytes {
    KeyBytes {
        ed25519: fixed(&value[0]),
        mldsa65: Box::new(fixed(&value[1])),
        xwing: Box::new(fixed(&value[2])),
    }
}

fn cutoffs(value: &Value) -> BTreeMap<[u8; 16], LastBatch> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, cutoff)| {
            let id = fixed(&Value::from(id.as_str()));
            let batch = LastBatch {
                number: cutoff[0].as_u64().unwrap(),
                hash: (!cutoff[1].is_null()).then(|| fixed(&cutoff[1])),
            };
            (id, batch)
        })
        .collect()
}

fn epoch(epoch: &Value, key_check: &Value, grant: &Value) -> EpochStart {
    EpochStart {
        epoch: u32::try_from(epoch.as_u64().unwrap()).unwrap(),
        key_check: fixed(key_check),
        identity_grant: hex(grant),
    }
}

/// The body a case's `body` array describes.
fn body(fields: &[Value]) -> Body {
    let kind = match fields[4].as_u64().unwrap() {
        1 => Kind::Create {
            suite: u16::try_from(fields[5].as_u64().unwrap()).unwrap(),
            identity_keys: keys(&fields[6]),
            device_keys: keys(&fields[7]),
            device_ids: fields[8].as_array().unwrap().iter().map(fixed).collect(),
            key_check: fixed(&fields[9]),
            identity_grant: hex(&fields[10]),
        },
        2 => Kind::AddDevice {
            device_keys: keys(&fields[5]),
        },
        4 => Kind::RemoveDevice {
            device: fixed(&fields[5]),
            cutoffs: cutoffs(&fields[6]),
            epoch: (!fields[7].is_null()).then(|| epoch(&fields[7], &fields[8], &fields[9])),
        },
        5 => Kind::Rotate(epoch(&fields[5], &fields[6], &fields[7])),
        6 => Kind::Reset {
            keep: fields[5].as_array().unwrap().iter().map(fixed).collect(),
            cutoffs: cutoffs(&fields[6]),
            epoch: epoch(&fields[7], &fields[8], &fields[9]),
        },
        kind => panic!("kind {kind}"),
    };
    Body {
        sync_id: fixed(&fields[0]),
        number: fields[1].as_u64().unwrap(),
        parents: fields[2].as_array().unwrap().iter().map(fixed).collect(),
        signer: fixed(&fields[3]),
        kind,
    }
}

fn vector() -> Value {
    serde_json::from_str(include_str!("../../../spec/vectors/sync/entry-001.json")).unwrap()
}

#[test]
fn entry_001() {
    let vector = vector();
    for case in vector["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let body = body(case["body"].as_array().unwrap());
        assert_eq!(body.encode(), hex(&case["bodyCbor"]), "{name}: body");

        let bytes = hex(&case["entry"]);
        let entry = Entry::decode(&bytes).unwrap();
        assert_eq!(entry.body(), &body, "{name}: decoded body");
        assert_eq!(
            entry.body_bytes(),
            hex(&case["bodyCbor"]),
            "{name}: body bytes"
        );
        assert_eq!(entry.suite(), 1);
        assert_eq!(
            entry.signed_message(),
            hex(&case["signedMessage"]),
            "{name}"
        );
        assert_eq!(entry.hash().to_vec(), hex(&case["hash"]), "{name}: hash");
        assert_eq!(entry.encode(), bytes, "{name}: entry");
    }

    // B's device id, from its fingerprint (the fourth item of its key set).
    let b = &vector["keys"]["B"];
    assert_eq!(keys(b).fingerprint().to_vec(), hex(&b[3]));
    let id = device_id(&fixed(&vector["syncId"]), &fixed(&b[3]));
    assert_eq!(id.to_vec(), hex(&vector["deviceIdB"]));
}

/// The rotate case's entry with its body's items changed by `change`.
fn rotate_with(change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let vector = vector();
    let case = &vector["cases"][2];
    assert_eq!(case["name"], "rotate");
    let mut body = hex(&case["bodyCbor"]);
    change(&mut body);
    entry_of(1, &body)
}

/// `[suite, body, 3,373 zero bytes]` in deterministic CBOR.
fn entry_of(suite: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![0x83, suite];
    push_bytes(&mut out, body);
    push_bytes(&mut out, &[0; 3373]);
    out
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let length = u16::try_from(bytes.len()).unwrap();
    if let Ok(length) = u8::try_from(length) {
        if length < 24 {
            out.push(0x40 | length);
        } else {
            out.extend([0x58, length]);
        }
    } else {
        out.push(0x59);
        out.extend(length.to_be_bytes());
    }
    out.extend(bytes);
}

#[test]
fn other_forms_are_refused() {
    // The rotate body is `88 50 <sync id> 03 81 58 20 <parent> 58 20 <signer> 05 02 …`: the
    // kind is at byte 88, the epoch at 89.
    let kind_at = 1 + 17 + 1 + 1 + 34 + 34;
    let unchanged = rotate_with(|_| {});
    Entry::decode(&unchanged).unwrap();

    let refusals: Vec<(Vec<u8>, Error, &str)> = vec![
        (
            rotate_with(|b| b[kind_at] = 3),
            Error::UnsupportedVersion,
            "kind 3",
        ),
        (
            rotate_with(|b| b[kind_at] = 7),
            Error::UnsupportedVersion,
            "kind 7",
        ),
        (
            rotate_with(|b| b[kind_at] = 0x18),
            Error::Malformed,
            "a kind not in its shortest form",
        ),
        (
            rotate_with(|b| b[0] = 0x87),
            Error::Malformed,
            "a field too few",
        ),
        (
            rotate_with(|b| b[kind_at] = 2),
            Error::Malformed,
            "rotate's fields under addDevice",
        ),
        (
            rotate_with(|b| b[1] = 0x4f),
            Error::Malformed,
            "a 15-byte sync id",
        ),
        (
            rotate_with(|b| {
                b.splice(kind_at + 1..=kind_at + 1, [0x1b, 0, 0, 0, 1, 0, 0, 0, 0]);
            }),
            Error::InvalidEntry,
            "an epoch beyond 32 bits",
        ),
        (
            rotate_with(|b| b.push(0)),
            Error::Malformed,
            "a byte after the body",
        ),
        (
            vec![0x83, 0x01, 0x40, 0x40],
            Error::Malformed,
            "an empty body",
        ),
        (vec![0x82, 0x01, 0x40], Error::Malformed, "two items"),
    ];
    for (bytes, error, why) in refusals {
        assert_eq!(Entry::decode(&bytes), Err(error), "{why}");
    }

    let too_long = vec![0; cairndb_sync::device_list::MAX_ENTRY_BYTES + 1];
    assert_eq!(
        Entry::decode(&too_long),
        Err(Error::TooLarge),
        "over 64 KiB"
    );

    let vector = vector();
    let body = hex(&vector["cases"][2]["bodyCbor"]);
    assert_eq!(
        Entry::decode(&entry_of(2, &body)),
        Err(Error::UnsupportedSuite),
        "suite 2"
    );
}

#[test]
fn removal_fields_go_together() {
    let vector = vector();
    let leaving = body(vector["cases"][4]["body"].as_array().unwrap());
    let encoded = leaving.encode();
    // `… f6 f6 f6`: epoch, key check and grant all null. Give only the epoch.
    assert_eq!(&encoded[encoded.len() - 3..], [0xf6, 0xf6, 0xf6]);
    let mut partial = encoded.clone();
    let at = partial.len() - 3;
    partial[at] = 0x03;
    assert_eq!(
        Entry::decode(&entry_of(1, &partial)),
        Err(Error::InvalidEntry)
    );

    // A cut-off `[0, hash]` names no batch with a hash.
    let mut cutoffs = BTreeMap::new();
    cutoffs.insert(
        [1; 16],
        LastBatch {
            number: 0,
            hash: Some([2; 32]),
        },
    );
    let mut wrong = leaving.clone();
    if let Kind::RemoveDevice { cutoffs: c, .. } = &mut wrong.kind {
        *c = cutoffs;
    }
    assert_eq!(
        Entry::decode(&entry_of(1, &wrong.encode())),
        Err(Error::InvalidEntry)
    );
}

#[test]
fn entry_002() {
    let vector: Value =
        serde_json::from_str(include_str!("../../../spec/vectors/sync/entry-002.json")).unwrap();
    assert_eq!(vector["id"], "entry-002");
    let sync_id = fixed(&vector["syncId"]);
    let identity = fixed(&vector["identity"]);
    for case in vector["cases"].as_array().unwrap() {
        let mut list = DeviceList::new(sync_id, identity);
        let refused = list.receive(&hex(&case["entry"])).map(|_| ()).unwrap_err();
        assert_eq!(refused.name(), case["error"], "{}", case["name"]);
        assert!(list.missing_parents().is_empty(), "{}", case["name"]);
    }
}

/// A random source that counts.
struct Counter(std::cell::Cell<u64>);

impl cairndb_crypto::RandomSource for Counter {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        for chunk in bytes.chunks_mut(8) {
            self.0.set(self.0.get() + 1);
            chunk.copy_from_slice(&self.0.get().to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

/// The first device of a database that started over has many device ids, and a removal or a reset
/// names a cut-off for each: at the most a `create` takes, the largest such entry still fits.
#[test]
fn a_first_device_with_the_most_ids_can_be_removed() {
    use cairndb_crypto::{GRANT_LENGTH, PrivateKeys, Seeds};
    use cairndb_sync::device_list::{MAX_ENTRY_BYTES, MAX_FIRST_DEVICE_IDS};

    let random = Counter(1.into());
    let keys = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
    let length = |ids: usize, reset: bool| {
        let cutoffs = (0..ids).map(|n| {
            let mut id = [7; 16];
            id[..8].copy_from_slice(&(n as u64).to_be_bytes());
            let batch = LastBatch {
                number: 1 << 40,
                hash: Some([9; 32]),
            };
            (id, batch)
        });
        let cutoffs = cutoffs.collect();
        let epoch = EpochStart {
            epoch: u32::MAX,
            key_check: [1; 32],
            identity_grant: vec![2; GRANT_LENGTH],
        };
        let kind = if reset {
            Kind::Reset {
                keep: vec![[3; 32]],
                cutoffs,
                epoch,
            }
        } else {
            Kind::RemoveDevice {
                device: [3; 32],
                cutoffs,
                epoch: Some(epoch),
            }
        };
        let mut parents: Vec<[u8; 32]> = (0..=255).map(|n| [n; 32]).collect();
        parents.sort_unstable();
        let body = Body {
            sync_id: [4; 16],
            number: 1 << 40,
            parents,
            signer: keys.public_keys().fingerprint(),
            kind,
        };
        let bytes = Entry::sign(body, &keys, &random).unwrap().encode();
        assert_eq!(
            Entry::decode(&bytes).is_ok(),
            bytes.len() <= MAX_ENTRY_BYTES
        );
        bytes.len()
    };
    for reset in [false, true] {
        // With room for the ids of other devices that a reset drops too.
        assert!(length(MAX_FIRST_DEVICE_IDS + 200, reset) <= MAX_ENTRY_BYTES);
        assert!(length(1000, reset) > MAX_ENTRY_BYTES);
    }
}
