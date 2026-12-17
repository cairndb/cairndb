//! A relay in memory, for the pairing tests, which change its mailboxes as a hostile relay
//! would, and for the protocol test's two tests of a reset that keeps a removed device (its
//! others run through the relay's own logic, `cairndb-relay`): one database,
//! the relay's rules that the tests need (`spec/sync.md` sections 7.1, 7.2, 8.1, 10.2 and 5.2),
//! and pushes of `heads`. It is not the relay server; it checks logins (of devices and of the
//! identity), entries, batch numbers and report sequences, not quotas, rate limits, cut-offs or
//! the race window: so a removed device's late batches reach the others, which set them aside.
//! It holds pairing mailboxes (9.3), write-once slots, without their 10-minute life: the tests
//! keep time themselves.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_crypto::{GrantHeader, RandomSource};
use cairndb_sync::batch::Header;
use cairndb_sync::device_list::{DeviceId, DeviceList, Entry, Fingerprint, Hash, SyncId};
use cairndb_sync::protocol::{
    Body, DatabaseHeads, ErrorCode, Message, Outcome, Value, check_login,
};
use cairndb_sync::report::ReportHeader;
use sha2::{Digest, Sha256};

/// The relay's public origin.
pub const ORIGIN: &str = "https://relay.example.org";

/// One device's connection: the nonce it may log in with, and who logged in.
#[derive(Default)]
struct Session {
    nonce: Option<[u8; 32]>,
    signer: Option<Fingerprint>,
    /// Logged in as the identity: only entries may be sent and fetched (7.1).
    identity: bool,
}

/// The database the relay holds.
struct Stored {
    sync_id: SyncId,
    list: DeviceList,
    /// Entries in the order they were stored, so parents come first, with their parents.
    entries: Vec<(Hash, Vec<u8>, Vec<Hash>)>,
    grants: Vec<Vec<u8>>,
    batches: BTreeMap<(DeviceId, u64), Vec<u8>>,
    /// The report with the highest sequence of each device, and how many were stored.
    reports: BTreeMap<Fingerprint, (u64, Vec<u8>)>,
    report_count: u64,
}

pub struct Relay {
    sessions: Vec<Option<Session>>,
    database: Option<Stored>,
    /// Pairing mailboxes, by id: each slot's body. A test may change them, as a hostile relay
    /// would.
    pub mailboxes: BTreeMap<[u8; 16], BTreeMap<u64, Vec<u8>>>,
}

type Out = Vec<(usize, Vec<u8>)>;

impl Relay {
    pub fn new(devices: usize) -> Self {
        Self {
            sessions: (0..devices).map(|_| None).collect(),
            database: None,
            mailboxes: BTreeMap::new(),
        }
    }

    /// Device `at` connects: the relay sends a `challenge` at once.
    pub fn connect(&mut self, at: usize, random: &impl RandomSource) -> Out {
        let nonce = nonce(random);
        self.sessions[at] = Some(Session {
            nonce: Some(nonce),
            signer: None,
            identity: false,
        });
        let challenge = Body::Challenge { version: 1, nonce };
        vec![(at, Message::new(0, challenge).encode())]
    }

    /// Room for one more device's connection; returns its place.
    pub fn add_device(&mut self) -> usize {
        self.sessions.push(None);
        self.sessions.len() - 1
    }

    pub fn disconnect(&mut self, at: usize) {
        self.sessions[at] = None;
    }

