//! Reports over a real device list, keys and signatures: sealed, taken in, and refused as
//! `spec/sync.md` section 8.1 says; stability from the device list's state.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{PrivateKeys, seal};

use super::{
    Content, MAX_REPORT_BYTES, REPORT_HEADER_LENGTH, Report, devices_of, is_usable, stability,
};
use crate::batch::{Received, Waiting};
use crate::cbor::Item;
use crate::device_list::{DeviceList, LastBatch};
use crate::error::Error;
use crate::keys::EpochKeys;
use crate::padded::pad;
use crate::testing::{A_ID, SYNC_ID, World};

fn content(world: &World, device: char, list: &DeviceList) -> Content {
    Content {
        fingerprint: world.fingerprint(device),
        sequence: 1_800_000_000_000,
        time: 1_800_000_000_000,
        held: [(A_ID, (3, [3; 32]))].into(),
        heads: list.state().heads().iter().copied().collect(),
        schema: 2,
        quarantined: 0,
        refused: vec![[4; 16], [5; 16]],
        missing: vec![(2, [6; 32])],
        leaving: true,
    }
}

fn sealed(world: &World, report: &Report) -> Vec<u8> {
    let keys = World::keys(&[1]);
    report
        .seal(
            &keys.report_key(&World::epoch_key(1), 1),
            4096,
            &world.random,
        )
        .unwrap()
}

fn sign(world: &World, content: Content, keys: &PrivateKeys) -> Report {
    Report::sign(SYNC_ID, 1, content, keys, &world.random).unwrap()
}

/// A report sealed with `header` and `inner`, whatever they hold.
fn sealed_as(world: &World, header: &[u8], inner: &[u8]) -> Vec<u8> {
    let keys = World::keys(&[1]);
    let sealed = seal(
        &keys.report_key(&World::epoch_key(1), 1),
        header,
        &pad(inner, 4096),
        &world.random,
    )
    .unwrap();
    [header, &sealed].concat()
}

fn inner(content: &[u8], signature: &[u8]) -> Vec<u8> {
    Item::Array(vec![
        Item::Bytes(content.to_vec()),
        Item::Bytes(signature.to_vec()),
    ])
    .encode()
}

#[test]
fn a_report_is_sealed_and_taken_in() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let report = sign(&world, content(&world, 'A', &list), world.device('A'));
    let object = sealed(&world, &report);
    assert_eq!(object.len(), REPORT_HEADER_LENGTH + 4096 + 72);
    let Ok(Received::Ready(read)) = Report::take_in(&object, &World::keys(&[1]), &list) else {
        panic!("not taken in");
    };
    assert_eq!(read, report);
    assert!(is_usable(read.content(), &list));
    assert!(!is_usable(
        &Content {
            heads: vec![[1; 32]],
            ..read.content().clone()
        },
        &list
    ));
}

#[test]
fn reports_are_refused_as_8_1_says() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let list = world.list(&[&create, &add_b]);
    let keys = World::keys(&[1]);
    let take = |object: &[u8]| Report::take_in(object, &keys, &list);
    let report = sign(&world, content(&world, 'A', &list), world.device('A'));
    let object = sealed(&world, &report);

    let mut kind = object.clone();
    kind[0] = 1;
    assert_eq!(take(&kind), Err(Error::Tampered));
    let mut suite = object.clone();
    suite[2] = 2;
    assert_eq!(take(&suite), Err(Error::UnsupportedSuite));
    let mut large = object.clone();
    large.resize(MAX_REPORT_BYTES + 1, 0);
    assert_eq!(take(&large), Err(Error::TooLarge));
    let mut sync_id = object.clone();
    sync_id[3] ^= 1;
    assert_eq!(take(&sync_id), Err(Error::Tampered));
    let mut changed = object.clone();
    changed[100] ^= 1;
    assert_eq!(take(&changed), Err(Error::Tampered));
    assert_eq!(
        Report::take_in(&object, &EpochKeys::new(SYNC_ID), &list),
        Ok(Received::Waiting(Waiting::Key { epoch: 1 }))
    );

    // A header whose sequence is not the content's, sealed under the right key.
    let mut header = report.header();
    header.sequence += 1;
    let other_header = sealed_as(
        &world,
        &header.to_bytes(),
        &inner(&report.content().encode(), report.signature()),
    );
    assert_eq!(take(&other_header), Err(Error::Tampered));
    // Content not in its form.
    let bad_content = Item::Array(vec![]).encode();
    assert_eq!(
        take(&sealed_as(
            &world,
            &report.header().to_bytes(),
            &inner(&bad_content, &[])
        )),
        Err(Error::Malformed)
    );
    // Padding that is not zeros.
    let mut plaintext = report.plaintext(4096);
    *plaintext.last_mut().unwrap() = 1;
    let sealed_padding = seal(
        &keys.report_key(&World::epoch_key(1), 1),
        &report.header().to_bytes(),
        &plaintext,
        &world.random,
    )
    .unwrap();
    assert_eq!(
        take(&[&report.header().to_bytes()[..], &sealed_padding].concat()),
        Err(Error::Tampered)
    );

    // Signed by B in A's name.
    let forged = sign(&world, content(&world, 'A', &list), world.device('B'));
    assert_eq!(take(&sealed(&world, &forged)), Err(Error::BadSignature));
    // By C, whom no entry adds, and by B once removed.
    let by_c = sign(&world, content(&world, 'C', &list), world.device('C'));
    assert_eq!(take(&sealed(&world, &by_c)), Err(Error::DeviceRemoved));
    let by_b = sign(&world, content(&world, 'B', &list), world.device('B'));
    assert!(matches!(
        take(&sealed(&world, &by_b)),
        Ok(Received::Ready(_))
    ));
    let remove_b = world.remove(
        'A',
        'B',
        LastBatch {
            number: 0,
            hash: None,
        },
        2,
        3,
        &add_b,
    );
    let without_b = world.list(&[&create, &add_b, &remove_b]);
    assert_eq!(
        Report::take_in(&sealed(&world, &by_b), &keys, &without_b),
        Err(Error::DeviceRemoved)
    );
}

