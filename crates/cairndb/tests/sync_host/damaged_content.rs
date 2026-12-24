//! A device of the database with a fault, or a changed program: it signs a snapshot or a batch
//! whose content is not what it says (`spec/encryption.md` section 4.6). The relay cannot see
//! that; the device that joins refuses it, says so, and gets every record from the batches.

use super::*;

use cairndb_crypto::{
    GrantHeader, ObjectKind, SignatureLabel, decrypt_stream, encrypt_stream, open, open_grant,
    padded_length, seal,
};
use cairndb_sync::batch::{HEADER_LENGTH, Header};
use cairndb_sync::device_list::Entry;
use cairndb_sync::keys::EpochKeys;
use cairndb_sync::snapshot::snapshot_key;
use sha2::{Digest, Sha256};

const EPOCH: u32 = 1;
const PADDING_MINIMUM: u64 = 4_096;

/// What is wrong with a content.
#[derive(Clone, Copy, Debug)]
enum Damage {
    /// Its last block does not decompress.
    Block,
    /// It gives a byte more than its size says.
    More,
    /// It gives a byte less than its size says.
    Less,
}

const EVERY: [Damage; 3] = [Damage::Block, Damage::More, Damage::Less];

/// The private keys of device `at`, from its key store.
fn private_keys(world: &World, at: usize) -> PrivateKeys {
    let hex = fingerprint(world, at).map(|byte| format!("{byte:02x}"));
    let hex = hex.concat();
    let kept = world.devices[at].keys.0.lock().unwrap();
    let seed = |part: &str| {
        let name = format!("cairndb-sync-device/{hex}/{part}");
        Key::from_bytes(kept[name.as_bytes()])
    };
    PrivateKeys::from_seeds(&Seeds {
        ed25519: seed("ed25519"),
        mldsa65: seed("mldsa65"),
        xwing: seed("xwing"),
    })
}

/// The database key of the first epoch, as `at` got it from the device `maker` that added it.
pub(crate) fn database_key(world: &mut World, at: usize, maker: usize) -> Key {
    let own = private_keys(world, at);
    let maker = private_keys(world, maker);
    let kept = world.devices[at].db().read_sync().unwrap();
    let checks: Vec<[u8; 32]> = kept
        .entries
        .iter()
        .filter_map(|entry| {
            let entry = Entry::decode(entry).unwrap();
            entry.body().key_check_and_grant().map(|(check, _)| *check)
        })
        .collect();
    kept.grants
        .iter()
        .filter(|grant| GrantHeader::read(grant).unwrap().epoch == EPOCH)
        .find_map(|grant| open_grant(grant, &own, maker.public_keys(), &checks).ok())
        .expect("a grant for the device")
        .0
}

/// Where the last block of a snapshot's stream starts, after its length.
fn last_block(stream: &[u8]) -> usize {
    let mut at = 0;
    loop {
        let length = u32::from_be_bytes(stream[at..at + 4].try_into().unwrap());
        let start = at + 4;
        at = start + length as usize;
        if at == stream.len() {
            return start;
        }
    }
}

/// The relay's snapshot, signed again by its maker with a content that is damaged.
fn damage_snapshot(world: &mut World, sync_id: &SyncId, database_key: &Key, damage: Damage) {
    let header = world.relay.store().inner.snapshot(sync_id).unwrap();
    let header = SnapshotHeader::decode(&header.unwrap()).unwrap();
    let mut body = header.body().clone();
    let size = usize::try_from(body.size).unwrap();
    let store = &world.relay.store().inner;
    let sealed = store.read_blob(sync_id, &body.address, 0, size).unwrap();
    let key = snapshot_key(database_key, sync_id, body.epoch, &body.snapshot_id);
    let mut stream = decrypt_stream(&key, &sealed).unwrap();
    assert_ne!(body.content.compression, Compression::PLAIN);
    match damage {
        Damage::Block => {
            let last = last_block(&stream);
            // It starts with a run whose length never ends.
            stream[last..].fill(0xff);
        }
        // The header is what lies: the content gives one more, or one less, than it says.
        Damage::More => body.content.size -= 1,
        Damage::Less => body.content.size += 1,
    }
    let sealed = encrypt_stream(&key, &stream, PADDING_MINIMUM, &OsRandom).unwrap();
    body.address = Sha256::digest(&sealed).into();
    body.size = sealed.len() as u64;
    let maker = (0..world.devices.len()).find(|&at| fingerprint(world, at) == body.signer);
    let maker = private_keys(world, maker.expect("a device made it"));
    world.changed_blobs.insert(body.address, sealed);
    let header = SnapshotHeader::sign(body, &maker, &OsRandom).unwrap();
    world.changed.borrow_mut().snapshot = Some(header.encode());
}

