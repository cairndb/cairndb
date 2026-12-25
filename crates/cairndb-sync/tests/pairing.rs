//! Pairing (`spec/sync.md` section 9, `spec/threat-model.md` section 5.14) when it does not go as
//! planned, against the relay's own logic (`cairndb-relay`) over a store in memory: a relay that
//! changes the slots' bodies or sends a device's own commitment back, a relay in the middle of a
//! typed code, a stranger who writes slot 1 first with a scanned code, a wrong typed code, the
//! 10 minutes running out, and either side cancelling. New devices that pair and join, with real
//! databases, are in `tests/protocol.rs`.
//!
//! Device E holds the database (it created it); N is the new device; X is a stranger who saw the
//! code. Messages go in order, every one delivered each second.

#![cfg(not(target_family = "wasm"))]

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr};

use cairndb_crypto::{Key, PrivateKeys, RandomSource, Seeds};
use cairndb_relay::{MemoryStore, Output, Relay as Logic, RelayStore, Settings};
use cairndb_sync::device_list::{DeviceId, Entry, KeyBytes, Kind};
use cairndb_sync::pairing::{
    Answer, Facts, ScannedCode, TypedCode, commitment, device_payload, opening, slot_body,
};
use cairndb_sync::protocol::{
    Action, Body, CodeInput, CodeKind, Connection, DatabaseSync, ErrorCode, Event, Message,
    NewDatabase, Outcome, PairingCode, PairingError, PairingId, PairingUpdate, State, Stored,
    SyncOptions, SyncState, Value,
};
use cairndb_sync::{Error, SendError};

/// The relay's public origin.
const ORIGIN: &str = "https://relay.example.org";

const SYNC_ID: [u8; 16] = [9; 16];
const E: usize = 0;
const N: usize = 1;
const X: usize = 2;
/// Ten minutes and a little more.
const PAIRING_LIFETIME: u64 = 10 * 60 * 1000 + 2_000;

/// `SplitMix64`, seeded.
struct Random(Cell<u64>);

impl RandomSource for Random {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        for chunk in bytes.chunks_mut(8) {
            self.0.set(self.0.get().wrapping_add(0x9e37_79b9_7f4a_7c15));
            let mut z = self.0.get();
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            chunk.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

fn new_keys(random: &Random) -> PrivateKeys {
    PrivateKeys::from_seeds(&Seeds::generate(random).unwrap())
}

/// A hostile relay's change to a reply on its way to a device: the device and the body.
type Rewrite = Box<dyn FnMut(usize, &Body) -> Option<Body>>;

/// A hostile relay's change to a request on its way in, knowing what its store holds: it may
/// change the request, and returns the slots it then puts itself (mailbox, slot, body).
type Tamper = Box<dyn FnMut(&MemoryStore, &mut Body) -> Vec<([u8; 16], u64, Vec<u8>)>>;

/// Messages to devices by place; an empty one says the relay closed the device's connection.
type Out = Vec<(usize, Vec<u8>)>;

/// The relay's own logic (`cairndb-relay`) over a store in memory: each device on its own
/// connection and address, and one more connection of its own, for the slots a hostile relay
/// puts itself.
struct Relay {
    logic: Logic<MemoryStore>,
}

/// The relay's own connection, after the devices'.
const RELAY_ITSELF: u64 = 3;

fn address(at: u64) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, u8::try_from(at).unwrap()))
}

impl Relay {
    fn new(now: u64, random: &impl RandomSource) -> Self {
        // Mailbox requests are not limited here: one test holds 40 pairings at once, each
        // reading its slot every second. The relay's limits have tests of their own.
        let settings = Settings {
            mailbox_requests_per_minute: u32::MAX,
            ..Settings::new(ORIGIN)
        };
        let mut logic = Logic::new(settings, MemoryStore::new());
        logic
            .connect(RELAY_ITSELF, address(RELAY_ITSELF), None, now, random)
            .expect("the relay is open");
        Self { logic }
    }

    /// Device `at` connects: the relay sends a `challenge` at once.
    fn connect(&mut self, at: usize, now: u64, random: &impl RandomSource) -> Out {
        let at = at as u64;
        let outputs = self
            .logic
            .connect(at, address(at), None, now, random)
            .expect("the relay is open");
        to_devices(outputs)
    }

    fn disconnect(&mut self, at: usize, now: u64) {
        self.logic.close(at as u64, now);
    }

    fn receive(&mut self, at: usize, bytes: &[u8], now: u64, random: &impl RandomSource) -> Out {
        to_devices(self.logic.receive(at as u64, bytes, now, random))
    }

    /// The relay puts `body` in a slot itself, as a device would.
    fn put_slot(
        &mut self,
        mailbox: [u8; 16],
        slot: u64,
        body: Vec<u8>,
        now: u64,
        random: &impl RandomSource,
    ) {
        let put = Message::new(
            1,
            Body::MailboxPut {
                mailbox,
                slot,
                body,
            },
        );
        let replies = self.logic.receive(RELAY_ITSELF, &put.encode(), now, random);
        assert!(
            replies.iter().all(|output| matches!(
                output,
                Output::Send { message, .. }
                    if Message::decode(message).is_ok_and(|m| m.body == Body::Ok)
            )),
            "the relay's own put is stored"
        );
    }

    fn store(&self) -> &MemoryStore {
        self.logic.store()
    }
}

