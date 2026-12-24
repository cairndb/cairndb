//! Snapshot headers over real keys, refused forms, which snapshots count as the device list and
//! the batches held change, and the choice of a frontier.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::{
    ContentForm, Frontier, FrontierHeld, FrontierInputs, HeaderBody, SnapshotHeader,
    choose_frontier, counts, frontier_held, frontier_writes,
};
use crate::batch::Link;
use crate::cbor::Item;
use crate::compression::Compression;
use crate::device_list::{DeviceId, Hash, LastBatch};
use crate::error::Error;
use crate::testing::{A_ID, SYNC_ID, World};

fn body(world: &World, frontier: Frontier) -> HeaderBody {
    HeaderBody {
        sync_id: SYNC_ID,
        snapshot_id: [5; 16],
        previous: None,
        heads: vec![[1; 32], [2; 32]],
        frontier,
        epoch: 1,
        address: [3; 32],
        size: 4_096,
        content: ContentForm {
            compression: Compression::PLAIN,
            size: 4_000,
        },
        signer: world.fingerprint('B'),
    }
}

fn link(hash: Hash, last_write: u64) -> Link {
    Link {
        hash,
        previous: [0; 32],
        first_write: 1,
        last_write,
        quarantined: false,
    }
}

#[test]
fn a_signed_header_reads_back_and_checks_under_its_signer_only() {
    let world = World::new();
    let body = body(&world, Frontier::from([(A_ID, (3, [7; 32]))]));
    let header = SnapshotHeader::sign(body.clone(), world.device('B'), &world.random).unwrap();
    let read = SnapshotHeader::decode(&header.encode()).unwrap();
    assert_eq!(read, header);
    assert_eq!(read.body(), &body);
    assert_eq!(read.verify(world.device('B').public_keys()), Ok(()));
    assert_eq!(
        read.verify(world.device('A').public_keys()),
        Err(Error::BadSignature)
    );
}

#[test]
fn headers_out_of_form_are_refused() {
    let world = World::new();
    let header = SnapshotHeader::with_signature(body(&world, Frontier::new()), vec![0; 8]);
    let Item::Array(items) = Item::decode(&header.encode()).unwrap() else {
        panic!("an array")
    };
    let Item::Bytes(body_bytes) = &items[1] else {
        panic!("the body")
    };
    let Item::Array(fields) = Item::decode(body_bytes).unwrap() else {
        panic!("the body's fields")
    };
    let with_field = |at: usize, item: Item| {
        let mut fields = fields.clone();
        fields[at] = item;
        let mut items = items.clone();
        items[1] = Item::Bytes(Item::Array(fields).encode());
        Item::Array(items).encode()
    };
    let refusals = [
        (
            "a frontier number of 0",
            with_field(
                4,
                Item::Map(vec![(
                    Item::Bytes(A_ID.to_vec()),
                    Item::Array(vec![Item::Unsigned(0), Item::Bytes(vec![7; 32])]),
                )]),
            ),
            Error::Malformed,
        ),
        (
            "heads not sorted",
            with_field(
                3,
                Item::Array(vec![Item::Bytes(vec![2; 32]), Item::Bytes(vec![1; 32])]),
            ),
            Error::Malformed,
        ),
        (
            "an epoch above 32 bits",
            with_field(5, Item::Unsigned(1 << 32)),
            Error::Malformed,
        ),
        (
            "a 15-byte snapshot id",
            with_field(1, Item::Bytes(vec![5; 15])),
            Error::Malformed,
        ),
        (
            "suite 2",
            {
                let mut items = items.clone();
                items[0] = Item::Unsigned(2);
                Item::Array(items).encode()
            },
            Error::UnsupportedSuite,
        ),
        (
            "bytes after it",
            [header.encode(), vec![0]].concat(),
            Error::Malformed,
        ),
        (
            "eight fields",
            {
                let mut items = items.clone();
                items[1] = Item::Bytes(Item::Array(fields[..8].to_vec()).encode());
                Item::Array(items).encode()
            },
            Error::Malformed,
        ),
    ];
    for (why, bytes, error) in refusals {
        assert_eq!(SnapshotHeader::decode(&bytes), Err(error), "{why}");
    }
}

