//! [`Relay`]: the relay's state machine. The server that moves the bytes tells it of each
//! connection, message and tick of time, and carries out the [`Output`]s it returns; it reads
//! no clock or network itself (ARCHITECTURE.md section 2), and takes random bytes from the
//! caller.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::net::IpAddr;

use cairndb_crypto::RandomSource;
use cairndb_sync::device_list::{Fingerprint, Hash, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use sha2::{Digest, Sha256};

use crate::access::{Access, Open};
use crate::database::Database;
use crate::limits::Limits;
use crate::settings::{
    BETWEEN_RETURNS, LOGIN_WAIT, LONGEST_SPREAD, MINUTE, PUSH_INTERVAL, SILENCE, Settings,
    TOKEN_AFTER_CLOSE,
};
use crate::store::{RelayStore, Writes};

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
        /// 1009 after one over 6 MiB, 1001 after 90 seconds of silence (4.2), a minute with no
        /// login and no mailbox request (12.2), or `goodbye` `unavailable` when the relay stops.
        code: u16,
    },
}

/// The relay: its settings, its store, the app's access hook, and the connections open now.
pub struct Relay<S, A = Open> {
    pub(crate) settings: Settings,
    pub(crate) store: S,
    pub(crate) access: A,
    pub(crate) connections: BTreeMap<ConnectionId, Connection>,
    /// When each connection next has something for [`Relay::tick`] to do, the soonest first, so
    /// that a tick looks only at the connections due. An entry may be out of date: one whose
    /// time is not its connection's [`Connection::scheduled`] is dropped when it comes up.
    wake: BinaryHeap<Reverse<(u64, ConnectionId)>>,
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
    /// When the relay started on its store ([`Relay::start`]).
    started: Option<u64>,
    /// The SHA-256 of each token made since then, with when it ends at the latest: any other
    /// ends 10 minutes after the start.
    made: HashMap<Hash, u64>,
    /// When [`Relay::tick`] next forgets those that ended.
    next_forget: u64,
    /// Until when each database takes only removals, resets and the identity's entries: one of
    /// the first two was just refused with `listChanged`, and is signed again on the newest
    /// list (6.7). Kept in memory, and not with the lists, which leave it when others are read.
    pub(crate) removals_first: HashMap<SyncId, u64>,
    /// When [`Relay::tick`] next runs the deletion pass.
    pub(crate) next_sweep: u64,
    /// When [`Relay::tick`] next removes a part of deleted databases' content (10.4).
    pub(crate) next_purge: u64,
    /// Whether the last deletion pass left work, so that the next is due at once.
    pub(crate) sweep_left: bool,
    /// When a mailbox is next past its lifetime; `u64::MAX` for none.
    pub(crate) mailbox_due: u64,
    /// Whether such content is known to be left, so that [`Relay::wakes_at`] says when.
    pub(crate) purging: bool,
    /// How far past the last deletion pass the clock was when a pass was last held back, until
    /// [`Relay::take_held_deletions`] reads it.
    pub(crate) held: Option<u64>,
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
    /// When it opened or last had a mailbox request answered: with no login, it is closed
    /// [`LOGIN_WAIT`] after (12.2).
    pub(crate) asked: u64,
    pub(crate) last_push: Option<u64>,
    pub(crate) pending_push: BTreeSet<SyncId>,
    /// When its silence is looked at next, once logged in ([`Settings::silence_check`]).
    pub(crate) silence_check: u64,
    /// The time of its soonest entry in [`Relay::wake`]; `u64::MAX` for none.
    pub(crate) scheduled: u64,
}

impl Connection {
    /// Whether a login opened a database on it, or the identity logged in.
    fn logged_in(&self) -> bool {
        !self.sessions.is_empty() || self.identity.is_some()
    }