/// A sealed batch, signed again by its device with a content that is damaged.
fn damaged_batch(object: &[u8], keys: &PrivateKeys, database_key: &Key, damage: Damage) -> Vec<u8> {
    ObjectKind::Batch.check(object).unwrap();
    let header = Header::read(object).unwrap();
    let batch_key = EpochKeys::new(header.sync_id).batch_key(database_key, header.epoch);
    let (clear, sealed) = object.split_at(HEADER_LENGTH);
    let plaintext = open(&batch_key, clear, sealed).unwrap();
    let length = u32::from_be_bytes(plaintext[..4].try_into().unwrap()) as usize;
    // Suite, previous, signature, compression, content length, payload (9.2).
    let body = &plaintext[4..4 + length];
    let (suite_and_previous, rest) = body.split_at(34);
    let (compression, rest) = rest[cairndb_crypto::SIGNATURE_LENGTH..].split_at(1);
    let (content_length, payload) = rest.split_at(4);
    assert_eq!(compression, [Compression::LZ4.number()]);
    let mut content_length = u32::from_be_bytes(content_length.try_into().unwrap());
    let mut payload = payload.to_vec();
    match damage {
        Damage::Block => {
            payload.pop();
        }
        Damage::More => content_length -= 1,
        Damage::Less => content_length += 1,
    }

    let (suite, previous) = suite_and_previous.split_at(2);
    let fields = [
        suite,
        &header.sync_id,
        &header.device_id,
        &header.number.to_be_bytes(),
        previous,
        compression,
        &content_length.to_be_bytes(),
        &Sha256::digest(&payload),
    ];
    let signature = keys.sign(SignatureLabel::Batch, &fields.concat(), &OsRandom);
    let body = [
        suite_and_previous,
        &signature.unwrap(),
        compression,
        &content_length.to_be_bytes(),
        &payload,
    ]
    .concat();
    let mut plaintext = [&(body.len() as u32).to_be_bytes()[..], &body].concat();
    let padded = padded_length(plaintext.len() as u64, PADDING_MINIMUM).unwrap();
    plaintext.resize(usize::try_from(padded).unwrap(), 0);
    let sealed = seal(&batch_key, clear, &plaintext, &OsRandom).unwrap();
    [clear, &sealed].concat()
}

/// A snapshot that its device signed, whose content is not what its header says, is refused:
/// the app is told, nothing of it stays, and the joining device ends with every record from
/// the batches.
#[test]
fn a_signed_snapshot_with_a_damaged_content_is_refused() {
    for damage in EVERY {
        let (mut world, a, b, c) = flows::a_relay_with_a_snapshot_of(compression::write_much);
        *world.pruned.borrow_mut() = None;
        let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
        let key = database_key(&mut world, b, a);
        damage_snapshot(&mut world, &sync_id, &key, damage);

        world.pair(b, c, CodeKind::Scanned, false);
        world.settle();
        assert_eq!(world.snapshots_asked, 1, "{damage:?}");
        assert!(!flows::started_from_a_snapshot(&world, c), "{damage:?}");
        let status = world.devices[c].status().unwrap();
        let refused = |n: &&Notice| matches!(n, Notice::SnapshotNotTaken { reason, .. } if *reason == "refused");
        let told = status.notices.iter().filter(refused).count();
        assert_eq!(told, 1, "{damage:?}: {:?}", status.notices);
        assert_same_records(&world, &[a, b, c]);
        assert_no_fork(&world, &[a, b, c]);
    }
}

/// A batch that its device signed, whose content is not what it says, is refused, and the app
/// is told; the other devices' batches are taken in. Once the relay gives the right batch, the
/// joining device has every record.
#[test]
fn a_signed_batch_with_a_damaged_content_is_refused() {
    for damage in EVERY {
        let mut world = World::new(options());
        let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
        world.write(a, 3);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        compression::write_much(&mut world, b);
        world.settle();
        let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
        let key = database_key(&mut world, b, a);
        let id = world.devices[b].db().device_id();
        let store = &world.relay.store().inner;
        let last = store.batch_heads(&sync_id).unwrap()[&id];
        let object = store.batch(&sync_id, &id, last).unwrap().unwrap();
        let object = damaged_batch(&object, &private_keys(&world, b), &key, damage);
        world
            .changed
            .borrow_mut()
            .batches
            .insert((id, last), object);

        world.pair(a, c, CodeKind::Scanned, false);
        world.pass(30);
        let status = world.devices[c].status().unwrap();
        let refused = |n: &Notice| {
            matches!(n, Notice::BatchRefused { device_id, number, error }
                if (*device_id, *number, *error) == (id, last, "tampered"))
        };
        assert!(status.notices.iter().any(refused), "{damage:?}: {status:?}");
        let vector =
            |world: &mut World, at: usize| world.devices[at].db().version_vector().unwrap();
        let (held, all) = (vector(&mut world, c), vector(&mut world, a));
        for (other, number) in all.iter().filter(|(other, _)| **other != id) {
            assert_eq!(held.get(other), Some(number), "the others' batches");
        }
        assert!(held.get(&id) < all.get(&id), "{damage:?}");

        world.changed.borrow_mut().batches.clear();
        world.settle();
        assert_same_records(&world, &[a, b, c]);
        assert_no_fork(&world, &[a, b, c]);
    }
}