fn to_devices(outputs: Vec<Output>) -> Out {
    outputs
        .into_iter()
        .map(|output| match output {
            Output::Send { to, message } => (usize::try_from(to).unwrap(), message),
            Output::Close { connection, .. } => (usize::try_from(connection).unwrap(), Vec::new()),
        })
        .filter(|(to, _)| *to as u64 != RELAY_ITSELF)
        .collect()
}

/// What E keeps of its database, from its actions, to go on after a restart.
#[derive(Default)]
struct Kept {
    entries: Vec<Vec<u8>>,
    grants: Vec<Vec<u8>>,
    created: bool,
    outbox_entries: Vec<Vec<u8>>,
    outbox_grants: Vec<Vec<u8>>,
    paired_adds: Vec<[u8; 32]>,
    report_sequence: u64,
    reports: Vec<Vec<u8>>,
}

/// E, N and X with their connections to the relay. E created the database.
struct Net {
    identity: [u8; 32],
    e_seeds: Seeds,
    kept: Kept,
    random: Random,
    relay: Relay,
    machines: Vec<Connection>,
    links: Vec<bool>,
    up: Vec<VecDeque<Vec<u8>>>,
    down: Vec<VecDeque<Vec<u8>>>,
    updates: Vec<Vec<(PairingId, PairingUpdate)>>,
    /// Databases whose join failed, on each device, with why.
    joins_failed: Vec<Vec<PairingError>>,
    now: u64,
    /// Run on each request before the relay takes it: a hostile relay changing its mailboxes.
    tamper: Option<Tamper>,
    rewrite: Option<Rewrite>,
}

impl Net {
    fn new(seed: u64) -> Self {
        Self::with(seed, SyncOptions::default())
    }

    fn with(seed: u64, options: SyncOptions) -> Self {
        let random = Random(Cell::new(seed));
        let identity = new_keys(&random);
        let id: DeviceId = [0xe0; 16];
        let e_seeds = Seeds::generate(&random).unwrap();
        let sync = DatabaseSync::create(
            NewDatabase {
                sync_id: SYNC_ID,
                identity: &identity,
                device: PrivateKeys::from_seeds(&e_seeds),
                device_ids: vec![id],
                epoch_key: Key::from_bytes([1; 32]),
                admission: None,
            },
            &random,
        )
        .unwrap();
        let mut machines: Vec<Connection> = (0..3)
            .map(|_| Connection::new(ORIGIN, options).unwrap())
            .collect();
        machines[E].add(sync);
        let relay = Relay::new(0, &random);
        let mut net = Self {
            identity: identity.public_keys().fingerprint(),
            e_seeds,
            kept: Kept::default(),
            random,
            relay,
            machines,
            links: vec![false; 3],
            up: vec![VecDeque::new(); 3],
            down: vec![VecDeque::new(); 3],
            updates: vec![Vec::new(); 3],
            joins_failed: vec![Vec::new(); 3],
            now: 1_000,
            tamper: None,
            rewrite: None,
        };
        for at in [E, N, X] {
            net.handle(at, Event::Start);
        }
        net.run(5_000);
        net
    }

    fn handle(&mut self, at: usize, event: Event<'_>) {
        let actions = self.machines[at]
            .handle(event, self.now, &self.random)
            .unwrap();
        self.carry(at, actions);
    }

    fn carry(&mut self, at: usize, actions: Vec<Action>) {
        for action in actions {
            if at == E {
                self.keep(&action);
            }
            match action {
                Action::Connect => {
                    self.links[at] = true;
                    for (to, message) in self.relay.connect(at, self.now, &self.random) {
                        self.down[to].push_back(message);
                    }
                    self.handle(at, Event::Connected);
                }
                Action::Send(bytes) => self.up[at].push_back(bytes),
                Action::Pairing { pairing, update } => self.updates[at].push((pairing, update)),
                Action::JoinFailed { sync_id, error } => {
                    assert_eq!(sync_id, SYNC_ID);
                    self.joins_failed[at].push(error);
                }
                _ => {}
            }
        }
    }

    /// Delivers every message, each second, for `millis`.
    fn run(&mut self, millis: u64) {
        let end = self.now + millis;
        while self.now < end {
            let mut moved = true;
            while moved {
                moved = false;
                for at in [E, N, X] {
                    if let Some(bytes) = self.up[at].pop_front() {
                        moved = true;
                        let mut bytes = bytes;
                        let mut puts = Vec::new();
                        if let Some(tamper) = &mut self.tamper
                            && let Ok(mut message) = Message::decode(&bytes)
                        {
                            puts = tamper(self.relay.store(), &mut message.body);
                            bytes = message.encode();
                        }
                        let replies = self.relay.receive(at, &bytes, self.now, &self.random);
                        for (mailbox, slot, body) in puts {
                            self.relay
                                .put_slot(mailbox, slot, body, self.now, &self.random);
                        }
                        for (to, reply) in replies {
                            if reply.is_empty() {
                                self.close(to);
                                continue;
                            }
                            let reply = self.rewritten(to, reply);
                            self.down[to].push_back(reply);
                        }
                    }
                    if let Some(bytes) = self.down[at].pop_front() {
                        moved = true;
                        self.handle(at, Event::Received(&bytes));
                    }
                }
            }
            self.now += 1_000;
            for at in [E, N, X] {
                if self.machines[at].wakes_at().is_some_and(|t| t <= self.now) {
                    self.handle(at, Event::Timer);
                    // A timer moves its time on: a machine never asks to wake in the past.
                    let wakes_at = self.machines[at].wakes_at();
                    assert!(
                        wakes_at.is_none_or(|t| t > self.now),
                        "{at} wakes at {wakes_at:?}"
                    );
                }
            }
        }
    }