    /// When [`Relay::tick`] next has something to do for it: a push held back, its silence, its
    /// wait for a login, or the expiry of one of its sessions.
    fn due(&self) -> u64 {
        let push = (!self.pending_push.is_empty())
            .then(|| self.last_push.map_or(0, |last| last + PUSH_INTERVAL));
        let expiry = self.tokens.iter().map(|(_, expires)| *expires).min();
        let login = (!self.logged_in()).then_some(self.asked + LOGIN_WAIT);
        let checked = if self.logged_in() {
            self.silence_check
        } else {
            0
        };
        let silence = (self.heard + SILENCE).max(checked);
        [push, expiry, login, Some(silence)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(u64::MAX)
    }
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
            wake: BinaryHeap::new(),
            databases: HashMap::new(),
            database_reads: 0,
            limits: Limits::default(),
            started: None,
            made: HashMap::new(),
            next_forget: 0,
            removals_first: HashMap::new(),
            next_sweep: 0,
            next_purge: 0,
            sweep_left: false,
            mailbox_due: u64::MAX,
            purging: false,
            held: None,
        }
    }

    /// Whether a login opened a database on `connection`, or the identity logged in there.
    #[must_use]
    pub fn logged_in(&self, connection: ConnectionId) -> bool {
        self.connections
            .get(&connection)
            .is_some_and(Connection::logged_in)
    }

    /// The settings it runs with.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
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
                asked: now,
                last_push: None,
                pending_push: BTreeSet::new(),
                silence_check: 0,
                scheduled: u64::MAX,
            },
        );
        self.schedule(connection);
        let challenge = Body::Challenge { version: 1, nonce };
        Ok(vec![send(connection, 0, challenge)])
    }

    /// A connection closed by the device or the network. Its tokens stay valid for 10 minutes,
    /// so that a blob transfer can finish (7.1 step 4).
    pub fn close(&mut self, connection: ConnectionId, now: u64) {
        let logged_in = self
            .connections
            .get(&connection)
            .is_some_and(|open| !open.tokens.is_empty());
        // Without waiting for the disk: if a power cut takes the write, [`Relay::start`] ends the
        // tokens as it does those of the connections that were open then.
        if logged_in {
            let _ = self.transaction(Writes::Sessions, |relay| {
                relay.drop_connection(connection, now);
                ((), true)
            });
        }
        // Without a login, or when the transaction did not start.
        self.drop_connection(connection, now);
    }

    /// Forgets `connection`, whose tokens stay valid for 10 minutes.
    fn drop_connection(&mut self, connection: ConnectionId, now: u64) {
        if let Some(gone) = self.connections.remove(&connection) {
            self.end_tokens(&gone.tokens, now + TOKEN_AFTER_CLOSE);
        }
    }

    /// The relay starts on a store used before, at `now`: no connection is open, so every token
    /// made before ends within 10 minutes (7.1 step 4), also those whose connections closed with a
    /// crash or a power cut before that was written. Nothing is written now either: the relay
    /// keeps in memory which tokens it made since.
    pub fn start(&mut self, now: u64) {
        self.started = Some(now);
    }

    /// Keeps that the relay made `token`, which ends at `expires`.
    pub(crate) fn token_made(&mut self, token: Hash, expires: u64) {
        self.made.insert(token, expires);
    }

    /// Whether `token`, whose session is in the store, may still be used at `now` for what this
    /// process knows of it.
    pub(crate) fn token_stands(&self, token: &Hash, now: u64) -> bool {
        let older_ended = self
            .started
            .is_some_and(|started| now >= started + TOKEN_AFTER_CLOSE);
        self.made
            .get(token)
            .map_or(!older_ended, |&until| now < until)
    }

    /// `connection` is there though no message comes from it, as while it reads or sends a long
    /// one: its 90 seconds of silence start again.
    pub fn still_there(&mut self, connection: ConnectionId, now: u64) {
        if let Some(open) = self.connections.get_mut(&connection) {
            open.heard = now;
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
        let mailbox = matches!(
            message.body,
            Body::MailboxPut { .. } | Body::MailboxGet { .. }
        );
        let answer = self.answer(connection, message.body, now, random);
        // A pairing reads the mailbox without a login: each of its requests answered gives it
        // time, not one refused for its rate.
        let limited = matches!(&answer.reply, Err(r) if r.code == ErrorCode::RateLimited);
        if mailbox
            && !limited
            && let Some(open) = self.connections.get_mut(&connection)
        {
            open.asked = now;
        }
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
        // A login may have made a session that expires sooner than what was due.
        self.schedule(connection);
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
    /// connections silent for 90 seconds, those with no login that sent no mailbox request for a
    /// minute (nor opened in it), and those whose sessions expired (with `goodbye` `sessionExpired`),
    /// deletes expired sessions and mailboxes older than 10 minutes, and forgets rate counts
    /// that no longer count. Only the connections due are looked at. Once an hour, it also runs
    /// the deletion pass: batches covered by a snapshot current for the grace period,
    /// snapshots no longer current after it, removed devices' batches above their cut-offs
    /// after 90 days, and blobs left unfinished (10.3). The server calls it at
    /// [`Relay::wakes_at`], and at least once a minute, or, where each call costs, at least once a
    /// day while the store holds anything: then the hourly pass and the ends of sessions, which
    /// are refused when read, wait that long.
    pub fn tick(&mut self, now: u64) -> Vec<Output> {
        let mut out = Vec::new();
        while let Some(&Reverse((at, id))) = self.wake.peek() {
            if at > now {
                break;
            }
            self.wake.pop();
            let Some(c) = self.connections.get_mut(&id) else {
                continue;
            };
            if c.scheduled != at {
                continue;
            }
            c.scheduled = u64::MAX;
            out.extend(self.wake_connection(id, now));
            self.schedule(id);
        }
        self.sweep_mailboxes(now);
        self.sweep(now);
        self.purge(now);
        // A failure leaves them for the next tick: an expired session is refused when read.
        let _ = self.store.delete_sessions_until(now);
        if now >= self.next_forget {
            self.made.retain(|_, until| *until > now);
            self.next_forget = now + MINUTE;
        }
        let settings = &self.settings;
        self.limits
            .prune(settings.batches_per_second, settings.batch_burst, now);
        out
    }

    /// What is due for connection `id` at `now`: its held-back push, or its close.
    fn wake_connection(&mut self, id: ConnectionId, now: u64) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(c) = self.connections.get(&id) else {
            return out;
        };
        if !c.pending_push.is_empty() && c.last_push.is_none_or(|last| last + PUSH_INTERVAL <= now)
        {
            out.extend(self.send_heads(id, now));
        }
        let c = &self.connections[&id];
        let silent = c.heard + SILENCE <= now;
        let no_login = !c.logged_in() && c.asked + LOGIN_WAIT <= now;
        let expired = c.tokens.iter().any(|(_, expires)| *expires <= now);
        if silent || no_login {
            self.close(id, now);
            out.push(Output::Close {
                connection: id,
                code: 1001,
            });
        } else if expired {
            out.push(send(id, 0, goodbye(ErrorCode::SessionExpired)));
            self.forget(id, now);
            out.push(Output::Close {
                connection: id,
                code: 1000,
            });
        } else if let Some(c) = self.connections.get_mut(&id)
            && c.silence_check <= now
        {
            c.silence_check = now + self.settings.silence_check;
        }
        out
    }

    /// Whether the last [`Relay::tick`]s held the deletion pass back because the clock was
    /// more than a day past the last pass, and by how much it was then, in milliseconds; read
    /// once. It comes at most once an hour, for the server to warn: the clock may be wrong.
    pub fn take_held_deletions(&mut self) -> Option<u64> {
        self.held.take()
    }

    /// When [`Relay::tick`] next has something to do: for a connection, a push held back, its 90
    /// seconds of silence, its minute without a login, or the expiry of one of its sessions; the
    /// next part of a deleted account's content to remove, what a deletion pass left, or a mailbox
    /// past its 10 minutes.
    /// It may be sooner than needed, never later.
    #[must_use]
    pub fn wakes_at(&self) -> Option<u64> {
        let connection = self.wake.peek().map(|Reverse((at, _))| *at);
        let purge = self.purging.then_some(self.next_purge);
        let sweep = self.sweep_left.then_some(self.next_sweep);
        let mailbox = (self.mailbox_due < u64::MAX).then_some(self.mailbox_due);
        [connection, purge, sweep, mailbox]
            .into_iter()
            .flatten()
            .min()
    }

    /// Queues connection `id`'s next wake, unless one as soon is queued.
    pub(crate) fn schedule(&mut self, id: ConnectionId) {
        if let Some(c) = self.connections.get_mut(&id) {
            let due = c.due();
            if due < c.scheduled {
                c.scheduled = due;
                self.wake.push(Reverse((due, id)));
            }
        }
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
        // A login writes only its session, which the device can make again.
        let writes = if matches!(body, Body::Login { .. }) {
            Writes::Sessions
        } else {
            Writes::Anything
        };
        let named = named_databases(&body);
        let answer = self.transaction(writes, |relay| {
            let answer = relay.dispatch(connection, body, now, random);
            let failed = matches!(&answer.reply, Err(r) if r.code == ErrorCode::Internal);
            (answer, !failed)
        });
        match answer {
            Ok(answer) if !matches!(&answer.reply, Err(r) if r.code == ErrorCode::Internal) => {
                answer
            }
            _ => {
                // What the request may have kept in memory of the lists it read is dropped with
                // its writes: those lists are read again from the store when next needed.
                for sync_id in named {
                    self.databases.remove(&sync_id);
                }
                Answer::reply(Err(Refusal::new(ErrorCode::Internal)))
            }
        }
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
    /// the identity opened it and the request is not one the identity may send (7.1).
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
        if !current {
            return Err(Refusal::new(ErrorCode::DeviceRemoved));
        }
        Ok(session)
    }

    /// Pushes `heads` of `sync_id` to every connection that has it open but `sender`, at most
    /// once a second each (5.2); the rest wait for [`Relay::tick`].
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
            } else {
                self.schedule(id);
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

    /// Says `goodbye` `unavailable` to every open connection and closes them with 1001, as the
    /// server stops (4.2). The least wait before connecting again is `retry_after` milliseconds
    /// for the first and a little longer for each next one, up to 25 seconds longer, so that they
    /// do not all log in at one moment. Their tokens end 10 minutes from `now`, as after any
    /// close, so that a device's blob transfers can go on once the relay is back.
    pub fn stop(&mut self, now: u64, retry_after: u64) -> Vec<Output> {
        let open: Vec<ConnectionId> = self.connections.keys().copied().collect();
        let count = open.len() as u64;
        let spread = (count * BETWEEN_RETURNS).min(LONGEST_SPREAD);
        let mut out = Vec::new();
        // The tokens' new ends are written together: one commit, not one per connection. If
        // it fails, the next start ends them.
        let _ = self.transaction(Writes::Anything, |relay| {
            for connection in &open {
                relay.drop_connection(*connection, now);
            }
            ((), true)
        });
        for (place, connection) in (0..).zip(open) {
            // Already gone, unless the transaction did not start.
            self.drop_connection(connection, now);
            let body = Body::Goodbye {
                code: ErrorCode::Unavailable.code(),
                retry_after: retry_after.saturating_add(spread * place / count),
            };
            out.push(send(connection, 0, body));
            out.push(Output::Close {
                connection,
                code: 1001,
            });
        }
        out
    }

    /// Ends at once every open connection with a session of `signer` and its tokens, as the app
    /// asks on a sign-out: each gets `goodbye` `sessionExpired` and is closed; its login again
    /// meets the access hook. A token of a
    /// connection already closed ends by itself within 10 minutes.
    pub fn end_sessions(&mut self, signer: &Fingerprint, now: u64) -> Vec<Output> {
        self.close_sessions(now, |_, theirs| theirs == signer)
    }

    /// Says `goodbye` `sessionExpired` to every connection with a session that `ends` names, by
    /// its database and signer, closes them and ends their tokens.
    pub(crate) fn close_sessions(
        &mut self,
        now: u64,
        ends: impl Fn(&SyncId, &Fingerprint) -> bool,
    ) -> Vec<Output> {
        let theirs: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, c)| c.sessions.iter().any(|(id, s)| ends(id, &s.signer)))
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
            if let Some(end) = self.made.get_mut(token) {
                *end = until.min(*end);
            }
            if let Ok(Some(mut session)) = self.store.session(token)
                && session.expires > until
            {
                session.expires = until;
                // If the write fails, `made` ends the token until the next start, and that start
                // ends it again.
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
