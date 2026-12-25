//! Files copied to another computer, or a machine copied with all it keeps: no write stays in one
//! copy, and none of another copy is missed, while the app hears that all is well
//! (`spec/storage.md` section 4.5, `spec/sync.md` section 7.9).

use super::crash::{Crash, commits_left, end_after, watch_commits};
use super::own_batch_cutoff::{told_left_out, upload_junk_at};
use super::random_copies::counted;
use super::snapshot_waits::assert_up_to_date;
use super::*;

/// A wrote every record, C has them, and A then made 3 updates offline that are in no batch.
pub(crate) fn three_unsent() -> (World, [usize; 2]) {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.lose_network(a);
    world.write(a, 3);
    (world, [a, c])
}

pub(crate) fn start(world: &mut World, at: usize) {
    world.devices[at].offline = false;
    let now = world.now;
    host!(world, at, |h, db| h.start(db, now)).unwrap();
}

/// How many updates were made, all devices together.
pub(crate) fn made(world: &World) -> i64 {
    world.updates.values().sum()
}

/// Whether device `at` tells its app that all is well, and nothing else.
fn says_all_is_well(world: &World, at: usize) -> bool {
    let status = world.devices[at].status().unwrap();
    status.state == State::UpToDate
        && status.pending_up == 0
        && status.error.is_none()
        && status.notices.is_empty()
}

/// Every update that `at` shows reached `other`, or `at` does not say that all is well.
fn assert_not_silent(world: &World, at: usize, other: usize) {
    let (shows, reached) = (counted(world, at), counted(world, other));
    assert!(
        shows == reached || !says_all_is_well(world, at),
        "{shows} updates show, {reached} reached the others: {:?}",
        world.devices[at].status()
    );
}

/// The file goes to a new computer, whose key store has the keys, before A sent its updates, and
/// A is gone. The new computer does not keep them to itself without a word.
#[test]
fn updates_only_a_copied_file_holds_are_told_of() {
    let (mut world, [a, c]) = three_unsent();
    let b = world.copy(a, 'B');
    world.lose(a);
    start(&mut world, b);
    world.write(b, 1);
    world.pass(60);
    assert_eq!(counted(&world, b), 4);
    assert_not_silent(&world, b, c);
}

/// The same, for a backup put back in place of a file that went on: A's last update is lost, so
/// its record outside the file is ahead.
#[test]
fn updates_only_a_restored_backup_holds_are_told_of() {
    let (mut world, [a, c]) = three_unsent();
    let backup = world.backup(a);
    world.write(a, 1);
    world.restore(a, &backup);
    start(&mut world, a);
    world.pass(60);
    assert_eq!(counted(&world, a), 3);
    assert_not_silent(&world, a, c);
}

/// The notices that say that only `at` holds changes, with how many.
fn only_here(world: &World, at: usize) -> Vec<(Fingerprint, u64)> {
    let status = world.devices[at].status().unwrap();
    let notices = status.notices.into_iter();
    notices
        .filter_map(|notice| match notice {
            Notice::OnlyInThisCopy { device, changes } => Some((device, changes)),
            _ => None,
        })
        .collect()
}

/// The notice counts the updates, names the keys they were made with, and stays when the app
/// clears the notices and after a restart. It goes once the original sends them.
#[test]
fn the_notice_goes_once_the_original_sends_its_updates() {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    start(&mut world, b);
    world.write(b, 1);
    world.pass(60);
    assert_eq!(only_here(&world, b), [(old, 3)]);
    let now = world.clock(b);
    host!(world, b, |h, db| h.clear_notices(db, now)).unwrap();
    assert_eq!(only_here(&world, b), [(old, 3)]);
    world.restart(b);
    world.pass(60);
    assert_eq!(only_here(&world, b), [(old, 3)]);
    start(&mut world, a);
    world.pass(60);
    assert_eq!([a, b, c].map(|at| counted(&world, at)), [4; 3]);
    assert_eq!(only_here(&world, b), []);
}

