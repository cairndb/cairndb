//! Batches over a real device list, keys and signatures: taken in in any order, each check of
//! `spec/encryption.md` section 9.4 refusing what it should, and batches that wait.

use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
use wasm_bindgen_test::wasm_bindgen_test as test;

use cairndb_crypto::{Key, PrivateKeys, PublicKeys};

use super::transaction::tests::transaction;
use super::{
    Batch, Content, Devices, Header, Link, MAX_SEALED_BATCH_BYTES, OwnChain, Packing, Received,
    Taken, Waiting, is_quarantined, take_in,
};
use crate::compression::Compression;
use crate::device_list::{Cutoff, DeviceId, Hash, LastBatch};
use crate::error::{Error, SendError};
use crate::keys::EpochKeys;
use crate::testing::{A_ID, SYNC_ID, World};

/// The default options.
const PACKING: Packing = Packing {
    compress: true,
    padding_minimum: 4096,
};

fn pack(transactions: Vec<Vec<u8>>) -> Content {
    Content::pack(transactions, PACKING)
}

type Held = BTreeMap<(DeviceId, u64), Link>;

/// Batches `1..=count` of `device_id`, signed by `keys`, each of `writes` transactions of one
/// write, numbered on from write 1.
fn chain(
    world: &World,
    keys: &PrivateKeys,
    device_id: DeviceId,
    count: u64,
    writes: u64,
) -> Vec<Batch> {
    let mut own = OwnChain::new(device_id);
    (1..=count)
        .map(|number| {
            let first = (number - 1) * writes + 1;
            let transactions = (first..first + writes)
                .map(|write| transaction(device_id, write, 1))
                .collect();
            let (batch, next) = own
                .sign_next(SYNC_ID, transactions, PACKING, keys, &world.random)
                .unwrap();
            assert_eq!((batch.number(), next.number), (number, number));
            own = next;
            batch
        })
        .collect()
}

fn seal(world: &World, batch: &Batch, epoch: u32) -> Vec<u8> {
    let keys = World::keys(&[epoch]);
    batch
        .seal(
            epoch,
            &keys.batch_key(&World::epoch_key(epoch), epoch),
            4096,
            &world.random,
        )
        .unwrap()
}

fn taken(result: Result<Received<Taken>, Error>) -> Taken {
    match result {
        Ok(Received::Ready(taken)) => taken,
        other => panic!("not taken: {other:?}"),
    }
}

fn keep(held: &mut Held, taken: &Taken) {
    held.insert((taken.header.device_id, taken.header.number), taken.link);
}

#[test]
fn a_chain_is_taken_in_in_any_order() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let keys = World::keys(&[1]);
    let batches = chain(&world, world.device('A'), A_ID, 3, 2);
    let objects: Vec<Vec<u8>> = batches.iter().map(|batch| seal(&world, batch, 1)).collect();

    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut held = Held::new();
        for at in order {
            let taken = taken(take_in(&objects[at], &keys, &list, &held));
            assert_eq!(taken.batch, batches[at]);
            assert!(!taken.quarantined);
            let first = 2 * u64::try_from(at).unwrap() + 1;
            assert_eq!(
                (taken.link.first_write, taken.link.last_write),
                (first, first + 1)
            );
            assert_eq!(taken.link.hash, batches[at].hash());
            keep(&mut held, &taken);
        }
    }
}

#[test]
fn new_batches_are_sealed_under_the_current_epoch() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let keys = World::keys(&[1]);
    let (epoch, key) = keys.current(&list).unwrap();
    assert_eq!(epoch, 1);
    assert_eq!(key.as_bytes(), World::epoch_key(1).as_bytes());
    // A key of epoch 1 that is not the one the create names is not the current key.
    let mut other = EpochKeys::new(SYNC_ID);
    other.insert(1, Key::from_bytes([7; 32]));
    assert!(other.current(&list).is_none());
    assert!(EpochKeys::new(SYNC_ID).current(&list).is_none());
}

#[test]
fn an_epoch_with_two_keys_opens_with_either() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let mut keys = World::keys(&[1]);
    keys.insert(1, Key::from_bytes([7; 32]));
    keys.insert(1, Key::from_bytes([7; 32]));
    assert_eq!(keys.of_epoch(1).count(), 2, "a key held twice is kept once");
    let batch = &chain(&world, world.device('A'), A_ID, 1, 1)[0];
    let object = batch
        .seal(
            1,
            &keys.batch_key(&Key::from_bytes([7; 32]), 1),
            4096,
            &world.random,
        )
        .unwrap();
    taken(take_in(&object, &keys, &list, &Held::new()));
}