    fn keep(&mut self, action: &Action) {
        let kept = &mut self.kept;
        match action {
            Action::StoreEntry { entry, .. } => kept.entries.push(entry.clone()),
            Action::StoreGrant { grant, .. } => kept.grants.push(grant.clone()),
            Action::Created { .. } => kept.created = true,
            Action::Outbox {
                entries,
                grants,
                paired_adds,
                ..
            } => {
                // Every paired `addDevice` the app keeps is named with it, in the same action.
                for bytes in entries {
                    let entry = Entry::decode(bytes).unwrap();
                    if matches!(entry.body().kind, Kind::AddDevice { .. }) {
                        assert!(paired_adds.contains(&entry.hash()), "an add not named");
                    }
                }
                kept.outbox_entries.clone_from(entries);
                kept.outbox_grants.clone_from(grants);
                kept.paired_adds.clone_from(paired_adds);
            }
            Action::ReportSequence { sequence, .. } => kept.report_sequence = *sequence,
            Action::StoreReport { report, .. } => kept.reports.push(report.clone()),
            _ => {}
        }
    }

    /// E restarts: what was on its way is lost, and its database goes on from what it kept.
    fn restart_e(&mut self) {
        self.links[E] = false;
        self.relay.disconnect(E, self.now);
        self.up[E].clear();
        self.down[E].clear();
        let kept = std::mem::take(&mut self.kept);
        let (outbox_entries, outbox_grants, paired_adds) = (
            kept.outbox_entries.clone(),
            kept.outbox_grants.clone(),
            kept.paired_adds.clone(),
        );
        let stored = Stored {
            sync_id: SYNC_ID,
            identity: self.identity,
            device: PrivateKeys::from_seeds(&self.e_seeds),
            device_ids: vec![[0xe0; 16]],
            entries: kept.entries.clone(),
            grants: kept.grants.clone(),
            batches: Vec::new(),
            version_vector: BTreeMap::new(),
            chains: Vec::new(),
            unacknowledged: Vec::new(),
            state: SyncState {
                created: kept.created,
                paired_adds,
                outbox_entries,
                outbox_grants,
                ..SyncState::default()
            },
            report_sequence: kept.report_sequence,
            reports: kept.reports.clone(),
            previous_device: None,
            excluded: std::collections::BTreeSet::new(),
            snapshots: Vec::new(),
        };
        self.kept = kept;
        self.machines[E] = Connection::new(ORIGIN, SyncOptions::default()).unwrap();
        self.machines[E].add(DatabaseSync::resume(stored).unwrap());
        self.handle(E, Event::Start);
        let held = Event::CoreState {
            sync_id: SYNC_ID,
            version_vector: BTreeMap::new(),
            schema: 1,
            quarantined: 0,
            refused: Vec::new(),
            set_aside: BTreeMap::new(),
            copied: Vec::new(),
            brought: BTreeMap::new(),
        };
        self.handle(E, held);
    }

    /// Device `at` stops syncing (offline, or the app paused): what was on its way is lost.
    fn stop(&mut self, at: usize) {
        self.links[at] = false;
        self.relay.disconnect(at, self.now);
        self.up[at].clear();
        self.down[at].clear();
        self.handle(at, Event::Stop);
    }

    /// Device `at`'s connection closes: what was on its way is lost.
    fn close(&mut self, at: usize) {
        self.links[at] = false;
        self.relay.disconnect(at, self.now);
        self.up[at].clear();
        self.down[at].clear();
        self.handle(at, Event::Closed);
    }

    fn rewritten(&mut self, to: usize, reply: Vec<u8>) -> Vec<u8> {
        let Some(rewrite) = &mut self.rewrite else {
            return reply;
        };
        let message = Message::decode(&reply).unwrap();
        match rewrite(to, &message.body) {
            Some(body) => Message::new(message.request_id, body).encode(),
            None => reply,
        }
    }

    fn start(&mut self, kind: CodeKind) -> (PairingId, PairingCode) {
        let (pairing, code, actions) = self.machines[E]
            .start_pairing(&SYNC_ID, kind, self.now, &self.random)
            .unwrap();
        self.carry(E, actions);
        (pairing, code)
    }

    /// Device `at` reads `code` with new keys.
    fn read(&mut self, at: usize, code: &PairingCode) -> PairingId {
        let keys = new_keys(&self.random);
        let input = match code {
            PairingCode::Scanned(bytes) => CodeInput::Scanned(bytes),
            PairingCode::Typed(text) => CodeInput::Typed(text),
        };
        let (pairing, _, actions) = self.machines[at]
            .pair_with_code(input, keys, self.now, &self.random)
            .unwrap();
        self.carry(at, actions);
        pairing
    }

    fn confirm(&mut self, at: usize, pairing: PairingId) {
        let actions = self.machines[at]
            .confirm_pairing(pairing, self.now, &self.random)
            .unwrap();
        self.carry(at, actions);
    }

    /// The updates of `pairing` on device `at`.
    fn updates(&self, at: usize, pairing: PairingId) -> Vec<&PairingUpdate> {
        self.updates[at]
            .iter()
            .filter(|(id, _)| *id == pairing)
            .map(|(_, update)| update)
            .collect()
    }

