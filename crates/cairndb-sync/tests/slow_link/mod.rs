//! A device on a slow link: every message to and from it takes as long as its length at the
//! link's rate, one after another each way, as a WebSocket delivers them. Time is simulated:
//! it moves to the next thing that happens.

use std::cell::Cell;
use std::collections::BTreeMap;

use cairndb_core::Value;
use cairndb_sync::protocol::Event;

use super::{KEYS, Random, SYNC_ID, World, records, world};

/// 30 KB/s: a poor mobile connection, above the 16 KiB/s the reference relay's limits allow.
const RATE: u64 = 30_000;
const MIB: usize = 1 << 20;
const MINUTE: u64 = 60_000;

/// A message on its way over a slow link, and when the last of it arrives.
type Moving = Option<(Vec<u8>, u64)>;

impl World<'_> {
    /// Device `at` writes one transaction with a text of `size` bytes in each of `records`
    /// records, sealed as a batch of its own.
    fn write_large(&mut self, at: usize, records: usize, size: usize) {
        let text = format!("{:08x}", self.random.below(1 << 32)).repeat(size / 8);
        let db = &mut self.devices[at].db;
        let exists = KEYS.map(|key| db.get("items", key).unwrap().is_some());
        db.write(|tx| {
            for (key, exists) in KEYS.into_iter().zip(exists).take(records) {
                let mut fields = BTreeMap::from([("name".to_owned(), Value::from(text.clone()))]);
                if exists {
                    tx.update("items", key, &fields)?;
                } else {
                    fields.insert("id".to_owned(), Value::from(key));
                    tx.insert("items", &fields)?;
                }
            }
            Ok(())
        })
        .unwrap();
        self.hand_own(at);
        self.handle(at, Event::Flush { sync_id: SYNC_ID });
    }

    /// Runs until `done`, with device `slow` on a link of `RATE` and the others on a fast one.
    /// Returns the time it took and how many connections `slow` opened.
    fn run_slow(&mut self, slow: usize, done: impl Fn(&Self) -> bool) -> (u64, u32) {
        let start = self.now;
        let mut opened = 0;
        let (mut up, mut down): (Moving, Moving) = (None, None);
        let mut turns = 0;
        while !done(self) {
            turns += 1;
            assert!(turns < 20_000, "a machine asks to be woken again and again");
            assert!(self.now < start + 120 * MINUTE, "never caught up");
            // What was on its way over a connection that closed is lost.
            if self.devices[slow].link != Some(true) {
                (up, down) = (None, None);
            }
            for at in 0..self.devices.len() {
                if self.devices[at].link == Some(false) && !self.devices[at].offline {
                    self.devices[at].link = Some(true);
                    for (to, message) in self.relay.connect(at, self.now, self.random) {
                        self.devices[to].down.push_back(message);
                    }
                    if at == slow {
                        opened += 1;
                    }
                    self.handle(at, Event::Connected);
                }
            }
            if self.deliver_fast(slow) {
                continue;
            }
            let now = self.now;
            let start_moving = |bytes: Vec<u8>| {
                let time = (bytes.len() as u64 * 1_000).div_ceil(RATE);
                (bytes, now + time)
            };
            let device = &mut self.devices[slow];
            if up.is_none() {
                up = device.up.pop_front().map(start_moving);
            }
            if down.is_none() {
                down = device.down.pop_front().map(start_moving);
            }
            let timers = self.devices.iter().filter_map(|d| d.machine.wakes_at());
            let moving = [&up, &down].into_iter().flatten().map(|(_, at)| *at);
            // The relay's own timers run at least once a second.
            let next = timers.chain(moving).min().unwrap_or(u64::MAX);
            self.now = next.clamp(self.now, self.now + 1_000);
            if let Some((bytes, _)) = up.take_if(|(_, at)| *at <= self.now) {
                for (to, reply) in self.relay.receive(slow, &bytes, self.now, self.random) {
                    self.devices[to].down.push_back(reply);
                }
            }
            if let Some((bytes, _)) = down.take_if(|(_, at)| *at <= self.now) {
                self.deliver(slow, &bytes);
            }
            // The relay's program says so for a message that arrives this steadily.
            if up.is_some() {
                self.relay.still_there(slow, self.now);
            }
            self.timers();
        }
        (self.now - start, opened)
    }

    /// One message each way for every device but `slow`; whether there was any.
    fn deliver_fast(&mut self, slow: usize) -> bool {
        let mut moved = false;
        for at in (0..self.devices.len()).filter(|&at| at != slow) {
            if let Some(bytes) = self.devices[at].up.pop_front() {
                moved = true;
                for (to, reply) in self.relay.receive(at, &bytes, self.now, self.random) {
                    self.devices[to].down.push_back(reply);
                }
            }
            if let Some(bytes) = self.devices[at].down.pop_front() {
                moved = true;
                self.deliver(at, &bytes);
            }
        }
        moved
    }
}

/// A device far behind catches up at 30 KB/s, one batch of more than 4 MiB included, which
/// takes longer than `deadAfter` and `replyTimeout` by itself.
#[test]
fn a_device_far_behind_catches_up_on_a_slow_link() {
    let random = Random(Cell::new(0x510_11e4));
    let (mut world, _) = world(3, &random);
    world.go_offline(1);
    for records in [1, 1, 1, 1, 1, 1, 4, 1] {
        world.write_large(0, records, MIB - 8_192);
        world.settle();
    }
    world.go_online(1);
    let (time, opened) = world.run_slow(1, |world| {
        records(&world.devices[1].db) == records(&world.devices[0].db)
    });
    // 11 MiB take 6 and a half minutes; the rest was cut off while the device found its pace.
    assert!(time < 18 * MINUTE, "{time} ms");
    assert!(opened <= 8, "{opened} connections");
}

/// Own changes made offline reach the relay over a link of 30 KB/s, one batch of more than 3 MiB
/// included.
#[test]
fn a_device_with_much_to_send_gets_it_out_on_a_slow_link() {
    let random = Random(Cell::new(0x510_11e5));
    let (mut world, _) = world(4, &random);
    world.go_offline(1);
    for records in [1, 1, 1, 3, 1, 1] {
        world.write_large(1, records, MIB - 8_192);
    }
    world.go_online(1);
    let (time, opened) = world.run_slow(1, |world| {
        records(&world.devices[1].db) == records(&world.devices[0].db)
    });
    assert!(time < 12 * MINUTE, "{time} ms");
    assert!(opened <= 6, "{opened} connections");
}
