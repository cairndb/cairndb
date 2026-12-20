//! Copies and restores of a database file: the record outside the file and new keys keep
//! every batch number to one batch.

use super::*;

/// A's file is copied while A holds two transactions it has not handed to sync, and the copy's
/// app writes and tells its host before starting it (`spec/sync.md` section 7.9). The copy
/// seals nothing under A's id, even with A's keys in the key store they share: it makes new
/// keys, and its writes, moved under their id, reach A. No number holds two batches, and A
/// still finds its keys after a restart.
#[test]
fn a_copy_with_unsent_writes_seals_nothing_under_the_originals_id() {
    let mut opts = options();
    opts.batch_window = 1_000;
    let mut world = World::new(opts);
    let a = world.add('A');
    world.write(a, 3);
    world.create(a);
    world.settle();
    let original = world.devices[a].db().device_id();
    let sealed = batches_under(&world, a, original);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy(a, 'B');
    assert_ne!(
        world.devices[b].db().device_id(),
        original,
        "the copy took an id"
    );
    let now = world.now;
    world.write(a, 1);
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    host!(world, b, |h, db| h.flush(db, now)).unwrap();
    assert_eq!(
        batches_under(&world, b, original),
        sealed,
        "B sealed nothing under A's id"
    );
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(b, 1);
    world.write(a, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b]);
    assert_same_log(&world, &[a, b]);
    assert_no_fork(&world, &[a, b]);
    assert_eq!(
        batches_under(&world, b, original),
        batches_under(&world, a, original)
    );
    assert_ne!(
        fingerprint(&world, a),
        fingerprint(&world, b),
        "B has keys of its own"
    );
    world.restart(a);
    world.restart(b);
    world.write(a, 1);
    world.write(b, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
}

/// A's file is copied with two transactions it never sealed, to a copy on the same machine
/// that shares its record outside the file; both open before either writes, so neither takes
/// a new id when it opens (`spec/storage.md` section 15.1). Both would seal the same writes
/// under the same id: the record lets exactly one seal them, and the other takes new keys.
#[test]
fn two_copies_sharing_a_record_seal_their_unsent_writes_once() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let sealed = batches_under(&world, a, original);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy_sharing_record(a, 'B');
    assert_eq!(world.devices[b].db().device_id(), original);
    assert_eq!(world.devices[a].db().device_id(), original);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    let after_a = batches_under(&world, a, original);
    let after_b = batches_under(&world, b, original);
    assert!(after_a.len() > sealed.len(), "A sealed its two writes");
    assert_eq!(
        after_a, after_b,
        "B sealed nothing under the id A sealed under"
    );
    assert_ne!(
        world.devices[b].db().device_id(),
        original,
        "B took a new id"
    );
    assert_ne!(
        fingerprint(&world, a),
        fingerprint(&world, b),
        "B has keys of its own"
    );
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
    world.restart(a);
    world.restart(b);
    world.write(a, 1);
    world.write(b, 1);
    world.settle();
    assert_same_records(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// A backup of A's file is taken after A wrote two transactions and before it sealed them;
/// A seals them, and then the backup is put back. Its write number matches the record outside
/// the file, but the record also counts the batch A claimed: the file takes a new id when it
/// opens, seals nothing under the old one, takes new keys, and ends with the same records as
/// C (`spec/storage.md` section 15.1).
#[test]
fn a_backup_restored_after_its_writes_were_sealed_takes_new_keys() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let keys = fingerprint(&world, a);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let backup = world.backup(a);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    let sealed = batches_under(&world, a, original);
    world.restore(a, &backup);
    // The record counts the batch A claimed after the backup: the file is behind it, and
    // takes a new id when it opens.
    assert_ne!(world.devices[a].db().device_id(), original);
    assert!(batches_under(&world, a, original).len() < sealed.len());
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert_ne!(
        world.devices[a].db().device_id(),
        original,
        "A took a new id"
    );
    assert_ne!(fingerprint(&world, a), keys, "A has new keys");
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, c]);
    assert_same_log(&world, &[a, c]);
    assert_no_fork(&world, &[a, c]);
    world.restart(a);
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, c]);
    assert_no_fork(&world, &[a, c]);
}

/// A backup of A's file is put back after A sealed what it held; the restored file writes
/// before sync starts. The record counts A's claim, so the file takes a new id when it opens:
/// the write goes under it, and everything settles with the same records.
#[test]
fn a_restored_file_that_writes_before_it_seals_settles() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let backup = world.backup(a);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.restore(a, &backup);
    let host = world.devices[a].host.take();
    world.write(a, 1);
    world.devices[a].host = host;
    assert_ne!(
        world.devices[a].db().device_id(),
        original,
        "the write is not under the old id"
    );
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    assert_same_records(&world, &[a, c]);
    assert_same_log(&world, &[a, c]);
    assert_no_fork(&world, &[a, c]);
}