    /// The devices of E's list.
    fn devices(&self) -> usize {
        self.machines[E].status(&SYNC_ID).unwrap().devices.len()
    }
}

fn failed(error: PairingError) -> PairingUpdate {
    PairingUpdate::Failed { error, added: None }
}

fn mailbox(code: &PairingCode) -> [u8; 16] {
    match code {
        PairingCode::Scanned(bytes) => ScannedCode::read(bytes).unwrap().mailbox(),
        PairingCode::Typed(text) => TypedCode::read(text).unwrap().mailbox(),
    }
}

/// A body of other keys, with a MAC under a key not from the code: what the relay can make.
fn forged_keys_body(random: &Random, slot: u8) -> Vec<u8> {
    let keys = new_keys(random);
    let payload = device_payload(&KeyBytes::of(keys.public_keys()));
    slot_body(&Key::from_bytes([0x66; 32]), slot, &payload)
}

/// The relay changes the body N puts in slot 1 of a scanned code for one of other keys: E
/// ignores it, asks nothing, and the pairing ends as tampered; N gets no answer.
#[test]
fn a_relay_that_changes_slot_1_of_a_scanned_code_is_ignored() {
    let mut net = Net::new(1);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let id = mailbox(&code);
    let forged = forged_keys_body(&net.random, 1);
    net.tamper = Some(Box::new(move |_: &MemoryStore, request: &mut Body| {
        if let Body::MailboxPut {
            mailbox,
            slot,
            body,
        } = request
            && (*mailbox, *slot) == (id, 1)
        {
            body.clone_from(&forged);
        }
        Vec::new()
    }));
    let on_n = net.read(N, &code);
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(E, on_e), [&failed(PairingError::Tampered)]);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Expired)]);
    assert_eq!(net.devices(), 1);
}

/// The relay changes E's answer in slot 2 of a scanned code: N ignores it and does not join;
/// E added the device it was asked to, and the app may remove it.
#[test]
fn a_relay_that_changes_slot_2_of_a_scanned_code_is_ignored() {
    let mut net = Net::new(2);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let id = mailbox(&code);
    let on_n = net.read(N, &code);
    net.run(5_000);
    let [PairingUpdate::AsksToJoin { fingerprint, .. }] = net.updates(E, on_e)[..] else {
        panic!("N asks to join");
    };
    let fingerprint = *fingerprint;
    // With the code's MAC key the relay cannot make a body: it puts N's own slot 1 there.
    net.tamper = Some(Box::new(move |store: &MemoryStore, request: &mut Body| {
        if let Body::MailboxPut {
            mailbox,
            slot,
            body,
        } = request
            && (*mailbox, *slot) == (id, 2)
            && let Ok(Some(first)) = store.mailbox_slot(&id, 1)
        {
            *body = first;
        }
        Vec::new()
    }));
    net.confirm(E, on_e);
    net.run(PAIRING_LIFETIME);
    assert!(matches!(
        net.updates(E, on_e).last(),
        Some(PairingUpdate::Added { fingerprint: added }) if *added == fingerprint
    ));
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Tampered)]);
    assert!(net.machines[N].status(&SYNC_ID).is_none());
}

/// The relay changes N's opening in slot 3 of a typed code for one of other keys: it does not
/// match N's commitment, so E ignores it and asks nothing.
#[test]
fn a_relay_that_changes_slot_3_of_a_typed_code_is_ignored() {
    let mut net = Net::new(3);
    let (on_e, code) = net.start(CodeKind::Typed);
    let id = mailbox(&code);
    let keys = new_keys(&net.random);
    let forged = opening(&device_payload(&KeyBytes::of(keys.public_keys())), &[7; 32]);
    net.tamper = Some(Box::new(move |_: &MemoryStore, request: &mut Body| {
        if let Body::MailboxPut {
            mailbox,
            slot,
            body,
        } = request
            && (*mailbox, *slot) == (id, 3)
        {
            body.clone_from(&forged);
        }
        Vec::new()
    }));
    let on_n = net.read(N, &code);
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(E, on_e), [&failed(PairingError::Tampered)]);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Expired)]);
    assert_eq!(net.devices(), 1);
}

/// The relay puts N's own commitment in slot 2 of a typed code, before E: N does not take its
/// own commitment for E's, and E finds the slot taken.
#[test]
fn a_relay_that_sends_back_a_typed_codes_own_commitment_is_ignored() {
    let mut net = Net::new(4);
    let (on_e, code) = net.start(CodeKind::Typed);
    let id = mailbox(&code);
    net.tamper = Some(Box::new(
        move |_: &MemoryStore, request: &mut Body| match request {
            Body::MailboxPut {
                mailbox,
                slot: 1,
                body,
            } if *mailbox == id => vec![(id, 2, body.clone())],
            _ => Vec::new(),
        },
    ));
    let on_n = net.read(N, &code);
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(E, on_e), [&failed(PairingError::SlotTaken)]);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Tampered)]);
}

