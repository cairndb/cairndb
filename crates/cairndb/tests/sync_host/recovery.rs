//! Recovery with the recovery words when every device is lost (`spec/sync.md` section 7.3): a
//! new device finds the database at the relay as the identity, adds itself, and goes on as any
//! other device.

use super::attachments::content;
use super::crash::{self, Crash};
use super::flows::{delete_covered, started_from_a_snapshot};
use super::snapshot_waits::{assert_up_to_date, with_a_snapshot};
use super::*;
use std::collections::BTreeSet;
use std::fmt::Write as _;

use cairndb::sync::{RecoveryError, RecoveryUpdate};
use cairndb_sync::device_list::{Body as EntryBody, EpochStart};

impl World {
    /// Device `at`, with an empty database, starts a recovery with `identity`.
    pub(crate) fn start_recovery(
        &mut self,
        at: usize,
        identity: PrivateKeys,
        wanted: Option<SyncId>,
    ) {
        let (options, now) = (self.options, self.clock(at));
        self.relay.close(at as u64, self.now);
        let device = &mut self.devices[at];
        *device.wire.borrow_mut() = Wire::default();
        device.down.clear();
        device.recovers = true;
        let new = device.new_sync(options);
        let host = SyncHost::for_recovery(device.db.as_mut().unwrap(), new, identity, wanted);
        device.host = Some(host.unwrap());
        host!(self, at, |h, db| h.start(db, now)).unwrap();
    }

    /// A new device `name` recovers the database with the words. Returns it once it has loaded.
    pub(crate) fn recover(&mut self, name: char) -> usize {
        let at = self.add(name);
        let identity = PrivateKeys::from_seeds(&self.identity);
        self.start_recovery(at, identity, None);
        self.run_until(|w| has_loaded(w, at));
        at
    }

    /// Device `at` is lost: it never connects again, and nothing of it is seen any more.
    pub(crate) fn lose(&mut self, at: usize) {
        self.lose_network(at);
        self.devices[at].host = None;
    }
}

/// Whether device `at` syncs and has loaded the database.
pub(crate) fn has_loaded(world: &World, at: usize) -> bool {
    let status = world.devices[at].status();
    status.is_some_and(|status| matches!(status.state, State::UpToDate | State::Waiting))
}

/// What the recovery on device `at` last told the app.
fn told(world: &World, at: usize) -> Option<RecoveryUpdate> {
    let mut updates = world.devices[at].updates.iter().rev();
    updates.find_map(|update| match update {
        HostUpdate::Recovery(update) => Some(update.clone()),
        _ => None,
    })
}

/// The entries of the relay's list that add a device.
fn adds(world: &World, sync_id: &SyncId) -> usize {
    let entries = world.relay.store().inner.entries(sync_id).unwrap();
    let adds = entries.iter().filter(|entry| {
        let entry = Entry::decode(&entry.bytes).unwrap();
        matches!(entry.body().kind, Kind::AddDevice { .. })
    });
    adds.count()
}

pub(crate) fn sync_id(world: &World, at: usize) -> SyncId {
    world.devices[at].host.as_ref().unwrap().sync_id().unwrap()
}

fn remove_lost(world: &mut World, at: usize) {
    let status = world.devices[at].status().unwrap();
    let others = status.devices.iter();
    let others = others.filter(|d| d.current && !d.this_device);
    let lost: Vec<_> = others.map(|d| d.fingerprint).collect();
    let now = world.clock(at);
    host!(world, at, |h, db| h.remove_devices(db, &lost, false, now)).unwrap();
}

/// Nothing of a recovery that failed is left in device `at`'s database or key store. The app drops
/// its host.
fn assert_nothing_left(world: &mut World, at: usize) {
    let device = &mut world.devices[at];
    device.host = None;
    let kept = device.db().read_sync().unwrap();
    for name in [SyncMeta::SyncId, SyncMeta::PendingKeys, SyncMeta::State] {
        assert_eq!(kept.meta(name), None, "{name:?}");
    }
    assert!(device.db().version_vector().unwrap().is_empty());
    assert!(device.keys.0.lock().unwrap().is_empty());
}