#[test]
fn batches_wait_for_their_epochs_key_and_their_devices_entry() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let batch = &chain(&world, world.device('B'), world.id('B'), 1, 1)[0];
    let object = seal(&world, batch, 1);

    let without_b = world.list(&[&create]);
    assert_eq!(
        take_in(&object, &EpochKeys::new(SYNC_ID), &without_b, &Held::new()),
        Ok(Received::Waiting(Waiting::Key { epoch: 1 }))
    );
    let keys = World::keys(&[1]);
    assert_eq!(
        take_in(&object, &keys, &without_b, &Held::new()),
        Ok(Received::Waiting(Waiting::Device {
            device_id: world.id('B')
        }))
    );
    let with_b = world.list(&[&create, &add_b]);
    taken(take_in(&object, &keys, &with_b, &Held::new()));
}

#[test]
fn the_header_and_the_seal_are_checked_first() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let keys = World::keys(&[1]);
    let object = seal(&world, &chain(&world, world.device('A'), A_ID, 1, 1)[0], 1);
    let refused = |object: &[u8]| take_in(object, &keys, &list, &Held::new()).unwrap_err();

    assert_eq!(refused(&[]), Error::Tampered);
    assert_eq!(refused(&[1]), Error::Tampered);
    assert_eq!(
        refused(&object[..40]),
        Error::Tampered,
        "a header cut short"
    );
    let mut kind = object.clone();
    kind[0] = 4;
    assert_eq!(refused(&kind), Error::Tampered, "a report's kind byte");
    let mut suite = object.clone();
    suite[2] = 2;
    assert_eq!(refused(&suite), Error::UnsupportedSuite);
    let mut large = object.clone();
    large.resize(MAX_SEALED_BATCH_BYTES + 1, 0);
    assert_eq!(refused(&large), Error::TooLarge);
    let mut sync_id = object.clone();
    sync_id[3] ^= 1;
    assert_eq!(refused(&sync_id), Error::Tampered, "another database's");
    // The device id, the number, the nonce, the commitment, the ciphertext, the tag.
    for at in [19, 35, 47, 80, 200, object.len() - 1] {
        let mut changed = object.clone();
        changed[at] ^= 1;
        assert_eq!(refused(&changed), Error::Tampered, "byte {at} changed");
    }
    assert_eq!(
        refused(&object[..object.len() - 1]),
        Error::Tampered,
        "cut short"
    );

    // Sealed under epoch 1's key but naming epoch 2: with epoch 2's key, the commitment does
    // not match.
    let mut other_epoch = object;
    other_epoch[46] = 2;
    assert_eq!(
        take_in(&other_epoch, &World::keys(&[2]), &list, &Held::new()),
        Err(Error::Tampered)
    );
}

#[test]
fn the_signature_must_be_by_the_device_the_id_is_bound_to() {
    let world = World::new();
    let create = world.create();
    let list = world.list(&[&create, &world.add('A', 'B', 2, &create)]);
    let keys = World::keys(&[1]);
    // B signs a batch under A's id.
    let forged = &chain(&world, world.device('B'), A_ID, 1, 1)[0];
    assert_eq!(
        take_in(&seal(&world, forged, 1), &keys, &list, &Held::new()),
        Err(Error::BadSignature)
    );
}

