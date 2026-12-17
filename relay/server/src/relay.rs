//! [`Relay`]: the relay's state machine. The server that moves the bytes tells it of each
//! connection, message and tick of time, and carries out the [`Output`]s it returns; it reads
//! no clock or network itself (ARCHITECTURE.md section 2), and takes random bytes from the
//! caller.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;

use cairndb_crypto::RandomSource;
use cairndb_sync::device_list::{Fingerprint, Hash, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use sha2::{Digest, Sha256};

use crate::access::{Access, Open};
use crate::database::Database;
use crate::limits::Limits;
use crate::settings::{PUSH_INTERVAL, SILENCE, Settings, TOKEN_AFTER_CLOSE};
use crate::store::RelayStore;

/// A connection, named by the server that holds it.
pub type ConnectionId = u64;

/// What the server does for the relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Sends one binary WebSocket message.
    Send {
        /// The connection.
        to: ConnectionId,
        /// The message's bytes.
        message: Vec<u8>,
    },
    /// Closes a connection with a WebSocket close code, after the messages sent before it. The
    /// relay has already forgotten it.
    Close {
        /// The connection.
        connection: ConnectionId,
        /// 1000 after `goodbye` or a refused login, 1002 after a message it could not read,
        /// 1009 after one over 6 MiB, 1001 after 90 seconds of silence (4.2).
        code: u16,
    },
}

/// The relay: its settings, its store, the app's access hook, and the connections open now.
pub struct Relay<S, A = Open> {
    pub(crate) settings: Settings,
    pub(crate) store: S,
    pub(crate) access: A,
    pub(crate) connections: BTreeMap<ConnectionId, Connection>,
    /// Each database's device list and what the rules read of it, built from the store when
    /// first needed, and dropped after a store error so that it is built again. It holds at
    /// most [`Settings::device_list_cache_bytes`] of entries: the least recently used lists go
    /// first. The rule the code that reads it keeps: once `database(sync_id)` has returned, the
    /// list of `sync_id` stays here until the request ends, because loading another list never
    /// drops the one just read and a request reads no other list after the one it changes;
    /// that is why `self.databases[..]` after `database(sync_id)` cannot fail.
    pub(crate) databases: HashMap<SyncId, Database>,
    /// Counts reads of `databases`, to tell which list was used least recently.
    pub(crate) database_reads: u64,
    pub(crate) limits: Limits,
}

/// One connection's state (12.2).
pub(crate) struct Connection {
    pub(crate) address: IpAddr,
    pub(crate) app_token: Option<Vec<u8>>,
    /// The last challenge's nonce and when it was sent: a login uses it once (7.1 step 1).
    pub(crate) nonce: Option<([u8; 32], u64)>,
    /// The session of each database opened: its signer, and whether the signer is the
    /// identity.
    pub(crate) sessions: BTreeMap<SyncId, Session>,
    /// An identity logged in with no sync ids, to find its databases (7.1).
    pub(crate) identity: Option<Fingerprint>,
    /// The SHA-256 of each token its logins made, with when it expires: the connection is
    /// closed then, and its tokens end 10 minutes after it closes.
    pub(crate) tokens: Vec<(Hash, u64)>,
    pub(crate) heard: u64,
    pub(crate) last_push: Option<u64>,
    pub(crate) pending_push: BTreeSet<SyncId>,
}

/// Who opened a database on a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Session {
    pub(crate) signer: Fingerprint,
    pub(crate) identity: bool,
}

/// A request refused: its code and value (section 13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) code: ErrorCode,
    pub(crate) value: Value,
}

impl Refusal {
    pub(crate) fn new(code: ErrorCode) -> Self {
        Self {
            code,
            value: Value::Null,
        }
    }

    pub(crate) fn with(code: ErrorCode, value: Value) -> Self {
        Self { code, value }
    }
}

impl From<ErrorCode> for Refusal {
    fn from(code: ErrorCode) -> Self {
        Self::new(code)
    }
}

/// A store error, answered `internal`.
pub(crate) fn internal<E: std::fmt::Debug>(_: E) -> Refusal {
    Refusal::new(ErrorCode::Internal)
}