/// Every device is lost. The words on a new device bring all records back; it writes, removes
/// the lost ones, and pairs another, across restarts.
#[test]
fn the_words_bring_the_database_back_when_every_device_is_lost() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 3);
    world.settle();
    let before = world.devices[a].records();
    let id = sync_id(&world, a);
    world.lose(a);
    world.lose(b);

    let c = world.recover('C');
    assert_eq!(world.devices[c].records(), before);
    assert_eq!(told(&world, c), {
        let identity = PrivateKeys::from_seeds(&world.identity);
        let identity = identity.public_keys().fingerprint();
        Some(RecoveryUpdate::Joining {
            sync_id: id,
            identity,
        })
    });
    let devices = world.devices[c].status().unwrap().devices;
    assert_eq!(
        devices.iter().filter(|d| d.current).count(),
        3,
        "the lost ones stay"
    );
    world.restart(c);
    world.write(c, 2);
    world.settle();
    remove_lost(&mut world, c);
    world.pass(10);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.change, None);
    assert_eq!(status.devices.iter().filter(|d| d.current).count(), 1);
    let d = world.add('D');
    world.pair(c, d, CodeKind::Typed, false);
    world.write(d, 1);
    world.settle();
    assert_up_to_date(&world, &[c, d]);
    assert_same_records(&world, &[c, d]);
    assert_no_fork(&world, &[c, d]);
}

/// Every device was lost after the relay had deleted what the last snapshot covers.
#[test]
fn the_words_bring_back_what_only_a_snapshot_holds() {
    for compress in [false, true] {
        let (mut world, devices) = with_a_snapshot();
        world.options.compress_before_encryption = compress;
        let before = world.devices[devices[0]].records();
        delete_covered(&world, devices[0]);
        for at in [devices[0], devices[1]] {
            world.lose(at);
        }
        let new = devices[2];
        let identity = PrivateKeys::from_seeds(&world.identity);
        world.start_recovery(new, identity, None);
        world.run_until(|w| has_loaded(w, new));
        assert_eq!(world.devices[new].records(), before);
        assert!(started_from_a_snapshot(&world, new));
        remove_lost(&mut world, new);
        world.pass(200);
        assert_up_to_date(&world, &[new]);
        let second = world.add('E');
        world.pair(new, second, CodeKind::Scanned, false);
        world.pass(600);
        assert_up_to_date(&world, &[new, second]);
        assert_same_records(&world, &[new, second]);
    }
}

/// Several epochs: a device was removed, and what was written before, between and after comes
/// back.
#[test]
fn the_words_open_every_epoch() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    for new in [b, c] {
        world.pair(a, new, CodeKind::Scanned, false);
        world.write(new, 1);
        world.settle();
    }
    for gone in [b, c] {
        let (now, print) = (world.now, fingerprint(&world, gone));
        host!(world, a, |h, db| h.remove_devices(db, &[print], false, now)).unwrap();
        world.pass(5);
        world.write(a, 1);
        world.settle();
    }
    let before = world.devices[a].records();
    for at in [a, b, c] {
        world.lose(at);
    }
    let d = world.recover('D');
    assert_eq!(world.devices[d].records(), before);
    assert_up_to_date(&world, &[d]);
}

/// The last device left, or was removed with the one before: no device is current, and the new
/// one goes on alone.
#[test]
fn the_words_bring_the_database_back_after_the_last_device_left() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 3);
    world.create(a);
    world.settle();
    let before = world.devices[a].records();
    let now = world.now;
    host!(world, a, |h, db| h.leave(db, true, now)).unwrap();
    world.pass(5);
    world.lose(a);
    let b = world.recover('B');
    assert_eq!(world.devices[b].records(), before);
    world.write(b, 1);
    world.settle();
    assert_up_to_date(&world, &[b]);
    let c = world.add('C');
    world.pair(b, c, CodeKind::Scanned, false);
    world.settle();
    assert_same_records(&world, &[b, c]);
}