/// A relay in the middle of a typed code: toward N it plays E, with a commitment and an
/// opening of its own facts (another database). E and N show different comparison codes, so
/// the person does not confirm; E adds no one.
#[test]
fn a_relay_in_the_middle_of_a_typed_code_shows_different_comparison_codes() {
    let mut net = Net::new(5);
    let (on_e, code) = net.start(CodeKind::Typed);
    let facts = Facts {
        sync_id: [0x0a; 16],
        identity: [0x0b; 32],
        held: std::collections::BTreeMap::new(),
    }
    .encode();
    let r = [0x0c; 32];
    let (commit, open) = (commitment(&facts, &r), opening(&facts, &r));
    let mut reads = 0;
    net.rewrite = Some(Box::new(move |to, body| match body {
        // N's reads: slot 2, then slot 4, once each holds something.
        Body::MailboxBody { body: Some(_) } if to == N => {
            reads += 1;
            let body = if reads == 1 {
                commit.to_vec()
            } else {
                open.clone()
            };
            Some(Body::MailboxBody { body: Some(body) })
        }
        _ => None,
    }));
    let on_n = net.read(N, &code);
    net.run(10_000);
    let [PairingUpdate::AsksToJoin { comparison, .. }] = net.updates(E, on_e)[..] else {
        panic!("E shows a comparison code");
    };
    let [
        PairingUpdate::Compare {
            comparison: on_n_code,
        },
    ] = net.updates(N, on_n)[..]
    else {
        panic!("N shows a comparison code");
    };
    assert_ne!(comparison.as_deref(), Some(on_n_code.as_str()));
    // The person sees two codes and cancels on both.
    assert_eq!(net.machines[E].cancel_pairing(on_e), Ok(None));
    assert_eq!(net.machines[N].cancel_pairing(on_n), Ok(None));
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.devices(), 1);
    assert!(net.machines[N].status(&SYNC_ID).is_none());
}

/// X saw the scanned code and writes slot 1 first: E shows X's fingerprint, not the one N
/// shows, so the person cancels; N finds slot 1 taken. No one is added.
#[test]
fn a_stranger_who_writes_slot_1_first_shows_another_fingerprint() {
    let mut net = Net::new(6);
    let (on_e, code) = net.start(CodeKind::Scanned);
    net.read(X, &code);
    net.run(2_000);
    let keys = new_keys(&net.random);
    let fingerprint_n = keys.public_keys().fingerprint();
    let PairingCode::Scanned(bytes) = &code else {
        unreachable!()
    };
    let (on_n, shown_n, actions) = net.machines[N]
        .pair_with_code(CodeInput::Scanned(bytes), keys, net.now, &net.random)
        .unwrap();
    net.carry(N, actions);
    assert_eq!(shown_n, fingerprint_n);
    net.run(5_000);
    let [PairingUpdate::AsksToJoin { fingerprint, .. }] = net.updates(E, on_e)[..] else {
        panic!("a device asks to join");
    };
    assert_ne!(*fingerprint, fingerprint_n);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::SlotTaken)]);
    assert_eq!(net.machines[E].cancel_pairing(on_e), Ok(None));
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.devices(), 1);
    assert_eq!(
        net.machines[E]
            .confirm_pairing(on_e, net.now, &net.random)
            .unwrap_err()
            .error,
        SendError::Refused(Error::InvalidValue)
    );
}

/// A typed code mistyped as another valid code meets no one: both sides run out of time. Text
/// that is not a code is refused at once.
#[test]
fn a_wrong_typed_code_meets_no_one() {
    let mut net = Net::new(7);
    let (on_e, code) = net.start(CodeKind::Typed);
    let PairingCode::Typed(text) = &code else {
        unreachable!()
    };
    let last = if text.ends_with('0') { "1" } else { "0" };
    let wrong = PairingCode::Typed(format!("{}{last}", &text[..11]));
    let on_n = net.read(N, &wrong);
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(E, on_e), [&failed(PairingError::Expired)]);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Expired)]);
    for bad in ["", "QXV7CKEDEM8", "QXV7CKEDEM8U"] {
        let keys = new_keys(&net.random);
        let refused = net.machines[N]
            .pair_with_code(CodeInput::Typed(bad), keys, net.now, &net.random)
            .unwrap_err();
        assert_eq!(refused, SendError::Refused(Error::InvalidValue), "{bad}");
    }
}

/// With a typed code, N cancels after the comparison: it never joins. E, whose person cancels
/// too, adds no one. With a scanned code, E cancels when asked: N runs out of time.
#[test]
fn either_side_may_cancel() {
    let mut net = Net::new(8);
    let (on_e, code) = net.start(CodeKind::Typed);
    let on_n = net.read(N, &code);
    net.run(10_000);
    assert_eq!(net.updates(N, on_n).len(), 1, "N shows the comparison code");
    assert_eq!(net.machines[N].cancel_pairing(on_n), Ok(None));
    assert_eq!(
        net.machines[N].cancel_pairing(on_n),
        Err(Error::InvalidValue)
    );
    assert_eq!(net.machines[E].cancel_pairing(on_e), Ok(None));
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(N, on_n).len(), 1);
    assert_eq!(net.updates(E, on_e).len(), 1);
    assert!(net.machines[N].status(&SYNC_ID).is_none());
    assert_eq!(net.devices(), 1);

    let (on_e, code) = net.start(CodeKind::Scanned);
    let on_n = net.read(N, &code);
    net.run(5_000);
    assert_eq!(net.updates(E, on_e).len(), 1, "N asks to join");
    assert_eq!(net.machines[E].cancel_pairing(on_e), Ok(None));
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Expired)]);
    assert_eq!(net.devices(), 1);
}