/// Two copies share one record; A claims a batch of the writes they share, then B writes. B's
/// write is found at once and goes under a new id; A sends the shared writes, B sends none of
/// them, and everything settles.
#[test]
fn a_copy_that_writes_after_the_other_claims_writes_under_a_new_id() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy_sharing_record(a, 'B');
    // B is not started until it writes.
    world.devices[b].offline = true;
    let shared = world.devices[a].db().version_vector().unwrap()[&original];
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.devices[b].offline = false;
    let host = world.devices[b].host.take();
    world.write(b, 1);
    world.devices[b].host = host;
    assert_ne!(
        world.devices[b].db().device_id(),
        original,
        "B's write moved"
    );
    assert_eq!(
        world.devices[b].db().version_vector().unwrap()[&original],
        shared,
        "B moved none of the shared writes"
    );
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    assert_ne!(fingerprint(&world, a), fingerprint(&world, b));
    assert_eq!(
        batches_under(&world, b, original),
        batches_under(&world, a, original)
    );
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// Two copies share one record; B writes first, then A claims a batch of the writes they
/// share: A is refused, keeps and moves nothing of them, and takes new keys; B sends them. A
/// logs in under the old keys only to add its new ones, and reports nothing under them.
#[test]
fn a_copy_whose_claim_is_refused_moves_nothing_and_reports_nothing_under_the_old_keys() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let old_keys = fingerprint(&world, a);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy_sharing_record(a, 'B');
    let shared = world.devices[a].db().version_vector().unwrap()[&original];
    let host = world.devices[b].host.take();
    world.write(b, 1);
    world.devices[b].host = host;
    assert_eq!(world.devices[b].db().device_id(), original, "B wrote first");
    // B is not started until A has its new keys.
    world.devices[b].offline = true;
    let from = world.signed.len();
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    assert_ne!(
        world.devices[a].db().device_id(),
        original,
        "A's claim was refused"
    );
    assert_eq!(
        world.devices[a].db().version_vector().unwrap()[&original],
        shared,
        "A moved none of the shared writes"
    );
    world.settle();
    world.devices[b].offline = false;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    for signed in world.signed[from..].iter().filter(|s| s.at == a) {
        if signed.fingerprint == old_keys {
            assert!(!signed.report, "A reported under the old keys: {signed:?}");
            assert_eq!(
                signed.previous_keys.as_deref(),
                Some(old_keys.as_slice()),
                "A logged in under the old keys with no new ones waiting"
            );
        }
    }
    assert_ne!(fingerprint(&world, a), old_keys, "A has new keys");
    assert!(batches_under(&world, a, original).len() <= batches_under(&world, b, original).len());
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// A's file is backed up with two writes it never sealed; A writes once more, never sealed,
/// and the backup is put back. No device will ever send those writes: the restored file keeps
/// them, but what its new writes saw of them is capped at what was sealed, so nothing waits for
/// them, and C takes in every write A makes after.
#[test]
fn a_restore_with_writes_no_device_sends_stalls_nothing() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let sealed = world.devices[c].db().version_vector().unwrap()[&original];
    let host = world.devices[a].host.take();
    world.write(a, 2);
    let backup = world.backup_closed(a, host);
    let host = world.devices[a].host.take();
    world.write(a, 1);
    world.devices[a].host = host;
    world.restore(a, &backup);
    assert_ne!(world.devices[a].db().device_id(), original);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 2);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    let in_c = world.devices[c].db().version_vector().unwrap();
    assert_eq!(in_c[&original], sealed, "the unsealed writes reach no one");
    let mine = world.devices[a].db().device_id();
    assert_eq!(
        in_c.get(&mine),
        world.devices[a].db().version_vector().unwrap().get(&mine)
    );
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.waiting_for.transactions, 0, "C waits for nothing");
    assert_no_fork(&world, &[a, c]);
}