    /// A message from device `at`: the reply to it, and `heads` pushed to the others if it
    /// changed what the relay holds.
    pub fn receive(&mut self, at: usize, bytes: &[u8], random: &impl RandomSource) -> Out {
        if self.sessions[at].is_none() {
            return Vec::new();
        }
        let Ok(Message { request_id, body }) = Message::decode(bytes) else {
            return vec![(at, error(0, ErrorCode::Malformed, Value::Null))];
        };
        // A pong answers the relay's own ping: nothing goes back.
        if body == Body::Pong {
            return Vec::new();
        }
        // Now and then a request of the exchange is refused for a while, as a busy relay does.
        let logged_in = self.sessions[at]
            .as_ref()
            .is_some_and(|s| s.signer.is_some());
        let mut roll = [0];
        random.fill_random(&mut roll).ok();
        if logged_in
            && roll[0] < 16
            && matches!(
                body,
                Body::AppendEntries { .. }
                    | Body::PutBatches { .. }
                    | Body::FetchBatches { .. }
                    | Body::FetchEntries { .. }
            )
        {
            let wait = Value::Uint(500);
            return vec![(at, error(request_id, ErrorCode::RateLimited, wait))];
        }
        let (reply, changed) = self.answer(at, body, random);
        let mut out = vec![(at, Message::new(request_id, reply).encode())];
        if changed && let Some(stored) = &self.database {
            let push = Message::new(
                0,
                Body::Heads {
                    databases: vec![heads(stored)],
                },
            )
            .encode();
            for (other, session) in self.sessions.iter().enumerate() {
                if other != at && session.as_ref().is_some_and(|s| s.signer.is_some()) {
                    out.push((other, push.clone()));
                }
            }
        }
        out
    }

    fn answer(&mut self, at: usize, body: Body, random: &impl RandomSource) -> (Body, bool) {
        let session = self.sessions[at].as_mut().expect("connected");
        match body {
            Body::GetChallenge => {
                let nonce = nonce(random);
                session.nonce = Some(nonce);
                (Body::Challenge { version: 1, nonce }, false)
            }
            Body::Ping => (Body::Pong, false),
            Body::CreateDatabase {
                sync_id,
                entry,
                grants,
                ..
            } => {
                if self.database.is_some() {
                    return (refusal(ErrorCode::DatabaseExists), false);
                }
                let Ok(create) = Entry::decode(&entry) else {
                    return (refusal(ErrorCode::InvalidEntry), false);
                };
                let mut list = DeviceList::new(sync_id, create.body().signer);
                if list.receive(&entry).is_err() {
                    return (refusal(ErrorCode::InvalidEntry), false);
                }
                self.database = Some(Stored {
                    sync_id,
                    list,
                    entries: vec![(create.hash(), entry, Vec::new())],
                    grants,
                    batches: BTreeMap::new(),
                    reports: BTreeMap::new(),
                    report_count: 0,
                });
                (Body::Ok, true)
            }
            Body::Login { .. } => login(session, self.database.as_ref(), &body, random),
            // Mailbox requests need no login (9.3).
            Body::MailboxPut {
                mailbox,
                slot,
                body,
            } => {
                let slots = self.mailboxes.entry(mailbox).or_default();
                match slots.get(&slot) {
                    Some(held) if *held != body => (refusal(ErrorCode::SlotTaken), false),
                    Some(_) => (Body::Ok, false),
                    None => {
                        slots.insert(slot, body);
                        (Body::Ok, false)
                    }
                }
            }
            Body::MailboxGet { mailbox, slot } => {
                let body = self
                    .mailboxes
                    .get(&mailbox)
                    .and_then(|slots| slots.get(&slot))
                    .cloned();
                (Body::MailboxBody { body }, false)
            }
            other => {
                let Some(signer) = session.signer else {
                    return (refusal(ErrorCode::Unauthenticated), false);
                };
                let allowed = matches!(
                    other,
                    Body::AppendEntries { .. }
                        | Body::FetchEntries { .. }
                        | Body::FetchBatches { .. }
                );
                if session.identity && !allowed {
                    return (refusal(ErrorCode::NotDevice), false);
                }
                let stored = self.database.as_mut().expect("logged in to it");
                stored.request(signer, other)
            }
        }
    }
}