/// A pairing no one confirms ends after 10 minutes. One that is not waiting for a confirmation
/// cannot be confirmed, nor can a scanned code on the new device; a code is made only for a
/// database the connection syncs.
#[test]
fn a_pairing_no_one_confirms_runs_out_of_time() {
    let mut net = Net::new(9);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let refused = SendError::Refused(Error::InvalidValue);
    let error = |net: &mut Net, at: usize, pairing| {
        net.machines[at]
            .confirm_pairing(pairing, net.now, &net.random)
            .unwrap_err()
            .error
    };
    assert_eq!(error(&mut net, E, on_e), refused);
    let on_n = net.read(N, &code);
    net.run(1_000);
    assert_eq!(error(&mut net, N, on_n), refused);
    assert_eq!(net.machines[N].cancel_pairing(on_n), Ok(None));
    net.run(PAIRING_LIFETIME);
    let updates = net.updates(E, on_e);
    assert!(matches!(updates[..], [PairingUpdate::AsksToJoin { .. }, _]));
    assert_eq!(updates[1], &failed(PairingError::Expired));
    assert_eq!(net.devices(), 1);
    assert_eq!(
        net.machines[E]
            .start_pairing(&[1; 16], CodeKind::Typed, net.now, &net.random)
            .unwrap_err(),
        refused
    );
}

/// X saw the scanned code and answers in slot 2 before E, naming an entry that adds no one: N
/// joins, but the list never holds that entry, so it stays joining, asking again, and says
/// `notDevice`. Once 10 minutes after the pairing's end passed, the next list the relay
/// serves without N's add ends the join, and the connection drops the database. E, which added N, finds slot 2 taken and says which device it added.
#[test]
fn a_stranger_who_answers_first_makes_the_join_fail() {
    let mut net = Net::new(10);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let on_n = net.read(N, &code);
    net.run(5_000);
    let [PairingUpdate::AsksToJoin { fingerprint, .. }] = net.updates(E, on_e)[..] else {
        panic!("N asks to join");
    };
    let fingerprint = *fingerprint;
    let PairingCode::Scanned(bytes) = &code else {
        unreachable!()
    };
    let read = ScannedCode::read(bytes).unwrap();
    let answer = Answer {
        add_entry: [5; 32],
        held: std::collections::BTreeMap::new(),
    };
    let forged = slot_body(&read.mac_key(), 2, &answer.encode());
    net.relay
        .put_slot(read.mailbox(), 2, forged, net.now, &net.random);
    net.confirm(E, on_e);
    net.run(10_000);
    assert_eq!(
        net.updates(E, on_e).last(),
        Some(&&PairingUpdate::Failed {
            error: PairingError::SlotTaken,
            added: Some(fingerprint),
        })
    );
    assert!(matches!(
        net.updates(N, on_n)[..],
        [PairingUpdate::Joining { .. }]
    ));
    let status = net.machines[N].status(&SYNC_ID).unwrap();
    assert_eq!(status.state, State::Joining);
    assert_eq!(status.error.map(|e| e.name), Some("notDevice"));
    net.run(PAIRING_LIFETIME);
    let status = net.machines[N].status(&SYNC_ID).unwrap();
    assert_eq!(status.state, State::Joining);
    let error = status.error.unwrap();
    assert_eq!(error.name, "notDevice");
    assert!(error.retry_at.is_some_and(|at| at <= net.now + 60_000));
    assert_eq!(net.joins_failed[N], []);
    // Past the time to be added; the relay's next full list, at most a minute on, ends it.
    net.run(PAIRING_LIFETIME + 60_000);
    assert_eq!(net.joins_failed[N], [PairingError::NotAdded]);
    assert_eq!(PairingError::NotAdded.name(), "pairingFailed");
    assert_eq!(PairingError::NotAdded.reason(), "notAdded");
    assert!(net.machines[N].status(&SYNC_ID).is_none());
    net.run(5_000);
    assert_eq!(net.joins_failed[N].len(), 1);
}

/// A pairing lasts `pairingLifetime`; a joined device has 10 minutes after the pairing's end to
/// be added, whatever its lifetime, as its partner's may be longer.
#[test]
fn a_pairing_lasts_its_lifetime() {
    let mut options = SyncOptions::default();
    options.pairing_lifetime = 120_000;
    let mut net = Net::with(14, options);
    let (on_e, _) = net.start(CodeKind::Scanned);
    net.run(119_000);
    assert_eq!(net.updates(E, on_e).len(), 0);
    net.run(2_000);
    assert_eq!(net.updates(E, on_e), [&failed(PairingError::Expired)]);

    let (on_e, code) = net.start(CodeKind::Scanned);
    let started = net.now;
    let on_n = net.read(N, &code);
    net.run(5_000);
    net.confirm(E, on_e);
    net.run(10_000);
    let [PairingUpdate::Joining { added_before, .. }] = net.updates(N, on_n)[..] else {
        panic!("N joins");
    };
    assert_eq!(*added_before, Some(started + 120_000 + 600_000));
}

/// E confirms a scanned code and cancels before slot 2 is written: the device it added is
/// given back, for the app to offer to remove it.
#[test]
fn cancelling_after_adding_gives_the_added_device() {
    let mut net = Net::new(11);
    let (on_e, code) = net.start(CodeKind::Scanned);
    net.read(N, &code);
    net.run(5_000);
    let [PairingUpdate::AsksToJoin { fingerprint, .. }] = net.updates(E, on_e)[..] else {
        panic!("N asks to join");
    };
    let fingerprint = *fingerprint;
    net.confirm(E, on_e);
    assert_eq!(net.machines[E].cancel_pairing(on_e), Ok(Some(fingerprint)));
    assert_eq!(net.devices(), 2);
}