/// The person then removes the keys of the computer that is gone, on the new one: nothing can
/// count under them any more, so the updates go on under the new computer's keys, once.
#[test]
fn updates_only_a_copied_file_holds_arrive_once_the_old_keys_are_removed() {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    world.lose(a);
    start(&mut world, b);
    world.write(b, 1);
    world.pass(60);
    let now = world.clock(b);
    host!(world, b, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
    world.pass(400);
    assert_eq!((counted(&world, b), counted(&world, c)), (4, 4));
}

/// How the first of two copies that remove the same keys is held up.
#[derive(Clone, Copy, Debug)]
enum HeldUp {
    No,
    /// The relay's answer to its removal is lost.
    AnswerLost,
    /// The app ends before the relay has its removal.
    Restarted,
}

/// The file goes to two new computers and the old one is gone. On both, the person removes the
/// old keys: only one of them sends the updates that only the files hold, whichever removal the
/// relay takes, and also when an answer is lost or the app ends in between.
#[test]
fn of_two_copies_that_remove_the_old_keys_one_moves_the_updates() {
    for held_up in [HeldUp::No, HeldUp::AnswerLost, HeldUp::Restarted] {
        for both_offline in [false, true] {
            two_copies_remove_the_old_keys(held_up, both_offline);
        }
    }
}

fn two_copies_remove_the_old_keys(held_up: HeldUp, both_offline: bool) {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    let d = world.copy(a, 'D');
    world.lose(a);
    for at in [b, d] {
        start(&mut world, at);
        world.write(at, 1);
        world.pass(60);
    }
    // The first to be removed has heard of what the other wrote since.
    world.pass(60);
    if both_offline {
        world.lose_network(b);
        world.lose_network(d);
    }
    if matches!(held_up, HeldUp::AnswerLost) {
        world.lose_answers_of = Some(b);
    }
    for at in [b, d] {
        let now = world.clock(at);
        host!(world, at, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
        if matches!(held_up, HeldUp::Restarted) && at == b {
            world.restart(b);
        }
    }
    world.pass(60);
    world.lose_answers_of = None;
    world.regain_network(b);
    world.regain_network(d);
    world.pass(600);
    let counts = [b, c, d].map(|at| counted(&world, at));
    let notices = [b, d].map(|at| world.devices[at].status().unwrap().notices);
    let all = made(&world);
    assert_eq!(counts, [all; 3], "{held_up:?} {both_offline}: {notices:?}");
}

/// The person was wrong: the old computer comes back after its keys were removed. It learns that it
/// is out, and its updates still count once.
#[test]
fn a_removed_original_that_comes_back_doubles_nothing() {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    start(&mut world, b);
    world.write(b, 1);
    world.pass(60);
    remove(&mut world, b, old);
    start(&mut world, a);
    world.pass(400);
    assert_eq!([b, c].map(|at| counted(&world, at)), [4; 2]);
    let status = world.devices[a].status().unwrap();
    assert!(
        status.notices.contains(&Notice::DeviceRemoved),
        "{status:?}"
    );
}

/// The original sent its updates before its keys were removed: nothing is left to move, and the
/// app is told of nothing.
#[test]
fn updates_the_original_sent_do_not_move() {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    start(&mut world, b);
    start(&mut world, a);
    world.pass(60);
    let keys = fingerprint(&world, b);
    remove(&mut world, b, old);
    assert_eq!([b, c].map(|at| counted(&world, at)), [3; 2]);
    assert_eq!(told_left_out(&world, b, old), 0);
    assert_eq!(fingerprint(&world, b), keys);
}

/// Another device removes the old keys: it cannot know what the files of B hold, and B does not
/// know why they were removed. The updates stay, and B says so.
#[test]
fn updates_stay_when_another_device_removes_the_old_keys() {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    world.lose(a);
    start(&mut world, b);
    world.pass(60);
    remove(&mut world, c, old);
    world.restart(b);
    world.pass(60);
    assert_eq!([b, c].map(|at| counted(&world, at)), [0; 2]);
    assert_eq!(told_left_out(&world, b, old), 1);
}

/// The app ends at each commit from the removal on: the updates arrive once all the same.
#[test]
fn an_app_that_ends_while_updates_move_sends_them_once() {
    watch_commits();
    for commits in 1..60 {
        let (mut world, [a, c]) = three_unsent();
        let old = fingerprint(&world, a);
        let b = world.copy(a, 'B');
        world.lose(a);
        start(&mut world, b);
        world.write(b, 1);
        world.pass(60);
        world.crash = Some(Crash {
            at: b,
            commits,
            offline: false,
        });
        let now = world.clock(b);
        world.arm(b);
        let asked = host!(world, b, |h, db| h.remove_devices(db, &[old], false, now));
        if world.crashed(b) {
            // The person asks again if the app forgot.
            let now = world.clock(b);
            let _ = host!(world, b, |h, db| h.remove_devices(db, &[old], false, now));
        } else {
            asked.unwrap();
        }
        world.pass(400);
        let counts = [b, c].map(|at| counted(&world, at));
        assert_eq!(counts, [4; 2], "ended at commit {commits}");
        if world.crash.is_some() {
            return;
        }
    }
    panic!("moving the updates takes fewer commits");
}

/// The person removes `old` on `at`.
fn remove(world: &mut World, at: usize, old: Fingerprint) {
    let now = world.clock(at);
    host!(world, at, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
    world.pass(400);
}

/// The file is copied before the relay had anything of the new database, and A is gone. The new
/// computer makes the database at the relay, and does not keep what it holds without a word.
#[test]
fn a_file_copied_before_the_first_upload_is_not_silent() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len() + 3);
    world.devices[a].offline = true;
    world.create(a);
    let b = world.copy(a, 'B');
    world.lose(a);
    start(&mut world, b);
    world.pass(60);
    world.pair(b, c, CodeKind::Scanned, false);
    world.pass(60);
    assert_eq!(counted(&world, b), 3);
    assert_not_silent(&world, b, c);
}

/// A machine is copied with all it keeps, and both copies write. The one that finds that it is a
/// copy takes in what the other sent, without a restart.
#[test]
fn a_copied_machine_takes_in_what_the_other_sent() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    let b = world.copy_machine(a, 'B');
    for at in [a, b] {
        start(&mut world, at);
        world.write(at, 1);
        world.pass(60);
    }
    let counts = [counted(&world, a), counted(&world, b)];
    assert_eq!(counts, [2, 2], "{:?}", world.devices[b].status());
}