impl Stored {
    fn request(&mut self, signer: Fingerprint, body: Body) -> (Body, bool) {
        match body {
            Body::GetHeads { .. } => (
                Body::Heads {
                    databases: vec![heads(self)],
                },
                false,
            ),
            Body::AppendEntries {
                entries, grants, ..
            } => (self.append(&entries, grants), true),
            Body::FetchEntries { heads, want, .. } => (self.fetch_entries(heads, &want), false),
            Body::FetchGrants { have, .. } => {
                let grants = self
                    .grants
                    .iter()
                    .filter(|g| {
                        GrantHeader::read(g).is_ok_and(|h| h.recipient == signer)
                            && !have.contains(&<[u8; 32]>::from(Sha256::digest(g)))
                    })
                    .cloned()
                    .collect();
                (
                    Body::Grants {
                        sync_id: self.sync_id,
                        grants,
                        more: false,
                    },
                    false,
                )
            }
            Body::PutBatches { batches, .. } => {
                let mut changed = false;
                let results = batches
                    .into_iter()
                    .map(|batch| {
                        let outcome = self.put(batch);
                        changed |= outcome == stored(false);
                        outcome
                    })
                    .collect();
                (Body::Results { results }, changed)
            }
            Body::FetchBatches {
                since, max_bytes, ..
            } => {
                let max = usize::try_from(max_bytes).unwrap();
                let mut size = 0;
                let mut batches = Vec::new();
                let mut more = false;
                for ((id, number), batch) in &self.batches {
                    if *number <= since.get(id).copied().unwrap_or(0) {
                        continue;
                    }
                    if !batches.is_empty() && size + batch.len() > max {
                        more = true;
                        break;
                    }
                    size += batch.len();
                    batches.push(batch.clone());
                }
                (
                    Body::Batches {
                        sync_id: self.sync_id,
                        batches,
                        more,
                    },
                    false,
                )
            }
            Body::PutReport { report, .. } => {
                let Ok(header) = ReportHeader::read(&report) else {
                    return (refusal(ErrorCode::Malformed), false);
                };
                if header.fingerprint != signer {
                    return (refusal(ErrorCode::BadSignature), false);
                }
                if self
                    .reports
                    .get(&signer)
                    .is_some_and(|(sequence, _)| header.sequence <= *sequence)
                {
                    return (refusal(ErrorCode::Conflict), false);
                }
                self.reports.insert(signer, (header.sequence, report));
                self.report_count += 1;
                (Body::Ok, true)
            }
            Body::FetchReports { .. } => (
                Body::Reports {
                    sync_id: self.sync_id,
                    reports: self.reports.values().map(|(_, r)| r.clone()).collect(),
                },
                false,
            ),
            _ => (refusal(ErrorCode::Malformed), false),
        }
    }

    /// `appendEntries`: each entry taken in with the checks of 6.2, and the grants kept.
    fn append(&mut self, entries: &[Vec<u8>], grants: Vec<Vec<u8>>) -> Body {
        let mut results = Vec::new();
        for entry in entries {
            let before = self.entries.len();
            results.push(match self.list.receive(entry) {
                Ok(receipt) => {
                    for hash in receipt.kept {
                        let kept = self.list.entry(&hash).expect("kept");
                        self.entries
                            .push((hash, kept.encode(), kept.body().parents.clone()));
                    }
                    stored(self.entries.len() == before)
                }
                Err(_) => Outcome {
                    code: ErrorCode::InvalidEntry.code(),
                    value: Value::Null,
                },
            });
        }
        // Results come in order, entries first, then grants (5.2).
        for grant in grants {
            if !self.grants.contains(&grant) {
                self.grants.push(grant);
            }
            results.push(stored(false));
        }
        Body::Results { results }
    }

    /// `fetchEntries`: every entry that is neither one of `heads` nor an ancestor of one, and
    /// those in `want`, parents first.
    fn fetch_entries(&self, heads: Vec<Hash>, want: &[Hash]) -> Body {
        let parents: BTreeMap<Hash, &Vec<Hash>> =
            self.entries.iter().map(|(h, _, p)| (*h, p)).collect();
        let mut covered: BTreeSet<Hash> = BTreeSet::new();
        let mut stack: Vec<Hash> = heads;
        while let Some(hash) = stack.pop() {
            if covered.insert(hash)
                && let Some(of) = parents.get(&hash)
            {
                stack.extend(of.iter().copied());
            }
        }
        let entries = self
            .entries
            .iter()
            .filter(|(h, _, _)| !covered.contains(h) || want.contains(h))
            .map(|(_, e, _)| e.clone())
            .collect();
        Body::Entries {
            sync_id: self.sync_id,
            entries,
            more: false,
        }
    }