#[test]
fn chains_and_write_numbers_are_checked_against_held_neighbours() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let keys = World::keys(&[1]);
    let a = world.device('A');
    let sign = |number: u64, previous: Hash, transactions: Vec<Vec<u8>>| {
        Batch::sign(
            SYNC_ID,
            A_ID,
            number,
            previous,
            pack(transactions),
            a,
            &world.random,
        )
        .unwrap()
    };
    let take = |batch: &Batch, held: &Held| take_in(&seal(&world, batch, 1), &keys, &list, held);

    let batches = chain(&world, a, A_ID, 3, 1);
    let mut held = Held::new();
    for batch in &batches {
        let taken = taken(take(batch, &held));
        keep(&mut held, &taken);
    }

    // Batch 1 names no batch before it, and starts at write 1.
    let after_1 = sign(1, [5; 32], vec![transaction(A_ID, 1, 1)]);
    assert_eq!(take(&after_1, &Held::new()), Err(Error::Tampered));
    let at_2 = sign(1, [0; 32], vec![transaction(A_ID, 2, 1)]);
    assert_eq!(take(&at_2, &Held::new()), Err(Error::Tampered));

    // Another batch 2 that names another batch 1, or that batch 3 does not name: the device's
    // keys signed two histories.
    let other_previous = sign(2, [5; 32], vec![transaction(A_ID, 2, 1)]);
    assert_eq!(take(&other_previous, &held), Err(Error::BrokenChain));
    assert_eq!(Error::BrokenChain.name(), "tampered");
    let other_content = sign(
        2,
        batches[0].hash(),
        vec![transaction(A_ID, 2, 1), transaction(A_ID, 3, 1)],
    );
    assert_eq!(take(&other_content, &held), Err(Error::BrokenChain));
    // With no neighbour held, both pass for now.
    taken(take(&other_previous, &Held::new()));

    // Transactions of another device id, out of order, with a gap, or not following batch 1.
    let only_1: Held = [((A_ID, 1), held[&(A_ID, 1)])].into();
    let previous = batches[0].hash();
    for (transactions, why) in [
        (vec![transaction([0xb1; 16], 2, 1)], "another device id"),
        (
            vec![transaction(A_ID, 3, 1), transaction(A_ID, 2, 1)],
            "out of order",
        ),
        (
            vec![transaction(A_ID, 2, 1), transaction(A_ID, 4, 1)],
            "a gap",
        ),
        (vec![b"not a transaction".to_vec()], "not a transaction"),
    ] {
        let batch = sign(2, previous, transactions);
        assert_eq!(take(&batch, &only_1), Err(Error::Tampered), "{why}");
    }
    // Write numbers that do not meet the held batch 1 that batch 2 names: both are signed, so
    // the pair is proof.
    for (transactions, why) in [
        (vec![transaction(A_ID, 1, 2)], "overlapping batch 1"),
        (vec![transaction(A_ID, 3, 1)], "a gap after batch 1"),
    ] {
        let batch = sign(2, previous, transactions);
        assert_eq!(take(&batch, &only_1), Err(Error::BrokenChain), "{why}");
    }

    // A batch 2 of writes 2 and 3, where the held batch 3 that names it starts at write 3.
    let two_writes = sign(2, previous, vec![transaction(A_ID, 2, 2)]);
    let mut link_3 = held[&(A_ID, 3)];
    link_3.previous = two_writes.hash();
    let only_3: Held = [((A_ID, 3), link_3)].into();
    assert_eq!(take(&two_writes, &only_3), Err(Error::BrokenChain));

    // A second batch at a held number is the device signing two histories; the same batch again
    // is taken in again, unchanged.
    assert_eq!(take(&other_previous, &only_1), Err(Error::BrokenChain));
    let other_1 = sign(1, [0; 32], vec![transaction(A_ID, 1, 2)]);
    assert_eq!(take(&other_1, &held), Err(Error::BrokenChain));
    assert_eq!(taken(take(&batches[0], &held)).link, held[&(A_ID, 1)]);
}

#[test]
fn batches_after_a_removed_devices_cut_off_are_quarantined() {
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let b_batches = chain(&world, world.device('B'), world.id('B'), 3, 1);
    let remove_b = world.remove(
        'A',
        'B',
        LastBatch {
            number: 2,
            hash: Some(b_batches[1].hash()),
        },
        2,
        3,
        &add_b,
    );
    let list = world.list(&[&create, &add_b, &remove_b]);
    let keys = World::keys(&[1]);
    let mut held = Held::new();
    // Batch 1 waits in quarantine until the accepted batch 2 names it; then, taken in again,
    // it is accepted.
    for (batch, quarantined) in b_batches.iter().zip([true, false, true]) {
        let taken = taken(take_in(&seal(&world, batch, 1), &keys, &list, &held));
        assert_eq!(taken.quarantined, quarantined, "batch {}", batch.number());
        keep(&mut held, &taken);
    }
    let again = taken(take_in(
        &seal(&world, &b_batches[0], 1),
        &keys,
        &list,
        &held,
    ));
    assert!(!again.quarantined);
    // A forged batch 1 that batch 2 does not name is refused once batch 2 is held.
    let forged = Batch::sign(
        SYNC_ID,
        world.id('B'),
        1,
        [0; 32],
        pack(vec![
            transaction(world.id('B'), 1, 1),
            transaction(world.id('B'), 2, 1),
        ]),
        world.device('B'),
        &world.random,
    )
    .unwrap();
    let without_1: Held = held
        .iter()
        .filter(|((_, number), _)| *number != 1)
        .map(|(key, link)| (*key, *link))
        .collect();
    assert_eq!(
        take_in(&seal(&world, &forged, 1), &keys, &list, &without_1),
        Err(Error::BrokenChain)
    );
    // Another batch 2 than the one the cut-off names is quarantined.
    let other = Batch::sign(
        SYNC_ID,
        world.id('B'),
        2,
        b_batches[0].hash(),
        pack(vec![transaction(world.id('B'), 2, 2)]),
        world.device('B'),
        &world.random,
    )
    .unwrap();
    let taken = taken(take_in(
        &seal(&world, &other, 1),
        &keys,
        &list,
        &Held::new(),
    ));
    assert!(taken.quarantined);
}

