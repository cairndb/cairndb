//! What a removed device sent before the relay learned of its removal: a device sets aside a
//! fixed amount of it, a few batches in memory at a time, and takes the rest in only once a
//! reset brings the device back (`spec/sync.md` sections 6.6 and 7.6).

use super::*;

const MIB: usize = 1 << 20;
const TEXTS: usize = 7;

/// Device `at` writes 900 KB of one repeated word to each of four records in one transaction.
fn write_repeated(world: &mut World, at: usize, text: usize) {
    let text = format!("{text:03} ").repeat(225_000);
    let db = world.devices[at].db();
    let held = KEYS[..4]
        .iter()
        .map(|key| (key, db.get("items", key).unwrap().is_some()));
    let held: Vec<_> = held.collect();
    db.write(|tx| {
        for (key, is_held) in held {
            let name = ("name".to_owned(), Value::from(text.as_str()));
            if is_held {
                tx.update("items", key, &BTreeMap::from([name]))?;
            } else {
                let id = ("id".to_owned(), Value::from(*key));
                tx.insert("items", &BTreeMap::from([id, name]))?;
            }
        }
        Ok(())
    })
    .unwrap();
    let clock = world.clock(at);
    host!(world, at, |h, db| h.local_writes(db, clock)).unwrap();
}

/// The bytes of transactions device `at` has in its quarantine, read while its app is closed.
fn set_aside(world: &mut World, at: usize) -> usize {
    let device = &mut world.devices[at];
    device.host = None;
    device.db.take().unwrap().close().unwrap();
    let file = rusqlite::Connection::open(world.devices[at].dir.0.join("db.cairn")).unwrap();
    let sql = "SELECT coalesce(sum(length(body)), 0) FROM cairn_quarantine";
    let kept = file.query_row(sql, [], |row| row.get::<_, u32>(0)).unwrap() as usize;
    drop(file);
    world.start_again(at);
    kept
}

#[test]
fn a_removed_devices_work_takes_little_memory_and_disk() {
    let mut opts = options();
    opts.catch_up_memory = 8 * MIB;
    let mut world = World::new(opts);
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();

    // A removes B while offline; B's writes reach the relay first.
    world.lose_network(a);
    let (now, fb) = (world.now, fingerprint(&world, b));
    host!(world, a, |h, db| h.remove_devices(db, &[fb], now)).unwrap();
    for word in 0..TEXTS {
        write_repeated(&mut world, b, word);
        world.pass(15);
    }
    let all = TEXTS * 4 * 900_000;
    world.devices[a].peak = 0;
    world.regain_network(a);
    world.pass(60);
    let status = world.devices[a].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    let peak = world.devices[a].peak;
    let kept = set_aside(&mut world, a);
    println!("of {all} bytes, {kept} set aside, {peak} in memory at the peak");
    assert!(
        (16 * MIB..21 * MIB).contains(&kept),
        "{kept} bytes set aside"
    );
    // The batches of one reply, their copy for the core, and what the core makes of them.
    assert!(peak < 40 * MIB, "{peak} bytes at the peak");

    // Nothing more comes, over restarts either.
    for _ in 0..2 {
        world.traffic.reset();
        world.pass(60);
        let fetched = world.traffic.of(a, Way::Down);
        let fetched = fetched.filter(|(name, _)| *name == "batches");
        assert_eq!(fetched.map(|(_, count)| count.messages).sum::<u64>(), 0);
        assert_eq!(set_aside(&mut world, a), kept);
    }

    // A reset keeps B: A is up to date only once it has every write.
    let identity = PrivateKeys::from_seeds(&world.identity);
    let now = world.now;
    host!(world, a, |h, db| h.reset(db, identity, &[fb], now)).unwrap();
    for _ in 0..60 {
        world.turn();
        let status = world.devices[a].status().unwrap();
        let back = status
            .devices
            .iter()
            .any(|d| d.fingerprint == fb && d.current);
        if back && status.state == State::UpToDate && status.pending_entries == 0 {
            break;
        }
        world.second();
    }
    assert_eq!(world.devices[a].status().unwrap().state, State::UpToDate);
    assert_same_records(&world, &[b, a]);
    assert_eq!(set_aside(&mut world, a), 0);
}