    /// `putBatches` for one batch: the same bytes again, other bytes at its number, a gap, or
    /// stored.
    fn put(&mut self, batch: Vec<u8>) -> Outcome {
        let Ok(header) = Header::read(&batch) else {
            return Outcome {
                code: ErrorCode::Malformed.code(),
                value: Value::Null,
            };
        };
        let key = (header.device_id, header.number);
        if let Some(held) = self.batches.get(&key) {
            if *held == batch {
                return stored(true);
            }
            return Outcome {
                code: ErrorCode::Conflict.code(),
                value: Value::Bytes(Sha256::digest(held).to_vec()),
            };
        }
        let highest = self
            .batches
            .range((header.device_id, 0)..=(header.device_id, u64::MAX))
            .next_back()
            .map_or(0, |((_, n), _)| *n);
        if header.number != highest + 1 {
            return Outcome {
                code: ErrorCode::Gap.code(),
                value: Value::Uint(highest + 1),
            };
        }
        self.batches.insert(key, batch);
        stored(false)
    }
}

/// Checks a login (7.1 step 3): the nonce, the database, the signer current, the signature.
fn login(
    session: &mut Session,
    database: Option<&Stored>,
    body: &Body,
    random: &impl RandomSource,
) -> (Body, bool) {
    let Body::Login {
        signer, sync_ids, ..
    } = body
    else {
        unreachable!("a login");
    };
    let Some(nonce) = session.nonce.take() else {
        return (refusal(ErrorCode::Unauthenticated), false);
    };
    let Some(stored) = database.filter(|d| sync_ids == &[d.sync_id]) else {
        return (refusal(ErrorCode::UnknownDatabase), false);
    };
    let state = stored.list.state();
    let identity = *signer == stored.list.identity();
    if !identity && !state.is_current(signer) {
        let code = if state.removed().contains(signer) {
            ErrorCode::DeviceRemoved
        } else {
            ErrorCode::NotDevice
        };
        return (refusal(code), false);
    }
    let keys = stored
        .list
        .public_keys(signer)
        .expect("a current device or the identity");
    if check_login(body, ORIGIN, &nonce, keys).is_err() {
        return (refusal(ErrorCode::BadLogin), false);
    }
    session.signer = Some(*signer);
    session.identity = identity;
    let token = nonce_of(random);
    let body = Body::LoginResult {
        token,
        expires: u64::MAX,
        results: BTreeMap::from([(stored.sync_id, 0)]),
    };
    (body, false)
}

fn heads(stored: &Stored) -> DatabaseHeads {
    let mut batch_heads = BTreeMap::new();
    for (id, number) in stored.batches.keys() {
        batch_heads.insert(*id, *number);
    }
    DatabaseHeads {
        sync_id: stored.sync_id,
        batch_heads,
        entry_heads: stored.list.state().heads().iter().copied().collect(),
        reports: stored.report_count,
        snapshot: None,
    }
}

fn stored(again: bool) -> Outcome {
    Outcome {
        code: 0,
        value: Value::Uint(u64::from(again)),
    }
}

fn refusal(code: ErrorCode) -> Body {
    let value = match code {
        ErrorCode::Gap | ErrorCode::UnknownEpoch | ErrorCode::TooLarge => Value::Uint(0),
        _ => Value::Null,
    };
    Body::Error {
        code: code.code(),
        value,
    }
}

fn error(id: u32, code: ErrorCode, value: Value) -> Vec<u8> {
    Message::new(
        id,
        Body::Error {
            code: code.code(),
            value,
        },
    )
    .encode()
}

fn nonce(random: &impl RandomSource) -> [u8; 32] {
    nonce_of(random)
}

fn nonce_of(random: &impl RandomSource) -> [u8; 32] {
    let mut bytes = [0; 32];
    random.fill_random(&mut bytes).ok().expect("random bytes");
    bytes
}