/// As above, but only one of the copies writes: the other misses nothing, and never says that all
/// is well while it does. So also for two copies on one machine.
#[test]
fn an_idle_copy_takes_in_what_the_other_sent() {
    for is_machine in [true, false] {
        let mut world = World::new(options());
        let a = world.add('A');
        world.write(a, KEYS.len());
        world.create(a);
        world.settle();
        let b = if is_machine {
            world.copy_machine(a, 'B')
        } else {
            world.copy_sharing_record(a, 'B')
        };
        start(&mut world, a);
        start(&mut world, b);
        world.write(b, 1);
        world.pass(60);
        let status = world.devices[a].status();
        assert_eq!(counted(&world, a), 1, "machine {is_machine}: {status:?}");
    }
}

/// Another device puts bytes of its own under the next number of an idle device. They are not
/// signed with that device's keys, so it keeps them.
#[test]
fn bytes_of_another_device_make_no_idle_device_take_new_keys() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let (keys, id) = (fingerprint(&world, a), world.devices[a].db().device_id());
    let next = batches_under(&world, c, id).len() as u64 + 1;
    assert!(upload_junk_at(&mut world, c, id, next));
    world.write(c, 1);
    world.pass(400);
    assert_eq!(fingerprint(&world, a), keys);
    assert_eq!(counted(&world, a), 1);
}