/// A request's answer, and the databases whose heads it changed.
pub(crate) struct Answer {
    pub(crate) reply: Result<Body, Refusal>,
    pub(crate) changed: Option<SyncId>,
    /// Connections to say `goodbye` to and close, after the reply: those of devices a stored
    /// entry removed.
    pub(crate) removed: Vec<(SyncId, Fingerprint)>,
    /// Whether to close the connection after the reply.
    pub(crate) close: bool,
}

impl Answer {
    pub(crate) fn reply(reply: Result<Body, Refusal>) -> Self {
        Self {
            reply,
            changed: None,
            removed: Vec::new(),
            close: false,
        }
    }
}

impl<S: RelayStore> Relay<S, Open> {
    /// A relay open to every app, with `settings` and `store`.
    pub fn new(settings: Settings, store: S) -> Self {
        Self::with_access(settings, store, Open)
    }
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// A relay whose access hook and admission policy are `access`.
    pub fn with_access(settings: Settings, store: S, access: A) -> Self {
        Self {
            settings,
            store,
            access,
            connections: BTreeMap::new(),
            databases: HashMap::new(),
            database_reads: 0,
            limits: Limits::default(),
        }
    }

    /// The store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// A WebSocket opened from `address`, with the app's token if the request carried one.
    /// The relay sends `challenge` at once (4.2).
    ///
    /// # Errors
    ///
    /// [`ErrorCode::Unauthenticated`] when the app's access hook refuses the connection: the
    /// server answers the upgrade request with HTTP 401.
    pub fn connect(
        &mut self,
        connection: ConnectionId,
        address: IpAddr,
        app_token: Option<&[u8]>,
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Result<Vec<Output>, ErrorCode> {
        if !self.access.connect(app_token) {
            return Err(ErrorCode::Unauthenticated);
        }
        let nonce = random_bytes(random).ok_or(ErrorCode::Internal)?;
        self.connections.insert(
            connection,
            Connection {
                address,
                app_token: app_token.map(<[u8]>::to_vec),
                nonce: Some((nonce, now)),
                sessions: BTreeMap::new(),
                identity: None,
                tokens: Vec::new(),
                heard: now,
                last_push: None,
                pending_push: BTreeSet::new(),
            },
        );
        let challenge = Body::Challenge { version: 1, nonce };
        Ok(vec![send(connection, 0, challenge)])
    }

    /// A connection closed by the device or the network. Its tokens stay valid for 10 minutes,
    /// so that a blob transfer can finish (7.1 step 4).
    pub fn close(&mut self, connection: ConnectionId, now: u64) {
        if let Some(gone) = self.connections.remove(&connection) {
            self.end_tokens(&gone.tokens, now + TOKEN_AFTER_CLOSE);
        }
    }

    /// One binary message from `connection`: the reply, the `heads` pushes it leads to, and the
    /// connections it closes.
    pub fn receive(
        &mut self,
        connection: ConnectionId,
        bytes: &[u8],
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Vec<Output> {
        let Some(open) = self.connections.get_mut(&connection) else {
            return Vec::new();
        };
        open.heard = now;
        let message = match Message::decode(bytes) {
            Ok(message) => message,
            Err(failure) => return self.refuse_message(connection, bytes.len(), failure, now),
        };
        // A pong answers a ping of the relay's own: nothing goes back.
        if message.body == Body::Pong {
            return Vec::new();
        }
        let answer = self.answer(connection, message.body, now, random);
        let mut out = vec![match answer.reply {
            Ok(body) => send(connection, message.request_id, body),
            Err(refusal) => send(connection, message.request_id, error_body(&refusal)),
        }];
        if let Some(sync_id) = answer.changed {
            out.extend(self.push_heads(sync_id, Some(connection), now));
        }
        for (sync_id, device) in answer.removed {
            out.extend(self.say_goodbye(sync_id, &device, ErrorCode::DeviceRemoved, now));
        }
        // A refused login closes a connection on which no database is open yet (7.1 step 3).
        if answer.close {
            self.forget(connection, now);
            out.push(Output::Close {
                connection,
                code: 1000,
            });
        }
        out
    }

    /// Answers a message that is not valid, then closes the connection (4.2): `tooLarge` and
    /// 1009 for one over a limit (the limit given for the whole message only), `malformed` and
    /// 1002 otherwise.
    fn refuse_message(
        &mut self,
        connection: ConnectionId,
        length: usize,
        failure: cairndb_sync::Error,
        now: u64,
    ) -> Vec<Output> {
        let (error, close) = if length > MAX_MESSAGE_BYTES {
            let limit = Value::Uint(MAX_MESSAGE_BYTES as u64);
            (Refusal::with(ErrorCode::TooLarge, limit), 1009)
        } else if failure == cairndb_sync::Error::TooLarge {
            (Refusal::new(ErrorCode::TooLarge), 1009)
        } else {
            (Refusal::new(ErrorCode::Malformed), 1002)
        };
        self.forget(connection, now);
        vec![
            send(connection, 0, error_body(&error)),
            Output::Close {
                connection,
                code: close,
            },
        ]
    }

    /// Moves time on: sends the `heads` pushes held back by the once-a-second limit, closes
    /// connections silent for 90 seconds and those whose sessions expired (with `goodbye`
    /// `sessionExpired`), deletes expired sessions and mailboxes older than 10 minutes, and
    /// forgets rate counts that no longer count. The server calls it at [`Relay::wakes_at`],
    /// and at least once a minute.
    pub fn tick(&mut self, now: u64) -> Vec<Output> {
        let mut out = Vec::new();
        let due: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, c)| {
                !c.pending_push.is_empty()
                    && c.last_push.is_none_or(|last| last + PUSH_INTERVAL <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            out.extend(self.send_heads(id, now));
        }
        let silent: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, c)| c.heard + SILENCE <= now)
            .map(|(id, _)| *id)
            .collect();
        for connection in silent {
            self.close(connection, now);
            out.push(Output::Close {
                connection,
                code: 1001,
            });
        }
        let expired: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, c)| c.tokens.iter().any(|(_, expires)| *expires <= now))
            .map(|(id, _)| *id)
            .collect();
        for connection in expired {
            out.push(send(connection, 0, goodbye(ErrorCode::SessionExpired)));
            self.forget(connection, now);
            out.push(Output::Close {
                connection,
                code: 1000,
            });
        }
        self.sweep_mailboxes(now);
        // A failure leaves them for the next tick: an expired session is refused when read.
        let _ = self.store.delete_sessions_until(now);
        let settings = &self.settings;
        self.limits
            .prune(settings.batches_per_second, settings.batch_burst, now);
        out
    }

    /// When [`Relay::tick`] next has something to do for a connection: a push held back, its 90
    /// seconds of silence, or the expiry of one of its sessions.
    #[must_use]
    pub fn wakes_at(&self) -> Option<u64> {
        self.connections
            .values()
            .flat_map(|c| {
                let push = (!c.pending_push.is_empty())
                    .then(|| c.last_push.map_or(0, |last| last + PUSH_INTERVAL));
                let expiry = c.tokens.iter().map(|(_, expires)| *expires).min();
                push.into_iter().chain(expiry).chain([c.heard + SILENCE])
            })
            .min()
    }

    /// Runs one request in a transaction of the store, and drops what the relay read of the
    /// store if it failed.
    fn answer(
        &mut self,
        connection: ConnectionId,
        body: Body,
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Answer {
        if let Err(error) = self.store.begin() {
            return Answer::reply(Err(internal(error)));
        }
        let named = named_databases(&body);
        let mut answer = self.dispatch(connection, body, now, random);
        let failed = matches!(&answer.reply, Err(r) if r.code == ErrorCode::Internal);
        if failed || self.store.commit().is_err() {
            self.store.rollback();
            // What the request may have kept in memory of the lists it read is dropped with
            // its writes: those lists are read again from the store when next needed.
            for sync_id in named {
                self.databases.remove(&sync_id);
            }
            answer = Answer::reply(Err(Refusal::new(ErrorCode::Internal)));
        }
        answer
    }

    fn dispatch(
        &mut self,
        connection: ConnectionId,
        body: Body,
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Answer {
        match body {
            Body::GetChallenge => Answer::reply(self.challenge(connection, now, random)),
            Body::Ping => Answer::reply(Ok(Body::Pong)),
            Body::Login { .. } => self.login(connection, &body, now, random),
            Body::CreateDatabase {
                sync_id,
                entry,
                grants,
                admission,
            } => self.create(
                connection,
                sync_id,
                &entry,
                &grants,
                admission.as_deref(),
                now,
            ),
            Body::MailboxPut {
                mailbox,
                slot,
                body,
            } => Answer::reply(self.mailbox_put(connection, mailbox, slot, &body, now)),
            Body::MailboxGet { mailbox, slot } => {
                Answer::reply(self.mailbox_get(connection, mailbox, slot, now))
            }
            Body::FindDatabases => Answer::reply(self.find_databases(connection)),
            Body::GetHeads { sync_ids } => Answer::reply(self.get_heads(connection, &sync_ids)),
            Body::AppendEntries {
                sync_id,
                entries,
                grants,
            } => self.append(connection, sync_id, &entries, &grants, now),
            Body::FetchEntries {
                sync_id,
                heads,
                want,
            } => Answer::reply(self.fetch_entries(connection, sync_id, &heads, &want)),
            Body::FetchGrants { sync_id, have } => {
                Answer::reply(self.fetch_grants(connection, sync_id, &have))
            }
            Body::PutBatches { sync_id, batches } => {
                self.put_batches(connection, sync_id, &batches, now)
            }
            Body::FetchBatches {
                sync_id,
                since,
                max_bytes,
            } => Answer::reply(self.fetch_batches(connection, sync_id, &since, max_bytes)),
            Body::PutReport { sync_id, report } => self.put_report(connection, sync_id, &report),
            Body::FetchReports { sync_id } => {
                Answer::reply(self.fetch_reports(connection, sync_id))
            }
            Body::PutSnapshot { sync_id, header } => {
                self.put_snapshot(connection, sync_id, &header, now)
            }
            Body::FetchSnapshot { sync_id } => {
                Answer::reply(self.fetch_snapshot(connection, sync_id))
            }
            // Replies and pushes are the relay's to send, not a device's.
            _ => Answer::reply(Err(Refusal::new(ErrorCode::Malformed))),
        }
    }

    /// The session of `sync_id` on `connection`, for a request that a device sends: refused
    /// with `unauthenticated` when the database is not open there, and with `notDevice` when
    /// the identity opened it and the request is not one the identity may send (7.1). A device
    /// removed within the race window may send only `appendEntries` (6.7).
    /// `unauthenticated` unless `sync_id` is open on `connection`; checked before the database
    /// is read, so a request with no session learns nothing of it.
    pub(crate) fn opened(&self, connection: ConnectionId, sync_id: &SyncId) -> Result<(), Refusal> {
        self.connections
            .get(&connection)
            .filter(|c| c.sessions.contains_key(sync_id))
            .map(|_| ())
            .ok_or(Refusal::new(ErrorCode::Unauthenticated))
    }

    pub(crate) fn session(
        &self,
        connection: ConnectionId,
        sync_id: &SyncId,
        identity_may: bool,
        removed_may: bool,
    ) -> Result<Session, Refusal> {
        let session = self
            .connections
            .get(&connection)
            .and_then(|c| c.sessions.get(sync_id))
            .copied()
            .ok_or(Refusal::new(ErrorCode::Unauthenticated))?;
        if session.identity {
            return if identity_may {
                Ok(session)
            } else {
                Err(Refusal::new(ErrorCode::NotDevice))
            };
        }
        let current = self
            .databases
            .get(sync_id)
            .is_some_and(|db| db.list.state().is_current(&session.signer));
        if !current && !removed_may {
            return Err(Refusal::new(ErrorCode::DeviceRemoved));
        }
        Ok(session)
    }

    /// Pushes `heads` of `sync_id` to every connection that has it open but `sender`, at most
    /// once a second each (5.2); the rest wait for [`Relay::tick`]. A device removed, logged in
    /// within the race window to send its own removal (6.7), gets none: it learns of a reset
    /// that keeps it by logging in again.
    fn push_heads(
        &mut self,
        sync_id: SyncId,
        sender: Option<ConnectionId>,
        now: u64,
    ) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(db) = self.databases.get(&sync_id) else {
            return out;
        };
        let state = db.list.state();
        let others: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(id, c)| {
                Some(**id) != sender
                    && c.sessions
                        .get(&sync_id)
                        .is_some_and(|s| s.identity || state.is_current(&s.signer))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in others {
            let c = self.connections.get_mut(&id).expect("listed");
            c.pending_push.insert(sync_id);
            if c.last_push.is_none_or(|last| last + PUSH_INTERVAL <= now) {
                out.extend(self.send_heads(id, now));
            }
        }
        out
    }

    fn send_heads(&mut self, id: ConnectionId, now: u64) -> Vec<Output> {
        let c = self.connections.get_mut(&id).expect("open");
        let sync_ids = std::mem::take(&mut c.pending_push);
        c.last_push = Some(now);
        let mut databases = Vec::new();
        for sync_id in sync_ids {
            if let Ok(heads) = self.heads(&sync_id) {
                databases.push(heads);
            }
        }
        if databases.is_empty() {
            return Vec::new();
        }
        vec![send(id, 0, Body::Heads { databases })]
    }

    /// Says `goodbye` with `code` to every connection on which `device` opened `sync_id`, and
    /// closes them (12.2).
    fn say_goodbye(
        &mut self,
        sync_id: SyncId,
        device: &Fingerprint,
        code: ErrorCode,
        now: u64,
    ) -> Vec<Output> {
        let theirs: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, c)| {
                c.sessions
                    .get(&sync_id)
                    .is_some_and(|s| s.signer == *device)
            })
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::new();
        for connection in theirs {
            out.push(send(connection, 0, goodbye(code)));
            self.forget(connection, now);
            out.push(Output::Close {
                connection,
                code: 1000,
            });
        }
        out
    }

    /// Forgets a connection the relay closes itself. Its tokens end now.
    fn forget(&mut self, connection: ConnectionId, now: u64) {
        if let Some(gone) = self.connections.remove(&connection) {
            self.end_tokens(&gone.tokens, now);
        }
    }

    /// Ends at once every open connection with a session of `signer` and its tokens, as the app
    /// asks on a sign-out: each gets `goodbye` `sessionExpired` and is closed; its login again
    /// meets the access hook. A token of a
    /// connection already closed ends by itself within 10 minutes.
    pub fn end_sessions(&mut self, signer: &Fingerprint, now: u64) -> Vec<Output> {
        let theirs: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, c)| c.sessions.values().any(|s| s.signer == *signer))
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::new();
        for connection in theirs {
            if let Some(gone) = self.connections.remove(&connection) {
                self.end_tokens(&gone.tokens, now);
            }
            out.push(send(connection, 0, goodbye(ErrorCode::SessionExpired)));
            out.push(Output::Close {
                connection,
                code: 1000,
            });
        }
        out
    }

    /// Makes the sessions of `tokens` end by `until` at the latest.
    fn end_tokens(&mut self, tokens: &[(Hash, u64)], until: u64) {
        for (token, _) in tokens {
            if let Ok(Some(mut session)) = self.store.session(token)
                && session.expires > until
            {
                session.expires = until;
                // A failed write leaves the token's own expiry, at most a day.
                let _ = self.store.put_session(token, session);
            }
        }
    }
}