#[test]
fn contents_not_in_their_form_are_refused() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let good = content(&world, 'A', &list);
    let refused = |content: &Content| {
        let mut bytes = Item::decode(&good.encode()).unwrap();
        let Item::Array(items) = &mut bytes else {
            unreachable!()
        };
        let Item::Array(new) = Item::decode(&raw(content)).unwrap() else {
            unreachable!()
        };
        *items = new;
        Content::decode(&bytes.encode())
    };
    let unsorted = Content {
        refused: vec![[5; 16], [4; 16]],
        ..good.clone()
    };
    assert_eq!(refused(&unsorted), Err(Error::Malformed));
    let repeated = Content {
        heads: vec![[1; 32], [1; 32]],
        ..good.clone()
    };
    assert_eq!(refused(&repeated), Err(Error::Malformed));
    assert_eq!(Content::decode(&good.encode()), Ok(good.clone()));

    // An epoch of 2^32 among `missing`.
    let Item::Array(mut items) = Item::decode(&good.encode()).unwrap() else {
        unreachable!()
    };
    items[8] = Item::Array(vec![Item::Array(vec![
        Item::Unsigned(1 << 32),
        Item::Bytes(vec![6; 32]),
    ])]);
    assert_eq!(
        Content::decode(&Item::Array(items.clone()).encode()),
        Err(Error::Malformed)
    );
    items.pop();
    assert_eq!(
        Content::decode(&Item::Array(items).encode()),
        Err(Error::Malformed),
        "eight fields"
    );
}

/// A content's CBOR, its lists written as given, sorted or not.
fn raw(content: &Content) -> Vec<u8> {
    let bytes = |b: &[u8]| Item::Bytes(b.to_vec());
    Item::Array(vec![
        bytes(&content.fingerprint),
        Item::Unsigned(content.sequence),
        Item::Unsigned(content.time),
        Item::Map(
            content
                .held
                .iter()
                .map(|(id, (n, hash))| {
                    (
                        bytes(id),
                        Item::Array(vec![Item::Unsigned(*n), bytes(hash)]),
                    )
                })
                .collect(),
        ),
        Item::Array(content.heads.iter().map(|h| bytes(h)).collect()),
        Item::Unsigned(content.schema),
        Item::Unsigned(content.quarantined),
        Item::Array(content.refused.iter().map(|id| bytes(id)).collect()),
        Item::Array(
            content
                .missing
                .iter()
                .map(|(e, c)| Item::Array(vec![Item::Unsigned(u64::from(*e)), bytes(c)]))
                .collect(),
        ),
    ])
    .encode()
}

#[test]
fn stability_reads_the_device_lists_state() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let remove_b = world.remove(
        'A',
        'B',
        LastBatch {
            number: 2,
            hash: Some([2; 32]),
        },
        2,
        3,
        &add_b,
    );
    let list = world.list(&[&create, &add_b, &remove_b]);
    let (own_ids, cutoffs) = devices_of(list.state());
    assert_eq!(
        own_ids,
        BTreeMap::from([(world.fingerprint('A'), vec![A_ID])])
    );
    assert_eq!(cutoffs, BTreeMap::from([(world.id('B'), 2)]));

    // A holds its own batch 4 but only batch 1 of B's: nothing is stable until it holds B's up
    // to the cut-off.
    let a = world.fingerprint('A');
    let report = |a_held, b_held| BTreeMap::from([(A_ID, a_held), (world.id('B'), b_held)]);
    let short = stability(
        &own_ids,
        &cutoffs,
        &BTreeMap::from([(a, vec![report(4, 1)])]),
    );
    assert_eq!(short.settled[&a], [true]);
    assert_eq!(short.stable[&A_ID], 0);
    let held = stability(
        &own_ids,
        &cutoffs,
        &BTreeMap::from([(a, vec![report(4, 2)])]),
    );
    assert_eq!(held.stable[&A_ID], 4);
    assert_eq!(held.held_by_all[&world.id('B')], 2);

    // A current device with no report keeps everything unstable; so does a list with no
    // current device.
    let none = stability(&own_ids, &cutoffs, &BTreeMap::new());
    assert_eq!(none.stable[&A_ID], 0);
    let no_devices = stability(
        &BTreeMap::<[u8; 32], Vec<[u8; 16]>>::new(),
        &BTreeMap::new(),
        &BTreeMap::from([(a, vec![report(4, 2)])]),
    );
    assert!(no_devices.stable.values().all(|&n| n == 0));
}