/// Words that name nothing here, an unreachable relay, and words of several databases: the app is
/// told which, and the empty database can be used for anything else.
#[test]
fn a_recovery_that_finds_nothing_leaves_nothing_behind() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 2);
    world.create(a);
    world.settle();
    let other = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let failed = |error| Some(RecoveryUpdate::Failed { error });

    let new = world.add('N');
    world.start_recovery(new, other, None);
    world.run_until(|w| told(w, new).is_some());
    assert_eq!(told(&world, new), failed(RecoveryError::NotFound));
    assert_nothing_left(&mut world, new);

    // The words are right, and the app names another database.
    world.devices[new].updates.clear();
    let own = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, own, Some([7; 16]));
    world.run_until(|w| told(w, new).is_some());
    assert_eq!(told(&world, new), failed(RecoveryError::NotFound));
    assert_nothing_left(&mut world, new);

    world.devices[new].updates.clear();
    world.devices[new].offline = true;
    let own = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, own, None);
    world.run_until(|w| told(w, new).is_some());
    assert_eq!(told(&world, new), failed(RecoveryError::Offline));
    assert_nothing_left(&mut world, new);
    world.devices[new].offline = false;

    // A second database of the same words: the app chooses.
    let second = world.add('B');
    world.write(second, 1);
    world.create(second);
    world.settle();
    let mut ids = vec![sync_id(&world, a), sync_id(&world, second)];
    ids.sort_unstable();
    world.devices[new].updates.clear();
    let own = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, own, None);
    world.run_until(|w| told(w, new).is_some());
    let Some(RecoveryUpdate::Several { databases }) = told(&world, new) else {
        panic!("{:?}", told(&world, new));
    };
    let found: Vec<_> = databases.iter().map(|found| found.sync_id).collect();
    assert_eq!(found, ids);
    assert_nothing_left(&mut world, new);
    let own = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, own, Some(ids[0]));
    world.run_until(|w| has_loaded(w, new));
    assert_eq!(sync_id(&world, new), ids[0]);
}

/// A database that holds data refuses a recovery.
#[test]
fn a_recovery_needs_an_empty_database() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 1);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let options = world.options;
    let device = &mut world.devices[a];
    let new = device.new_sync(options);
    let refused = SyncHost::for_recovery(device.db.as_mut().unwrap(), new, identity, None);
    assert_eq!(refused.err().unwrap().kind(), ErrorKind::DatabaseNotEmpty);
}

/// The app ends at each commit of the recovery in turn. It goes on by itself, or asks for the
/// words again; no device is added twice, and the records come back.
#[test]
fn a_recovery_cut_off_at_any_commit_adds_one_device() {
    crash::watch_commits();
    let mut asked_again = 0;
    let mut finished = false;
    for commits in 0..80 {
        let mut world = World::new(options());
        let a = world.add('A');
        world.write(a, 3);
        world.create(a);
        world.settle();
        let before = world.devices[a].records();
        let id = sync_id(&world, a);
        world.lose(a);
        let new = world.add('N');
        world.crash = Some(Crash {
            at: new,
            commits: commits + 1,
            offline: false,
        });
        let identity = PrivateKeys::from_seeds(&world.identity);
        world.start_recovery(new, identity, None);
        world.pass(60);
        if world.devices[new].host.is_none() {
            // Nothing was kept: the person starts again.
            world.crash = None;
            let identity = PrivateKeys::from_seeds(&world.identity);
            world.start_recovery(new, identity, None);
            world.pass(60);
        }
        if world.devices[new].status().unwrap().needs_words {
            asked_again += 1;
            assert!(
                world.devices[new]
                    .updates
                    .contains(&HostUpdate::IdentityNeeded)
            );
            let now = world.clock(new);
            let wrong = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
            host!(world, new, |h, db| h.send_reset(db, wrong, now)).unwrap_err();
            let identity = PrivateKeys::from_seeds(&world.identity);
            host!(world, new, |h, db| h.send_reset(db, identity, now)).unwrap();
            world.pass(60);
        }
        world.run_until(|w| has_loaded(w, new));
        assert_eq!(world.devices[new].records(), before, "{commits}");
        assert_eq!(adds(&world, &id), 1, "{commits}");
        world.restart(new);
        world.settle();
        assert_up_to_date(&world, &[new]);
        if world.crash.take().is_some() {
            finished = true;
            break;
        }
    }
    assert!(finished, "a recovery takes less than 80 commits");
    assert!(asked_again > 0, "the words are never kept");
}

/// An old device that was not lost after all turns up with writes nobody had: both end the same.
#[test]
fn an_old_device_that_turns_up_again_goes_on_beside_the_new_one() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.lose_network(a);
    world.write(a, 2);
    let b = world.recover('B');
    world.write(b, 2);
    world.regain_network(a);
    world.pass(200);
    world.settle();
    assert_up_to_date(&world, &[a, b]);
    assert_same_records(&world, &[a, b]);
}