/// A removed device's cut-off, as a device list would give it.
struct Removed(Cutoff);

impl Devices for Removed {
    fn keys_of(&self, _: &DeviceId) -> Option<&PublicKeys> {
        None
    }

    fn cutoff(&self, _: &DeviceId) -> Option<&Cutoff> {
        Some(&self.0)
    }

    fn epoch_key_checks(&self, _: u32) -> Vec<[u8; 32]> {
        Vec::new()
    }
}

#[test]
fn a_cut_off_accepts_its_batch_and_those_it_chains_back_to() {
    let header = |number| Header {
        suite: 1,
        sync_id: SYNC_ID,
        device_id: [0xb1; 16],
        number,
        epoch: 1,
    };
    let link = |previous, quarantined| Link {
        hash: [7; 32],
        previous,
        first_write: 2,
        last_write: 2,
        quarantined,
    };
    let cutoff = Removed(Cutoff {
        number: 2,
        hashes: vec![[1; 32]],
    });
    // Batch 2 only with the named hash; batch 3 never.
    assert!(!is_quarantined(&header(2), &[1; 32], &cutoff, None));
    assert!(is_quarantined(&header(2), &[2; 32], &cutoff, None));
    assert!(is_quarantined(&header(3), &[0; 32], &cutoff, None));
    // Batch 1 only once an accepted batch 2 names it.
    assert!(is_quarantined(&header(1), &[5; 32], &cutoff, None));
    assert!(is_quarantined(
        &header(1),
        &[5; 32],
        &cutoff,
        Some(&link([6; 32], false))
    ));
    assert!(is_quarantined(
        &header(1),
        &[5; 32],
        &cutoff,
        Some(&link([5; 32], true))
    ));
    assert!(!is_quarantined(
        &header(1),
        &[5; 32],
        &cutoff,
        Some(&link([5; 32], false))
    ));

    let disputed = Removed(Cutoff {
        number: 2,
        hashes: vec![[1; 32], [2; 32]],
    });
    assert!(is_quarantined(&header(1), &[0; 32], &disputed, None));
    assert!(is_quarantined(&header(2), &[1; 32], &disputed, None));
    assert!(is_quarantined(&header(3), &[0; 32], &disputed, None));
    let none = Removed(Cutoff {
        number: 0,
        hashes: Vec::new(),
    });
    assert!(is_quarantined(&header(1), &[0; 32], &none, None));
}

#[test]
fn the_own_chain_numbers_and_chains_its_batches() {
    let world = World::new();
    let a = world.device('A');
    let own = OwnChain::new(A_ID);
    let (first, own_1) = own
        .sign_next(
            SYNC_ID,
            vec![transaction(A_ID, 1, 3)],
            PACKING,
            a,
            &world.random,
        )
        .unwrap();
    assert_eq!((first.number(), first.previous()), (1, [0; 32]));
    assert_eq!((own_1.hash, own_1.last_write), (first.hash(), 3));
    let (second, _) = own_1
        .sign_next(
            SYNC_ID,
            vec![transaction(A_ID, 4, 1)],
            PACKING,
            a,
            &world.random,
        )
        .unwrap();
    assert_eq!((second.number(), second.previous()), (2, first.hash()));

    let refused = SendError::Refused(Error::InvalidValue);
    for (transactions, why) in [
        (Vec::new(), "none"),
        (vec![transaction(A_ID, 3, 1)], "not after the last write"),
        (vec![transaction(A_ID, 5, 1)], "a gap"),
        (vec![transaction([0xcc; 16], 4, 1)], "another device id"),
        (vec![b"not a transaction".to_vec()], "not a transaction"),
    ] {
        assert_eq!(
            own_1
                .sign_next(SYNC_ID, transactions, PACKING, a, &world.random)
                .map(|_| ()),
            Err(refused),
            "{why}"
        );
    }
}