/// A pairing whose 10 minutes passed cannot be confirmed, even before the timer ends it.
#[test]
fn a_pairing_out_of_time_cannot_be_confirmed() {
    let mut net = Net::new(12);
    let (on_e, code) = net.start(CodeKind::Scanned);
    net.read(N, &code);
    net.run(5_000);
    assert_eq!(net.updates(E, on_e).len(), 1, "N asks to join");
    let late = net.now + PAIRING_LIFETIME;
    let refused = net.machines[E]
        .confirm_pairing(on_e, late, &net.random)
        .unwrap_err();
    assert_eq!(refused.error, SendError::Refused(Error::InvalidValue));
    assert_eq!(net.devices(), 1);
}

/// The relay refuses E's `addDevice` of N: E's pairing fails, with no device added, and puts
/// nothing in slot 2; N gets no answer.
#[test]
fn a_refused_add_makes_the_pairing_fail() {
    let mut net = Net::new(13);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let on_n = net.read(N, &code);
    net.run(5_000);
    assert_eq!(net.updates(E, on_e).len(), 1, "N asks to join");
    net.rewrite = Some(Box::new(|to, body| match body {
        Body::Results { results } if to == E => Some(Body::Results {
            results: results
                .iter()
                .map(|_| Outcome {
                    code: ErrorCode::InvalidEntry.code(),
                    value: Value::Null,
                })
                .collect(),
        }),
        _ => None,
    }));
    net.confirm(E, on_e);
    net.run(10_000);
    assert_eq!(
        net.updates(E, on_e).last(),
        Some(&&failed(PairingError::AddRefused))
    );
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Expired)]);
}

/// The relay answers a mailbox read with an error: one to retry waits the time it gives, and
/// the pairing goes on; one to report ends it.
#[test]
fn a_relay_error_is_retried_or_ends_the_pairing() {
    let mut net = Net::new(14);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let mut limited = 0;
    net.rewrite = Some(Box::new(move |to, body| match body {
        Body::MailboxBody { .. } if to == E && limited < 3 => {
            limited += 1;
            Some(Body::Error {
                code: ErrorCode::RateLimited.code(),
                value: Value::Uint(5_000),
            })
        }
        _ => None,
    }));
    net.read(N, &code);
    net.run(30_000);
    assert!(matches!(
        net.updates(E, on_e)[..],
        [PairingUpdate::AsksToJoin { .. }]
    ));

    let (on_e, code) = net.start(CodeKind::Typed);
    net.rewrite = Some(Box::new(|to, body| match body {
        Body::MailboxBody { .. } if to == E => Some(Body::Error {
            code: ErrorCode::BadSignature.code(),
            value: Value::Null,
        }),
        _ => None,
    }));
    net.read(N, &code);
    net.run(5_000);
    assert_eq!(
        net.updates(E, on_e),
        [&failed(PairingError::Relay(ErrorCode::BadSignature))]
    );
}

/// N's connection closes in the middle of a typed pairing, with its requests on their way: it
/// connects again, sends them again, and the pairing ends as usual.
#[test]
fn a_pairing_goes_on_after_a_reconnect() {
    let mut net = Net::new(15);
    let (on_e, code) = net.start(CodeKind::Typed);
    let on_n = net.read(N, &code);
    net.close(N);
    net.run(3_000);
    net.close(N);
    net.run(60_000);
    let [PairingUpdate::AsksToJoin { comparison, .. }] = net.updates(E, on_e)[..] else {
        panic!("E shows a comparison code");
    };
    let [
        PairingUpdate::Compare {
            comparison: on_n_code,
        },
    ] = net.updates(N, on_n)[..]
    else {
        panic!("N shows a comparison code");
    };
    assert_eq!(comparison.as_deref(), Some(on_n_code.as_str()));
    net.confirm(N, on_n);
    net.confirm(E, on_e);
    net.run(10_000);
    assert!(matches!(
        net.updates(E, on_e).last(),
        Some(PairingUpdate::Added { .. })
    ));
    assert!(matches!(
        net.updates(N, on_n).last(),
        Some(PairingUpdate::Joining { .. })
    ));
}

/// E restarts after its person confirmed, before the relay stored the `addDevice`: the pairing
/// is lost, but the `addDevice` is still sent from the outbox, and once the relay stores it the
/// app hears which device was added. N, which never got slot 2, runs out of time.
#[test]
fn a_restart_before_the_add_is_stored_names_the_added_device() {
    let mut net = Net::new(16);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let on_n = net.read(N, &code);
    net.run(5_000);
    let [PairingUpdate::AsksToJoin { fingerprint, .. }] = net.updates(E, on_e)[..] else {
        panic!("N asks to join");
    };
    let fingerprint = *fingerprint;
    net.confirm(E, on_e);
    assert_eq!(
        net.kept.paired_adds.len(),
        1,
        "the add is kept as a paired add"
    );
    net.restart_e();
    net.updates[E].clear();
    net.run(10_000);
    let reported: Vec<_> = net.updates[E].iter().map(|(_, update)| update).collect();
    assert_eq!(
        reported,
        [&PairingUpdate::Failed {
            error: PairingError::Interrupted,
            added: Some(fingerprint),
        }]
    );
    assert_eq!(net.devices(), 2);
    assert_eq!(net.kept.paired_adds, Vec::<[u8; 32]>::new());
    net.run(PAIRING_LIFETIME);
    assert_eq!(net.updates(N, on_n), [&failed(PairingError::Expired)]);
}