/// A machine is copied with updates that it has not sent, and both copies send them: they count
/// once.
#[test]
fn updates_that_two_copied_machines_send_count_once() {
    let (mut world, [a, c]) = three_unsent();
    let b = world.copy_machine(a, 'B');
    for at in [a, b] {
        start(&mut world, at);
        world.write(at, 1);
        world.pass(60);
    }
    world.restart(b);
    world.pass(60);
    let counts = [a, b, c].map(|at| counted(&world, at));
    assert_eq!(counts, [made(&world); 3]);
}

/// One of two copied machines seals batches that do not arrive, or whose answers do not, while the
/// other one sends more: each batch of the other copy waits until the first number is judged.
#[test]
fn a_copied_machine_whose_batches_have_no_answer_takes_nothing_too_early() {
    for answers in [false, true] {
        let (mut world, [a, c]) = three_unsent();
        let b = world.copy_machine(a, 'B');
        start(&mut world, b);
        if answers {
            world.lose_answers_of = Some(b);
        } else {
            world.lose_batches_of = Some(b);
        }
        world.write(b, 1);
        world.pass(60);
        world.lose_network(b);
        world.lose_batches_of = None;
        world.lose_answers_of = None;
        start(&mut world, a);
        for _ in 0..4 {
            world.write(a, 1);
            world.pass(60);
        }
        world.regain_network(b);
        world.pass(400);
        assert_up_to_date(&world, &[a, b, c]);
        let counts = [a, b, c].map(|at| counted(&world, at));
        assert_eq!(counts, [made(&world); 3], "answers lost: {answers}");
    }
}

/// The app ends at each commit while it makes a database that syncs: when it opens again, the
/// database syncs as made, or not at all and can be made again.
#[test]
fn an_app_that_ends_while_it_makes_the_database_can_go_on() {
    watch_commits();
    for commits in 1..10 {
        let mut world = World::new(options());
        let a = world.add('A');
        world.write(a, 3);
        let identity = PrivateKeys::from_seeds(&world.identity);
        let options = world.options;
        let device = &mut world.devices[a];
        let new = device.new_sync(options);
        end_after(commits);
        let made = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None);
        drop(device.db.take());
        let is_done = commits_left().is_some_and(|left| left > 0);
        drop(made);
        device.db = Some(open(
            &device.dir,
            &device.record,
            device.zeros,
            &device.schemas,
        ));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let resumed = SyncHost::resume(device.db(), options, keys, transport, true);
        match resumed {
            Ok(Some(host)) => world.devices[a].host = Some(host),
            Ok(None) => world.create(a),
            Err(error) => panic!("ended at commit {commits}: {error:?}"),
        }
        start(&mut world, a);
        world.settle();
        if is_done {
            return;
        }
    }
    panic!("making the database takes fewer commits");
}

/// B, a copy on a new computer, takes new keys twice: for what the copied file holds, when the
/// person removes the old keys, while a batch of its own waits; then because another device put
/// bytes of its own under that batch's number. The updates in that batch move from an id that B
/// has moved others from before.
#[test]
fn a_batch_given_up_after_new_keys_moves_too() {
    let (mut world, [a, c]) = three_unsent();
    let old = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    world.lose(a);
    start(&mut world, b);
    world.write(b, 1);
    world.pass(60);
    let id = world.devices[b].db().device_id();
    world.lose_batches_of = Some(b);
    world.write(b, 2);
    world.pass(1);
    let sent = world.devices[b].db().read_sync().unwrap().sent;
    let [batch] = &sent[..] else {
        panic!("one batch waits: {}", sent.len())
    };
    assert_eq!(batch.device, id);
    assert!(upload_junk_at(&mut world, c, id, batch.number));
    // In no batch yet: they move first.
    world.write(b, 1);
    let now = world.clock(b);
    host!(world, b, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
    world.lose_batches_of = None;
    world.pass(900);
    let counts = [b, c].map(|at| counted(&world, at));
    assert_eq!(counts, [made(&world); 2], "{:?}", world.devices[b].status());
}