/// A snapshot counts while its signer is current and every batch its frontier names is held
/// with the hash named; it stops counting when its signer is removed (8.4,
/// `devicelist-018`).
#[test]
fn a_snapshot_counts_while_its_signer_is_current_and_its_batches_are_held() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let add_c = world.add('A', 'C', 3, &add_b);
    let remove_b = world.remove(
        'A',
        'B',
        LastBatch {
            number: 0,
            hash: None,
        },
        2,
        4,
        &add_c,
    );
    let frontier = Frontier::from([(A_ID, (2, [7; 32]))]);
    let signer = world.fingerprint('B');
    let mut held: BTreeMap<(DeviceId, u64), Link> = BTreeMap::new();

    let list = world.list(&[&create, &add_b, &add_c]);
    assert!(!counts(&signer, &frontier, list.state(), &held), "not held");
    assert_eq!(frontier_held(&frontier, &held), FrontierHeld::Missing);
    held.insert((A_ID, 2), link([8; 32], 9));
    assert_eq!(frontier_held(&frontier, &held), FrontierHeld::Differs);
    assert!(
        !counts(&signer, &frontier, list.state(), &held),
        "another hash"
    );
    held.insert((A_ID, 2), link([7; 32], 9));
    assert!(counts(&signer, &frontier, list.state(), &held));
    assert_eq!(
        frontier_writes(&frontier, &held),
        Some(BTreeMap::from([(A_ID, 9)]))
    );

    let removed = world.list(&[&create, &add_b, &add_c, &remove_b]);
    assert!(
        !counts(&signer, &frontier, removed.state(), &held),
        "B removed"
    );

    let b_id = world.id('B');
    // A cut-off below the frontier: B's batch 3, of which the removal names none.
    let signer = world.fingerprint('A');
    let above = Frontier::from([(A_ID, (2, [7; 32])), (b_id, (3, [6; 32]))]);
    held.insert((b_id, 3), link([6; 32], 4));
    assert!(counts(&signer, &above, list.state(), &held));
    assert!(!counts(&signer, &above, removed.state(), &held));
}

#[test]
fn a_frontier_reaches_each_latest_settled_report_and_stays_stable() {
    let (a, b): (DeviceId, DeviceId) = ([0xa1; 16], [0xb1; 16]);
    let stable = BTreeMap::from([(a, 10), (b, 6)]);
    let own_ids = BTreeMap::from([([1; 32], vec![a]), ([2; 32], vec![b])]);
    let settled = BTreeMap::from([
        ([1; 32], BTreeMap::from([(a, 8), (b, 6)])),
        ([2; 32], BTreeMap::from([(a, 10), (b, 5)])),
    ]);
    let none = BTreeMap::new();
    let ceiling = BTreeMap::from([(a, 50), (b, 50)]);
    let inputs = FrontierInputs {
        stable: &stable,
        own_ids: &own_ids,
        latest_settled: &settled,
        floor: &none,
        ceiling: &ceiling,
    };
    let every_hash = |id: DeviceId, _low: u64, high: u64| Some((high, [id[0]; 32]));
    assert_eq!(
        choose_frontier(&inputs, every_hash),
        Some(BTreeMap::from([
            (a, (10, [0xa1; 32])),
            (b, (6, [0xb1; 32]))
        ])),
        "the highest stable batches"
    );
    // Only lower hashes known: the highest known at or above what settled reports reach.
    let up_to_8 = |id: DeviceId, low: u64, high: u64| {
        let top = high.min(8);
        (top >= low).then_some((top, [id[0]; 32]))
    };
    assert_eq!(
        choose_frontier(&inputs, up_to_8),
        Some(BTreeMap::from([(a, (8, [0xa1; 32])), (b, (6, [0xb1; 32]))]))
    );
    let up_to_7 = |id: DeviceId, low: u64, high: u64| {
        let top = high.min(7);
        (top >= low).then_some((top, [id[0]; 32]))
    };
    assert_eq!(choose_frontier(&inputs, up_to_7), None, "a1 must reach 8");

    // B's latest settled report holds more of b1 than is stable: no frontier yet.
    let ahead = BTreeMap::from([
        ([1; 32], BTreeMap::from([(a, 8)])),
        ([2; 32], BTreeMap::from([(b, 7)])),
    ]);
    let inputs_ahead = FrontierInputs {
        latest_settled: &ahead,
        ..inputs
    };
    assert_eq!(choose_frontier(&inputs_ahead, every_hash), None);
    // A current device with no settled report: none.
    let one = BTreeMap::from([([1; 32], BTreeMap::from([(a, 8)]))]);
    let inputs_one = FrontierInputs {
        latest_settled: &one,
        ..inputs
    };
    assert_eq!(choose_frontier(&inputs_one, every_hash), None);
    // The relay holds less, or the current snapshot is higher: the ceiling and floor hold.
    let low_ceiling = BTreeMap::from([(a, 9), (b, 6)]);
    let inputs_low = FrontierInputs {
        ceiling: &low_ceiling,
        ..inputs
    };
    assert_eq!(
        choose_frontier(&inputs_low, every_hash).map(|f| f[&a].0),
        Some(9)
    );
    let high_floor = BTreeMap::from([(b, 7)]);
    let inputs_floor = FrontierInputs {
        floor: &high_floor,
        ..inputs
    };
    assert_eq!(choose_frontier(&inputs_floor, every_hash), None);
}