/// A cut-off on A's own id moves A's core to an id its keys do not own, and A writes under
/// it; the file is backed up. A then takes new keys, which moves those writes under their id.
/// The backup, put back beside A on the same machine, is found as a copy when it opens and
/// moves none of them again: C holds each of A's writes once.
#[test]
fn a_backup_of_an_id_that_new_keys_moved_from_moves_nothing() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.devices[a].offline = true;
    let first_id = world.devices[a].db().device_id();
    let accepted = world.devices[a].db().version_vector().unwrap()[&first_id];
    let host = world.devices[a].host.take();
    world.devices[a]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    world.write(a, 2);
    let moved = world.devices[a].db().device_id();
    assert_ne!(moved, first_id);
    let backup = world.backup_closed(a, host);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    assert_ne!(
        world.devices[a].db().device_id(),
        moved,
        "A's new keys moved the writes"
    );
    let b = world.restore_beside(a, &backup, 'B');
    assert_ne!(
        world.devices[b].db().device_id(),
        moved,
        "the backup is found when it opens"
    );
    world.devices[a].offline = false;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    let in_c = world.devices[c].db().version_vector().unwrap();
    let mut known = world.devices[a].db().own_device_ids().unwrap();
    known.extend(world.devices[c].db().own_device_ids().unwrap());
    for (id, writes) in &in_c {
        assert!(
            known.contains(id),
            "C took in {writes} writes under an id of the backup's"
        );
    }
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// A's file is copied at rest; A, its copy and C all go on writing. The copy makes keys of its
/// own and the three end with the same records, with no number holding two batches.
#[test]
fn a_copy_at_rest_makes_keys_of_its_own_and_the_others_go_on() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let b = world.copy(a, 'B');
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(a, 1);
    world.write(b, 2);
    world.write(c, 1);
    world.settle();
    world.restart(b);
    world.write(b, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
    let status = world.devices[c].status().unwrap();
    assert_eq!(
        status.devices.iter().filter(|d| d.current).count(),
        3,
        "A, B and C are current"
    );
}

/// A cut-off on A's own id makes A change keys while it is offline; its file is copied before
/// the relay holds the entry that adds the new keys (`spec/sync.md` section 7.9). The copy
/// lets the change end, then makes keys of its own; A, the copy and C end with the same
/// records, with no number holding two batches.
#[test]
fn a_copy_made_during_a_change_of_keys_makes_keys_of_its_own() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.write(c, 1);
    world.settle();
    world.devices[a].offline = true;
    let first_id = world.devices[a].db().device_id();
    let accepted = world.devices[a].db().version_vector().unwrap()[&first_id];
    world.devices[a]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    world.write(a, 1);
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    let kept = world.devices[a].db().read_sync().unwrap();
    assert!(
        kept.meta(SyncMeta::PreviousKeys).is_some(),
        "A changes its keys"
    );
    let b = world.copy(a, 'B');
    world.devices[a].offline = false;
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
    assert_ne!(fingerprint(&world, a), fingerprint(&world, b));
}

/// Pairing and a change of keys draw no random byte from the platform either: on platforms
/// that give zeros, A and B pair, B changes its keys after a cut-off on its own id, and every
/// seed in their key stores differs from the others and from zeros.
#[test]
fn pairing_and_new_keys_draw_no_random_byte_from_the_platform() {
    let mut world = World::new(options());
    let (a, b) = (world.add_zeros('A'), world.add_zeros('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Typed, false);
    world.write(b, 1);
    world.settle();
    let before = fingerprint(&world, b);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    assert_ne!(fingerprint(&world, b), before, "B has new keys");
    let mut seeds: Vec<[u8; 32]> = Vec::new();
    for at in [a, b] {
        seeds.extend(world.devices[at].keys.0.lock().unwrap().values().copied());
    }
    assert!(seeds.len() >= 9, "A's keys, B's first and new keys");
    let distinct: std::collections::BTreeSet<_> = seeds.iter().collect();
    assert_eq!(distinct.len(), seeds.len());
    assert!(!seeds.contains(&[0; 32]));
}

/// The key store fails while the host makes new keys, after the file names them as pending
/// (`syncPendingKeys`): the call fails, and the host made again from the file forgets the
/// seeds it kept, then makes new keys and goes on.
#[test]
fn keys_left_by_a_failed_change_are_forgotten_on_resume() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 1);
    world.settle();
    let stored = |world: &World| world.devices[b].keys.0.lock().unwrap().len();
    let before = stored(&world);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    // The second seed's put fails.
    world.devices[b].keys.fail_after(1);
    let now = world.now;
    let failed = host!(world, b, |h, db| h.sync_now(db, now)).unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Storage);
    assert_eq!(stored(&world), before + 1, "one seed was kept");
    let kept = world.devices[b].db().read_sync().unwrap();
    assert!(kept.meta(SyncMeta::PendingKeys).is_some());
    world.restart(b);
    assert!(
        world.devices[b]
            .db()
            .read_sync()
            .unwrap()
            .meta(SyncMeta::PendingKeys)
            .is_none()
    );
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    // B's first keys and its new ones: the seed of the failed keys is gone.
    assert_eq!(stored(&world), before + 3);
}