#[test]
fn batch_number_0_and_empty_transactions_are_refused() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let keys = World::keys(&[1]);
    let batch = chain(&world, world.device('A'), A_ID, 1, 1).remove(0);
    let mut object = seal(&world, &batch, 1);
    object[35..43].copy_from_slice(&[0; 8]);
    assert_eq!(Header::read(&object), Err(Error::Tampered));
    assert_eq!(
        take_in(&object, &keys, &list, &Held::new()),
        Err(Error::Tampered)
    );

    for short in [Vec::new(), vec![0x86; 39]] {
        let batch = Batch::sign(
            SYNC_ID,
            A_ID,
            1,
            [0; 32],
            pack(vec![short]),
            world.device('A'),
            &world.random,
        )
        .unwrap();
        assert_eq!(
            take_in(&seal(&world, &batch, 1), &keys, &list, &Held::new()),
            Err(Error::Tampered)
        );
    }
}

/// A device list forked at epoch 1, whose other branch's key this device lacks.
struct Forked<'a>(&'a crate::device_list::DeviceList);

impl Devices for Forked<'_> {
    fn keys_of(&self, device_id: &DeviceId) -> Option<&PublicKeys> {
        self.0.keys_of(device_id)
    }

    fn cutoff(&self, device_id: &DeviceId) -> Option<&Cutoff> {
        self.0.cutoff(device_id)
    }

    fn epoch_key_checks(&self, epoch: u32) -> Vec<[u8; 32]> {
        let mut checks = self.0.epoch_key_checks(epoch);
        checks.push([0xee; 32]);
        checks
    }
}

#[test]
fn a_batch_under_a_forks_other_key_waits_for_it() {
    let world = World::new();
    let list = world.list(&[&world.create()]);
    let held_keys = World::keys(&[1]);
    let batch = chain(&world, world.device('A'), A_ID, 1, 1).remove(0);
    let other = Key::from_bytes([0x77; 32]);
    let object = batch
        .seal(1, &held_keys.batch_key(&other, 1), 4096, &world.random)
        .unwrap();
    assert_eq!(
        take_in(&object, &held_keys, &list, &Held::new()),
        Err(Error::Tampered),
        "the list starts epoch 1 with the held key only"
    );
    assert_eq!(
        take_in(&object, &held_keys, &Forked(&list), &Held::new()),
        Ok(Received::Waiting(Waiting::Key { epoch: 1 }))
    );
}

#[test]
fn a_device_whose_adds_are_all_void_is_not_bound() {
    // B, removed by a reset, adds C on a parent the reset did not see: the add is void, so C
    // is neither current nor removed, and its batches wait like those of an unknown device.
    let world = World::new();
    let create = world.create();
    let add_b = world.add('A', 'B', 2, &create);
    let reset = world.reset('B', 2, 3, &add_b);
    let add_c = world.add('B', 'C', 3, &add_b);
    let list = world.list(&[&create, &add_b, &reset, &add_c]);
    assert!(list.state().void().contains(&add_c.hash()));
    let c_id = world.id('C');
    let batch = chain(&world, world.device('C'), c_id, 1, 1).remove(0);
    assert_eq!(
        take_in(
            &seal(&world, &batch, 2),
            &World::keys(&[1, 2]),
            &list,
            &Held::new()
        ),
        Ok(Received::Waiting(Waiting::Device { device_id: c_id }))
    );
}

/// A batch is signed again only as it was: from other transactions, on another batch, or with
/// another hash there is none (`spec/sync.md` section 7.5, "Made again"). It does not matter whether
/// it was compressed then.
#[test]
fn a_batch_is_signed_again_only_as_it_was() {
    let world = World::new();
    let a = world.device('A');
    let chain = OwnChain::new([9; 16]);
    for (compress, writes) in [(true, 500), (false, 500), (true, 1)] {
        let packing = Packing {
            compress,
            ..PACKING
        };
        let transactions: Vec<_> = (1..=writes)
            .map(|write| transaction([9; 16], write, 1))
            .collect();
        let (first, next) = chain
            .sign_next(SYNC_ID, transactions.clone(), packing, a, &world.random)
            .unwrap();
        let is_large = compress && writes > 1;
        assert_eq!(first.compression() == Compression::LZ4, is_large);
        let again = |chain: &OwnChain, transactions: Vec<Vec<u8>>, hash: &Hash| {
            chain
                .sign_again(SYNC_ID, transactions, hash, a, &world.random)
                .unwrap()
        };
        let made = again(&chain, transactions.clone(), &next.hash).unwrap();
        assert_eq!(made.signed_message(), first.signed_message());
        assert_ne!(made.signature(), first.signature(), "signed anew");
        assert_eq!(again(&chain, transactions.clone(), &[1; 32]), None);
        assert_eq!(again(&next, transactions.clone(), &next.hash), None);
        assert_eq!(again(&chain, Vec::new(), &next.hash), None);
        let mut other = transactions;
        *other[0].last_mut().unwrap() ^= 1;
        assert_eq!(again(&chain, other, &next.hash), None);
    }
}
