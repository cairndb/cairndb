//! The thieves of the random devices test, how people take their devices out, and how a new device
//! takes the database back with the words when a thief removed every other.

use super::after_theft::try_naming_nothing;
use super::random_devices::{RelayList, add, give_words, pick, recover, remove};
use super::random_downloads::Random;
use super::recovery::sync_id;
use super::*;

/// One of the devices is a thief's from some step on: it writes without pause, removes the
/// others and adds devices of the thief's own.
#[derive(Default)]
pub(crate) struct Thieves {
    pub(crate) devices: Vec<usize>,
    /// The one whose own software tries to remove a device as if it had never written anything,
    /// and that device. The relay takes it after ten minutes (6.7).
    names_nothing: Option<(usize, usize)>,
    /// It took one.
    pub(crate) named_nothing: bool,
}

impl Thieves {
    /// What the thieves do before each step.
    pub(crate) fn act(
        &mut self,
        world: &mut World,
        relay: &RelayList,
        joined: &mut Vec<usize>,
        random: &mut Random,
    ) {
        for at in self.devices.clone() {
            if world.devices[at].status().unwrap().state == State::Stopped {
                continue;
            }
            if world.devices[at].offline {
                world.regain_network(at);
            }
            world.write(at, 1);
            let honest: Vec<usize> = relay
                .current(world, joined)
                .into_iter()
                .filter(|other| !self.devices.contains(other))
                .collect();
            match random.below(12) {
                0 if !honest.is_empty() => {
                    let gone = pick(random, &honest);
                    let taken = remove(world, at, gone, true);
                    println!("thief {at} removes {gone}: {taken}");
                }
                1 if self.devices.len() < 3 => {
                    if let Some(new) = add(world, at, None) {
                        println!("thief {at} adds {new}");
                        joined.push(new);
                        self.devices.push(new);
                    }
                }
                2 if self.names_nothing.is_none() && !honest.is_empty() => {
                    self.names_nothing = Some((at, pick(random, &honest)));
                }
                _ => {}
            }
            self.name_nothing(world, relay, at);
        }
    }

    /// The software of the thief `by` tries again, where it does.
    fn name_nothing(&mut self, world: &mut World, relay: &RelayList, by: usize) {
        let Some((thief, gone)) = self.names_nothing else {
            return;
        };
        if thief != by {
            return;
        }
        if !relay.is_current(world, by) || !relay.is_current(world, gone) {
            self.names_nothing = None;
        } else if try_naming_nothing(world, by, own_fingerprint(world, gone).unwrap()) {
            println!("thief {by} removes {gone}, naming nothing");
            self.names_nothing = None;
            self.named_nothing = true;
        }
    }
}

/// The thieves removed every device of the person. A new one recovers with the words, while the
/// thieves' software goes on, and its reset drops them all. The device.
pub(crate) fn take_back(
    world: &mut World,
    relay: &mut RelayList,
    joined: &mut Vec<usize>,
    thieves: &mut Thieves,
    random: &mut Random,
) -> usize {
    let new = (0..10)
        .find_map(|_| recover(world, None))
        .expect("the relay is there");
    println!("{new} recovers");
    joined.push(new);
    let mut asked = false;
    for _ in 0..600 {
        thieves.act(world, relay, joined, random);
        world.pass(5);
        relay.names_nothing = thieves.named_nothing;
        relay.look(world);
        give_words(world);
        let status = world.devices[new].status().unwrap();
        // A thief may remove it before it has loaded: the person starts again.
        if status.state == State::Stopped {
            println!("{new} was removed");
            return take_back(world, relay, joined, thieves, random);
        }
        if status.state == State::Joining {
            continue;
        }
        if !asked {
            asked = reset_keeping_nobody(world, new);
        } else if status.change.is_none() {
            assert_nothing_left_out(world, new, thieves);
            return new;
        }
    }
    panic!("{new}: {:?}", world.devices[new].status());
}

/// The first reset names all that the relay holds of each device of the person's that an add still
/// founds: a thief removed them all.
fn assert_nothing_left_out(world: &World, new: usize, thieves: &Thieves) {
    let id = sync_id(world, new);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let mut list = DeviceList::new(id, identity.public_keys().fingerprint());
    let store = &world.relay.store().inner;
    for entry in store.entries(&id).unwrap() {
        list.receive(&entry.bytes).unwrap();
    }
    let resets = |entry: &&Entry| matches!(entry.body().kind, Kind::Reset { .. });
    if list.entries().filter(resets).count() != 1 {
        return;
    }
    let theirs: Vec<Fingerprint> = thieves
        .devices
        .iter()
        .filter_map(|&at| own_fingerprint(world, at))
        .collect();
    let heads = store.batch_heads(&id).unwrap();
    for (device, ids) in list.state().known_device_ids() {
        for id in ids.iter().filter(|_| !theirs.contains(device)) {
            let head = heads.get(id).copied().unwrap_or(0);
            let named = list.state().cutoffs().get(id).map_or(head, |c| c.number);
            assert!(named == 0 || named >= head, "{named} of {head} batches");
        }
    }
}

fn reset_keeping_nobody(world: &mut World, at: usize) -> bool {
    let clock = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, at, |h, db| h.reset(db, identity, &[], false, clock)).is_ok()
}

/// People take the thieves' devices out, whose software goes on writing all the while. Returns
/// whether an honest device is left: a thief who removes every other first has won until the
/// recovery words can take the database back.
pub(crate) fn remove_thieves(
    world: &mut World,
    relay: &mut RelayList,
    joined: &mut Vec<usize>,
    thieves: &mut Thieves,
    random: &mut Random,
) -> bool {
    for _ in 0..60 {
        relay.names_nothing = thieves.named_nothing;
        relay.look(world);
        let current = relay.current(world, joined);
        let (theirs, honest): (Vec<usize>, Vec<usize>) = current
            .into_iter()
            .partition(|at| thieves.devices.contains(at));
        if honest.is_empty() {
            return false;
        }
        if theirs.is_empty() {
            return true;
        }
        for gone in theirs {
            // Refused while another change of that device's is pending.
            remove(world, pick(random, &honest), gone, random.below(2) == 0);
        }
        give_words(world);
        for _ in 0..10 {
            thieves.act(world, relay, joined, random);
            world.pass(1);
        }
    }
    panic!("a thief stays: {:?}", relay.current(world, joined));
}