/// N joins, then is offline for longer than the time to be added. Its keys are not dropped on
/// the clock alone: once back, it finds the entry adding it, and joins.
#[test]
fn a_new_device_offline_past_the_time_to_be_added_still_joins() {
    let mut net = Net::new(17);
    let (on_e, code) = net.start(CodeKind::Scanned);
    let on_n = net.read(N, &code);
    net.run(5_000);
    assert_eq!(net.updates(E, on_e).len(), 1, "N asks to join");
    net.confirm(E, on_e);
    while !matches!(
        net.updates(N, on_n).last(),
        Some(PairingUpdate::Joining { .. })
    ) {
        net.run(1_000);
    }
    net.stop(N);
    net.run(3 * PAIRING_LIFETIME);
    assert_eq!(net.machines[N].wakes_at(), None);
    net.handle(N, Event::Start);
    net.run(30_000);
    assert_eq!(net.joins_failed[N], []);
    let status = net.machines[N].status(&SYNC_ID).unwrap();
    assert_ne!(status.state, State::Joining);
    assert_eq!(status.error, None);
}

/// A mailbox body over 16 KiB is refused when the message is read, before the pairing sees it.
#[test]
fn a_mailbox_body_over_16_kib_is_refused() {
    let limit = cairndb_sync::protocol::MAX_MAILBOX_BYTES;
    let message = |len: usize| {
        let body = Body::MailboxBody {
            body: Some(vec![0; len]),
        };
        Message::decode(&Message::new(7, body).encode())
    };
    assert!(message(limit).is_ok());
    assert_eq!(message(limit + 1).unwrap_err(), Error::TooLarge);
}

/// The mailbox requests in `at`'s outgoing queue, not delivered yet.
fn mailbox_requests(net: &Net, at: usize) -> usize {
    net.up[at]
        .iter()
        .filter(|bytes| {
            let body = Message::decode(bytes).unwrap().body;
            matches!(body, Body::MailboxGet { .. } | Body::MailboxPut { .. })
        })
        .count()
}

/// A pairing cancelled while its request is in flight: the reply that comes after is ignored,
/// and nothing more is asked. On E, a code cancelled before N reads it meets no one; on N, a
/// put cancelled on its way still reaches the relay, but N never goes on.
#[test]
fn a_cancel_while_a_request_is_in_flight() {
    let mut net = Net::new(21);
    let (on_e, code) = net.start(CodeKind::Scanned);
    assert_eq!(mailbox_requests(&net, E), 1, "E reads slot 1");
    assert_eq!(net.machines[E].cancel_pairing(on_e), Ok(None));
    let on_n = net.read(N, &code);
    assert_eq!(mailbox_requests(&net, N), 1, "N puts slot 1");
    assert_eq!(net.machines[N].cancel_pairing(on_n), Ok(None));
    net.run(30_000);
    assert_eq!(net.updates(E, on_e), Vec::<&PairingUpdate>::new());
    assert_eq!(net.updates(N, on_n), Vec::<&PairingUpdate>::new());
    for at in [E, N] {
        assert_eq!(mailbox_requests(&net, at), 0, "{at} asks nothing more");
    }
    assert!(
        net.machines[N].status(&SYNC_ID).is_none(),
        "N does not join"
    );
    assert_eq!(net.devices(), 1);
    // The connections still work: a new pairing goes through.
    let (on_e, code) = net.start(CodeKind::Scanned);
    let on_n = net.read(N, &code);
    net.run(5_000);
    assert_eq!(net.updates(E, on_e).len(), 1, "N asks to join");
    net.confirm(E, on_e);
    net.run(10_000);
    assert!(matches!(
        net.updates(N, on_n)[..],
        [PairingUpdate::Joining { .. }]
    ));
}

/// With more pairings than the 32 requests a connection may have waiting, the others wait for
/// room, and the replies that free it send them: every pairing goes on.
#[test]
fn pairings_wait_for_room_among_the_32_requests() {
    let mut net = Net::new(22);
    let codes: Vec<(PairingId, PairingCode)> =
        (0..40).map(|_| net.start(CodeKind::Scanned)).collect();
    assert_eq!(
        mailbox_requests(&net, E),
        32,
        "no more than 32 requests wait for replies"
    );
    assert!(
        net.machines[E].wakes_at().is_some(),
        "the connection's own timers still run"
    );
    net.run(5_000);
    // The last pairing started read its slot too: N reads its code and asks to join.
    let (on_e, code) = &codes[39];
    let on_n = net.read(N, code);
    net.run(10_000);
    assert_eq!(net.updates(E, *on_e).len(), 1, "N asks to join");
    net.confirm(E, *on_e);
    net.run(10_000);
    assert!(matches!(
        net.updates(N, on_n)[..],
        [PairingUpdate::Joining { .. }]
    ));
    for (other, _) in &codes[..39] {
        assert_eq!(net.updates(E, *other), Vec::<&PairingUpdate>::new());
    }
}