/// The databases a request names: the device lists it may read and change.
fn named_databases(body: &Body) -> Vec<SyncId> {
    match body {
        Body::Login { sync_ids, .. } | Body::GetHeads { sync_ids } => sync_ids.clone(),
        Body::CreateDatabase { sync_id, .. }
        | Body::AppendEntries { sync_id, .. }
        | Body::FetchEntries { sync_id, .. }
        | Body::FetchGrants { sync_id, .. }
        | Body::PutBatches { sync_id, .. }
        | Body::FetchBatches { sync_id, .. }
        | Body::PutReport { sync_id, .. }
        | Body::FetchReports { sync_id }
        | Body::PutSnapshot { sync_id, .. }
        | Body::FetchSnapshot { sync_id } => vec![*sync_id],
        _ => Vec::new(),
    }
}

/// A message to send.
pub(crate) fn send(to: ConnectionId, request_id: u32, body: Body) -> Output {
    Output::Send {
        to,
        message: Message::new(request_id, body).encode(),
    }
}

pub(crate) fn error_body(refusal: &Refusal) -> Body {
    Body::Error {
        code: refusal.code.code(),
        value: refusal.value.clone(),
    }
}

fn goodbye(code: ErrorCode) -> Body {
    Body::Goodbye {
        code: code.code(),
        retry_after: 0,
    }
}

/// 32 random bytes, for a nonce or a token.
pub(crate) fn random_bytes(random: &(impl RandomSource + ?Sized)) -> Option<[u8; 32]> {
    let mut bytes = [0; 32];
    random.fill_random(&mut bytes).ok()?;
    Some(bytes)
}

/// The SHA-256 of `bytes`.
pub(crate) fn sha256(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}