/// The content of attachments comes back through the relay.
#[test]
fn attachments_come_back_with_the_words() {
    let (mut world, a, b) = super::attachments::two_devices();
    let photo = content(3, 300_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    world.pass(30);
    world.lose(a);
    world.lose(b);
    let c = world.recover('C');
    assert!(world.read_photo(c, "k1").is_err());
    world.transfer(c);
    assert_eq!(world.read_photo(c, "k1").unwrap(), photo);
}

impl World {
    /// The keys of device `at`, as a thief who holds it can read them.
    pub(crate) fn device_keys(&self, at: usize) -> PrivateKeys {
        let print = own_fingerprint(self, at).unwrap();
        let hex = print.iter().fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        });
        let kept = self.devices[at].keys.0.lock().unwrap();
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

    /// The software of a thief at device `at` signs an entry after every other: `kind` gives it,
    /// and its grants, from the list, a new epoch's number and the thief's keys. How
    /// many entries the relay stored.
    pub(crate) fn sign_as_thief(
        &mut self,
        at: usize,
        kind: impl FnOnce(&DeviceList, u32, &PrivateKeys) -> (Kind, Vec<Vec<u8>>),
    ) -> usize {
        self.sign_as_thief_after(at, None, kind)
    }

    /// The same after the entries `parents`, where given.
    pub(crate) fn sign_as_thief_after(
        &mut self,
        at: usize,
        parents: Option<&[Hash]>,
        kind: impl FnOnce(&DeviceList, u32, &PrivateKeys) -> (Kind, Vec<Vec<u8>>),
    ) -> usize {
        let id = sync_id(self, at);
        let signer = self.device_keys(at);
        let identity = PrivateKeys::from_seeds(&self.identity);
        let mut list = DeviceList::new(id, identity.public_keys().fingerprint());
        for entry in self.relay.store().inner.entries(&id).unwrap() {
            list.receive(&entry.bytes).unwrap();
        }
        let heads = parents.map_or_else(
            || list.state().heads().iter().copied().collect(),
            <[Hash]>::to_vec,
        );
        let mut epoch = 0;
        let mut left = heads.clone();
        let mut seen = BTreeSet::new();
        while let Some(hash) = left.pop() {
            if seen.insert(hash) {
                let entry = list.entry(&hash).unwrap();
                epoch = epoch.max(entry.body().epoch().unwrap_or(0));
                left.extend(&entry.body().parents);
            }
        }
        let (kind, grants) = kind(&list, epoch + 1, &signer);
        let numbers = heads
            .iter()
            .map(|head| list.entry(head).unwrap().body().number);
        let body = EntryBody {
            sync_id: id,
            number: numbers.max().unwrap() + 1,
            parents: heads,
            signer: signer.public_keys().fingerprint(),
            kind,
        };
        let body = Body::AppendEntries {
            sync_id: id,
            entries: vec![Entry::sign(body, &signer, &OsRandom).unwrap().encode()],
            grants,
        };
        let bytes = Message::new(u32::MAX, body).encode();
        let now = self.now;
        let out = self.relay.receive(at as u64, &bytes, now, &OsRandom);
        self.deliver(out);
        self.relay.store().inner.entries(&id).unwrap().len() - list.entries().count()
    }

    /// The thief starts an epoch that every device gets the key of, and gives the identity
    /// another key.
    fn rotate_without_the_identity(&mut self, at: usize) {
        assert_eq!(self.rotate_as_thief(at, None, 8), 1);
    }

    /// The thief starts an epoch after `parents`, and gives the identity the key of bytes
    /// `for_identity`: the epoch's own is of bytes 7. How many entries the relay stored.
    pub(crate) fn rotate_as_thief(
        &mut self,
        at: usize,
        parents: Option<&[Hash]>,
        for_identity: u8,
    ) -> usize {
        let id = sync_id(self, at);
        let identity = PrivateKeys::from_seeds(&self.identity);
        self.sign_as_thief_after(at, parents, |list, epoch, signer| {
            let key = Key::from_bytes([7; 32]);
            let grant = |key: &Key, to: &cairndb_crypto::PublicKeys| {
                cairndb_crypto::make_grant(&id, epoch, key, to, signer, &OsRandom).unwrap()
            };
            let start = EpochStart {
                epoch,
                key_check: cairndb_crypto::database_key_check(&key, &id, epoch),
                identity_grant: grant(&Key::from_bytes([for_identity; 32]), identity.public_keys()),
            };
            let current = list.state().current().iter();
            let grants = current.map(|d| grant(&key, list.public_keys(d).unwrap()));
            (Kind::Rotate(start), grants.collect())
        })
    }
}

/// A stolen device started an epoch whose grant to the identity holds another key. The new device
/// loads all the rest and says so; with the lost devices removed, nothing waits any more.
#[test]
fn an_epoch_the_words_do_not_open_holds_nothing_else_back() {
    for restarts in [false, true] {
        let mut world = World::new(options());
        let (a, thief) = (world.add('A'), world.add('T'));
        world.write(a, 3);
        world.create(a);
        world.settle();
        world.pair(a, thief, CodeKind::Scanned, false);
        world.settle();
        let before = world.devices[a].records();
        world.rotate_without_the_identity(thief);
        world.settle();
        world.write(a, 2);
        world.write(thief, 1);
        world.settle();
        assert_same_records(&world, &[a, thief]);
        world.lose(a);
        world.lose(thief);

        let new = world.recover('N');
        if restarts {
            world.restart(new);
            world.pass(30);
        }
        let status = world.devices[new].status().unwrap();
        assert_eq!(status.state, State::Waiting, "{status:?}");
        if !restarts {
            let notice = Notice::KeyNotRecovered { epoch: 2 };
            assert!(status.notices.contains(&notice), "{status:?}");
        }
        assert_eq!(world.devices[new].records(), before);
        remove_lost(&mut world, new);
        world.pass(200);
        assert_up_to_date(&world, &[new]);
        world.write(new, 1);
        let second = world.add('S');
        world.pair(new, second, CodeKind::Scanned, false);
        world.pass(200);
        assert_up_to_date(&world, &[new, second]);
    }
}

/// A relay put back to an old state lost the last batch, which a lost device's report names: the
/// new device loads what there is, and tells the app.
#[test]
fn a_relay_with_an_old_state_is_noticed() {
    for old in [false, true] {
        let mut world = World::new(options());
        let (a, b) = (world.add('A'), world.add('B'));
        world.write(a, 1);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        world.write(a, 1);
        world.settle();
        world.report();
        let id = sync_id(&world, a);
        if old {
            let writer = world.devices[a].db().device_id();
            let last = world.relay.store().inner.batch_heads(&id).unwrap()[&writer];
            world.changed.borrow_mut().lost_from = Some((writer, last));
        }
        world.lose(a);
        world.lose(b);
        let c = world.recover('C');
        world.pass(5);
        let status = world.devices[c].status().unwrap();
        let noticed = status
            .notices
            .iter()
            .any(|notice| matches!(notice, Notice::ForkSuspected { .. }));
        assert_eq!(noticed, old, "{status:?}");
        assert_eq!(status.state, State::UpToDate, "{status:?}");
    }
}

/// Another device changes the list while the identity adds this one: the entry is made again.
#[test]
fn a_list_that_moves_on_meanwhile_is_no_trouble() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    let new = world.add('N');
    let identity = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, identity, None);
    let (now, print) = (world.now, fingerprint(&world, b));
    host!(world, a, |h, db| h.remove_devices(db, &[print], false, now)).unwrap();
    world.run_until(|w| has_loaded(w, new));
    world.write(new, 1);
    world.pass(200);
    assert_up_to_date(&world, &[a, new]);
    assert_eq!(adds(&world, &sync_id(&world, a)), 2);
}

/// The app stops during a recovery, and the person asks for the reset before they give the words
/// again. The reset waits until the device has loaded: signed as soon as the words are there, it
/// would cut every other device off at nothing, and lose all the records.
#[test]
fn a_reset_asked_for_during_a_recovery_waits_until_the_records_are_here() {
    crash::watch_commits();
    let mut asked = 0;
    for commits in 1..12 {
        let mut world = World::new(options());
        let a = world.add('A');
        world.write(a, 3);
        world.create(a);
        world.settle();
        let sent = world.devices[a].records();
        world.lose(a);
        let new = world.add('N');
        world.crash = Some(Crash {
            at: new,
            commits,
            offline: false,
        });
        let identity = PrivateKeys::from_seeds(&world.identity);
        world.start_recovery(new, identity, None);
        world.pass(60);
        world.crash = None;
        let status = world.devices[new].status();
        if !status.is_some_and(|status| status.needs_words) {
            continue;
        }
        let now = world.clock(new);
        let identity = || PrivateKeys::from_seeds(&world.identity);
        let (first, again) = (identity(), identity());
        if host!(world, new, |h, db| h.reset(db, first, &[], false, now)).is_err() {
            // The entry that adds it is not signed: it is no device yet.
            continue;
        }
        asked += 1;
        host!(world, new, |h, db| h.send_reset(db, again, now)).unwrap();
        world.pass(300);
        let status = world.devices[new].status().unwrap();
        assert_eq!(status.change, None, "{status:?}");
        assert_eq!(status.state, State::UpToDate, "{status:?}");
        assert_eq!(status.devices.iter().filter(|d| d.current).count(), 1);
        assert_eq!(world.devices[new].records(), sent, "{commits}");
    }
    assert!(asked > 0, "the words are asked for again");
}
