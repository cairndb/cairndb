//! A device's state machine for one relay connection (`spec/sync.md` section 12.1), carrying
//! every database the device syncs there. It takes [`Event`]s with the time and gives
//! [`Action`]s: it opens no socket, reads no clock and starts no thread, so every transport
//! and storage can drive it (ADR 0012, and the flexibility rule of the project).
//!
//! The transport is a WebSocket (section 4.2): the relay pushes a `challenge` on opening, and
//! `heads` and `ping` at any time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use cairndb_crypto::{PrivateKeys, RandomSource};

use super::codes::{ErrorCode, Handling};
use super::database::{AddAnswer, DatabaseSync, Joining, Requested};
use super::events::{Action, Event, Failed, QuarantineReason};
use super::login::login;
use super::message::{Body, Message, Value};
use super::options::{MAX_RETRY_WAIT, MIN_RETRY, SyncOptions, When};
use super::pace::{Patience, Way, may_take_longer};
use super::pairing::{
    CodeInput, CodeKind, Confirmed, PairingCode, PairingError, PairingId, PairingUpdate, Pairings,
    Replied,
};
use super::recovery::{Looked, Lookup, RecoveryError, RecoveryUpdate};
use super::status::{Notice, State as StatusState, Status};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::SendError;
use crate::device_list::{Fingerprint, SyncId};

/// How long the first login waits for the challenge the relay pushes on opening before it asks
/// for one.
const CHALLENGE_WAIT: u64 = 10_000;
/// The least time a connection gets to open, however short `replyTimeout` is: over a slow network
/// that takes several round trips and a TLS handshake.
const OPEN_WAIT: u64 = 30_000;
/// A connection that lasted this long resets the backoff to `reconnect.first` (4.2).
const STEADY: u64 = 60_000;
/// A challenge's nonce is valid for 60 seconds; one older than this is not used.
const NONCE_LIFETIME: u64 = 55_000;
/// The most requests waiting for replies on the connection (section 14).
const MAX_WAITING_REQUESTS: usize = 32;

/// Where the connection is (`spec/sync.md` section 12.1). Each database may also be stopped,
/// which its [`Status`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionState {
    /// Sync is off.
    Off,
    /// The connection is being opened.
    Connecting,
    /// Open; a database is logging in.
    LoggingIn,
    /// Open; requests of an exchange are in flight.
    CatchingUp,
    /// Open; nothing is due.
    Live,
    /// Waiting before connecting again.
    Waiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Off,
    Connecting,
    Open,
    Waiting,
}

/// What a request waiting for its reply was: a database's, or the connection's own.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Database(SyncId, Requested),
    /// A pairing's mailbox request (section 9).
    Pairing(PairingId),
    /// A recovery's search for its database (7.3).
    Lookup,
    Challenge,
    Ping,
}

/// A request waiting for its reply.
#[derive(Clone, Debug)]
struct Waiting {
    request: Request,
    /// Its place among the requests sent on the connection.
    order: u64,
    /// When its wait began: when it was sent, or when the last reply to a request before it
    /// came. The relay replies in order (4.2), so until then it was not its turn.
    since: u64,
    /// Its message's length.
    length: u64,
}

/// A device's state machine for one relay: the databases it syncs there, their sessions, and
/// the connection's keepalive and backoff.
#[derive(Debug)]
pub struct Connection {
    origin: String,
    options: SyncOptions,
    phase: Phase,
    databases: BTreeMap<SyncId, DatabaseSync>,
    pairings: Pairings,
    /// Requests waiting for their replies, by id.
    requests: BTreeMap<u32, Waiting>,
    /// The requests sent so far.
    sent: u64,
    /// The longer waits for a large message to the relay, and from it.
    pub(super) patience_up: Patience,
    pub(super) patience_down: Patience,
    next_id: u32,
    nonce: Option<([u8; 32], u64)>,
    challenge_asked: bool,
    login_queue: VecDeque<SyncId>,
    /// The database whose request was waited for when the last connection closed: the others go
    /// before it, so that one large message does not keep them all from syncing.
    goes_last: Option<SyncId>,
    logging_in: Option<SyncId>,
    creating: BTreeSet<SyncId>,
    /// A recovery that looks for its database.
    lookup: Option<Lookup>,
    backoff: u64,
    retry_at: u64,
    least_retry_at: u64,
    /// When [`Action::Connect`] was last given.
    connecting_since: u64,
    connected_at: u64,
    last_sent: u64,
    last_received: u64,
    next_heads_at: u64,
    /// The session token of each database's last login, for its blob requests (4.1), with
    /// the fingerprint of the keys that login was signed with.
    tokens: BTreeMap<SyncId, (SessionToken, Fingerprint)>,
    /// The fingerprint of the keys the login out was signed with.
    login_signer: Option<Fingerprint>,
}

/// A database's session token, which blob requests carry (`spec/sync.md` section 4.1). Its
/// bytes are wiped from memory when it is dropped, compared in constant time, and never shown
/// by `Debug`.
#[derive(Clone)]
pub struct SessionToken(Zeroizing<[u8; 32]>);

impl SessionToken {
    /// A token of these bytes.
    #[must_use]
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Its bytes, to send.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl PartialEq for SessionToken {
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.0.ct_eq(&*other.0))
    }
}

impl Eq for SessionToken {}

impl std::fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionToken(..)")
    }
}

impl Connection {
    /// A machine for the relay at `origin`, off until [`Event::Start`]. The origin is the one
    /// the login signs (7.1), so it must be in the form of RFC 6454 section 6.2, as the relay
    /// states its own: `https://` or `http://`, a lowercase host, a port only when not the
    /// scheme's default, and nothing after it (for example `https://relay.example.org`).
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidValue`] when `options` are not valid or `origin` is not in that
    /// form.
    pub fn new(origin: &str, options: SyncOptions) -> Result<Self, crate::Error> {
        options.check()?;
        if !is_serialized_origin(origin) {
            return Err(crate::Error::InvalidValue);
        }
        Ok(Self {
            origin: origin.to_owned(),
            options,
            phase: Phase::Off,
            databases: BTreeMap::new(),
            pairings: Pairings::new(&options),
            requests: BTreeMap::new(),
            sent: 0,
            patience_up: Patience::default(),
            patience_down: Patience::default(),
            next_id: 1,
            nonce: None,
            challenge_asked: false,
            login_queue: VecDeque::new(),
            goes_last: None,
            logging_in: None,
            creating: BTreeSet::new(),
            lookup: None,
            backoff: options.reconnect.first,
            retry_at: 0,
            least_retry_at: 0,
            connecting_since: 0,
            connected_at: 0,
            last_sent: 0,
            last_received: 0,
            next_heads_at: 0,
            tokens: BTreeMap::new(),
            login_signer: None,
        })
    }

    /// Adds a database to sync on this connection, with the connection's options. It logs in
    /// (or is created) at the next chance.
    pub fn add(&mut self, mut database: DatabaseSync) {
        database.use_options(self.options);
        self.databases.insert(database.sync_id(), database);
    }

    /// A database synced on this connection.
    #[must_use]
    pub fn database(&self, sync_id: &SyncId) -> Option<&DatabaseSync> {
        self.databases.get(sync_id)
    }

    /// The session token of a database's last login, which blob requests carry (`spec/sync.md`
    /// section 4.1). It may have expired; a blob request refused with `unauthenticated` waits
    /// for the next login.
    #[must_use]
    pub fn session_token(&self, sync_id: &SyncId) -> Option<SessionToken> {
        self.tokens.get(sync_id).map(|(token, _)| token.clone())
    }

    /// The fingerprint of the keys the database's last login was signed with: a blob request
    /// with its [`Connection::session_token`] asks as that device (`spec/sync.md` section
    /// 4.1). During a change of keys it may be the old keys, until the next login.
    #[must_use]
    pub fn session_signer(&self, sync_id: &SyncId) -> Option<Fingerprint> {
        self.tokens.get(sync_id).map(|(_, signer)| *signer)
    }

    /// Where the connection is.
    #[must_use]
    pub fn state(&self) -> ConnectionState {
        match self.phase {
            Phase::Off => ConnectionState::Off,
            Phase::Connecting => ConnectionState::Connecting,
            Phase::Waiting => ConnectionState::Waiting,
            Phase::Open if self.logging_in.is_some() || !self.login_queue.is_empty() => {
                ConnectionState::LoggingIn
            }
            Phase::Open
                if self
                    .requests
                    .values()
                    .any(|w| matches!(w.request, Request::Database(..))) =>
            {
                ConnectionState::CatchingUp
            }
            Phase::Open => ConnectionState::Live,
        }
    }

    /// The sync status of a database (section 15).
    #[must_use]
    pub fn status(&self, sync_id: &SyncId) -> Option<Status> {
        let connection = match self.state() {
            ConnectionState::Off => StatusState::Off,
            ConnectionState::Connecting | ConnectionState::LoggingIn => StatusState::Connecting,
            ConnectionState::Waiting => StatusState::Waiting,
            ConnectionState::CatchingUp | ConnectionState::Live => StatusState::Syncing,
        };
        self.databases.get(sync_id).map(|db| db.status(connection))
    }

    /// When the caller should give [`Event::Timer`]: the next keepalive, deadline, retry,
    /// batching window or interval. `None` when nothing is timed.
    #[must_use]
    pub fn wakes_at(&self) -> Option<u64> {
        // With no room for a request, the reply that frees one wakes what waits to be sent.
        let room = self.has_room();
        let connection = match self.phase {
            Phase::Waiting => vec![self.retry_at],
            Phase::Open => {
                let mut times = vec![self.dead_at()];
                if self.may_ping() {
                    times.push(self.last_sent.saturating_add(self.options.keep_alive));
                }
                if self.challenge_asked && !self.challenge_in_flight() {
                    times.push(self.connected_at.saturating_add(CHALLENGE_WAIT));
                }
                if self.options.when == When::Interval {
                    times.push(self.next_heads_at);
                }
                times
            }
            Phase::Connecting => vec![self.connect_by()],
            Phase::Off => Vec::new(),
        };
        let connected = self.phase == Phase::Open;
        let databases = self
            .databases
            .values()
            .filter_map(|db| db.wakes_at(connected, room));
        let pairings = self.pairings.wakes_at(self.phase == Phase::Open && room);
        connection
            .into_iter()
            .chain(databases)
            .chain(pairings)
            .min()
    }

    /// Takes in one event at `now` (milliseconds) and returns what the caller does, in order.
    ///
    /// # Errors
    ///
    /// [`Failed`] when the random source has no random bytes to give (for a login, a
    /// signature or a seal): it holds the actions of the event up to that point, which the
    /// caller still carries out. The machine's state is whole, and the step that failed is
    /// tried again at the next event.
    pub fn handle<R: RandomSource + ?Sized>(
        &mut self,
        event: Event<'_>,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<R::Error>> {
        let mut out = Vec::new();
        self.take_queued(&mut out);
        let result = self.take_event(event, now, random, &mut out);
        self.take_queued(&mut out);
        match result {
            Ok(()) => Ok(out),
            Err(error) => Err(Failed {
                actions: out,
                error,
            }),
        }
    }

    /// Actions the databases made outside the actions of an event's steps.
    fn take_queued(&mut self, out: &mut Vec<Action>) {
        for db in self.databases.values_mut() {
            out.extend(db.take_queued());
        }
    }

    /// Asks to remove the current devices `devices` from a database (`spec/sync.md` section
    /// 7.7). The request is kept ([`Action::Change`]) and shown in
    /// [`Status::change`](super::Status::change) until the relay has the removal. It is signed
    /// while connected, once this device holds what the relay had of those devices when it
    /// answered next, or got nothing more of it for two minutes; with `anyway`, without waiting
    /// for that. Returns what the caller does, as [`Connection::handle`] does. The devices each
    /// removed device added stay current; the status names them
    /// ([`DeviceStatus::added`](super::DeviceStatus::added)) for the app to offer removing them
    /// too.
    ///
    /// # Errors
    ///
    /// [`Failed`], holding the actions up to the failure, which the caller still carries out,
    /// and as its error: [`SendError::Refused`] with [`crate::Error::InvalidValue`] for an
    /// unknown database, a device not current, or while a leave or a reset is pending, or
    /// [`crate::Error::DeviceRemoved`] when this device is removed; [`SendError::Random`] when
    /// the random source fails: the request stays, and is tried again at the next event.
    pub fn remove_devices<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        devices: &[Fingerprint],
        anyway: bool,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        self.lifecycle_step(sync_id, now, random, |db, out| {
            db.remove_devices(devices, anyway, out)
                .map_err(SendError::Refused)
        })
    }

    /// Asks to leave a database (7.7). Kept and shown as a removal is. The `removeDevice` is made
    /// once every own transaction is stored by the relay (the app stops writing to the database
    /// and may end the batching window) and another current device has reported that it holds
    /// everything this one holds; with `anyway`, without that report: what only this device
    /// holds is then lost to the others. The database stops once the relay has it; another
    /// device rotates. This device's earlier keys
    /// ([`DeviceStatus::earlier_keys_of_this_device`](super::DeviceStatus::earlier_keys_of_this_device))
    /// are not removed with it: another copy may use them, and the app removes them if the
    /// person says so.
    ///
    /// # Errors
    ///
    /// As [`Connection::remove_devices`]; [`crate::Error::InvalidValue`] while a removal or a
    /// reset is pending.
    pub fn leave<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        anyway: bool,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        self.lifecycle_step(sync_id, now, random, |db, out| {
            db.leave(anyway, out).map_err(SendError::Refused)
        })
    }

    /// Gives up the removal, leave or reset that is pending
    /// ([`Status::change`](super::Status::change)), if it is not signed yet.
    ///
    /// # Errors
    ///
    /// As [`Connection::remove_devices`]; [`crate::Error::InvalidValue`] when none is pending,
    /// or it is on its way: the relay may have it already.
    pub fn cancel_change<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        self.lifecycle_step(sync_id, now, random, |db, out| {
            db.cancel_change(out).map_err(SendError::Refused)
        })
    }

    /// Asks for a reset of a database with the recovery words (7.8): `identity` is the
    /// identity's keys, derived from them, and `keep` the devices the reset keeps besides this
    /// one. Kept and shown as a removal is, and waits as one does for the batches of the devices
    /// that go, or not, with `anyway`. Then the database logs in as the identity, fetches the list the relay holds,
    /// makes the reset from it and sends it, forgets `identity` and logs in again as this device.
    /// A device of `keep` removed meanwhile is not kept. If a device that stays added one this
    /// device did not know, nothing is signed and
    /// [`Notice::ResetNotMade`](super::Notice::ResetNotMade) says so: the app shows the list
    /// again and asks.
    ///
    /// `identity` is kept in memory only: after a restart before the relay has the reset,
    /// [`Action::IdentityNeeded`] asks for it again: give it with [`Connection::send_reset`].
    ///
    /// # Errors
    ///
    /// As [`Connection::remove_devices`]; [`crate::Error::DeviceRemoved`] also when `keep` names
    /// a removed device, which must be paired again as a new one; [`crate::Error::InvalidValue`]
    /// also when `identity` is not the database's, `keep` names a device no entry adds, or a
    /// leave or a removal already signed is pending.
    pub fn reset<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        identity: PrivateKeys,
        keep: &[Fingerprint],
        anyway: bool,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        self.lifecycle_step(sync_id, now, random, |db, out| {
            db.reset(identity, keep, anyway, out)
                .map_err(SendError::Refused)
        })
    }

    /// New device keys for a database (7.9): after [`Action::NewKeysNeeded`], or when the core
    /// found the database copied or restored. The caller keeps `device` as the database's keys
    /// and the old ones until [`Action::ForgetPreviousKeys`]; the core writes under the device
    /// id derived from `device` from now on ([`crate::device_list::device_id`]).
    ///
    /// # Errors
    ///
    /// As [`Connection::remove_devices`]; [`crate::Error::InvalidValue`] also when an entry
    /// already adds `device`.
    pub fn replace_keys<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        device: PrivateKeys,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        self.lifecycle_step(sync_id, now, random, |db, out| {
            db.replace_keys(device, random, out)
        })
    }

    /// Starts a recovery with the recovery words (7.3), for a device whose core holds no data:
    /// `identity` is the identity's keys, derived from them, and `device` the keys this device
    /// made for the database, whose seeds the caller keeps to store once the database is found.
    /// The connection, once started, asks the relay which databases the identity created. With
    /// one, or with `wanted` among them, it syncs that database from then on
    /// ([`RecoveryUpdate::Joining`]); any other end is told with [`Action::Recovery`] too, and
    /// forgets the keys given. Returns what the caller does first, as [`Connection::handle`]
    /// does.
    ///
    /// `identity` is kept in memory only: after a restart before the relay has the entry that
    /// adds this device, [`Action::IdentityNeeded`] asks for it again: give it with
    /// [`Connection::send_reset`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidValue`] while another recovery looks for its database, or when this
    /// connection already syncs `wanted`.
    pub fn find_database<R: RandomSource + ?Sized>(
        &mut self,
        identity: PrivateKeys,
        device: PrivateKeys,
        wanted: Option<SyncId>,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, crate::Error> {
        if self.lookup.is_some() || wanted.is_some_and(|id| self.databases.contains_key(&id)) {
            return Err(crate::Error::InvalidValue);
        }
        self.lookup = Some(Lookup::new(identity, device, wanted));
        Ok(self.first_actions(now, random))
    }

    /// The relay answered the recovery's last request.
    fn looked<R: RandomSource + ?Sized>(
        &mut self,
        body: Body,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) {
        let Some(mut lookup) = self.lookup.take() else {
            return;
        };
        match lookup.reply(body) {
            Looked::Ask(body) => {
                self.lookup = Some(lookup);
                self.send(body, Request::Lookup, now, out);
            }
            Looked::Found(sync_id) if !self.databases.contains_key(&sync_id) => {
                let Lookup {
                    identity, device, ..
                } = lookup;
                let update = RecoveryUpdate::Joining {
                    sync_id,
                    identity: identity.public_keys().fingerprint(),
                };
                self.add(DatabaseSync::recover(sync_id, identity, device));
                out.push(Action::Recovery(update));
            }
            Looked::Found(_) => out.push(Action::Recovery(RecoveryUpdate::Failed {
                error: RecoveryError::NotFound,
            })),
            Looked::Over(update) => out.push(Action::Recovery(update)),
            Looked::Unexpected => {
                // Told as `offline` once the connection is closed.
                self.lookup = Some(lookup);
                self.fail(now, random, out);
            }
        }
    }

    /// The identity's keys again, from the recovery words, for a reset or a recovery that waits
    /// after a restart ([`Action::IdentityNeeded`], 7.3 and 7.8), which then goes on.
    ///
    /// # Errors
    ///
    /// As [`Connection::remove_devices`]; [`crate::Error::InvalidValue`] when nothing waits
    /// for them or `identity` is not the database's.
    pub fn send_reset<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        identity: PrivateKeys,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        self.lifecycle_step(sync_id, now, random, |db, _| {
            db.give_identity(identity).map_err(SendError::Refused)
        })
    }

    /// A current device makes a pairing code for a database (`spec/sync.md` section 9), for
    /// the app to show: as bytes for a QR code, or as text to type, with what the caller does
    /// first, as [`Connection::handle`] returns it. The pairing then reads and writes the
    /// relay's mailbox over this connection, once it is started. [`Action::Pairing`] tells the
    /// app when a device asks to join ([`PairingUpdate::AsksToJoin`]), and how the pairing
    /// ends. It lasts `pairingLifetime` (10 minutes by default), in memory only. A failure of
    /// the random source after the code is made is tried again at the next event, as in
    /// [`Connection::handle`].
    ///
    /// # Errors
    ///
    /// [`SendError::Refused`] with [`crate::Error::DeviceRemoved`] when this device is removed,
    /// or [`crate::Error::InvalidValue`] for an unknown database, one still joining, or while a
    /// reset, a change of keys or a leave is under way; [`SendError::Random`] when the random
    /// source fails (nothing is started).
    pub fn start_pairing<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        kind: CodeKind,
        now: u64,
        random: &R,
    ) -> Result<(PairingId, PairingCode, Vec<Action>), SendError<R::Error>> {
        let db = self
            .databases
            .get(sync_id)
            .ok_or(SendError::Refused(crate::Error::InvalidValue))?;
        db.check_can_pair().map_err(SendError::Refused)?;
        let identity = db.device_list().identity();
        let held = db.batch_vector().clone();
        let (id, code) = self
            .pairings
            .start_existing(kind, *sync_id, identity, held, now, random)
            .map_err(SendError::Random)?;
        Ok((id, code, self.first_actions(now, random)))
    }

    /// What the caller does after a pairing starts: its first request, with whatever else is
    /// due. A failure of the random source is tried again at the next event.
    fn first_actions<R: RandomSource + ?Sized>(&mut self, now: u64, random: &R) -> Vec<Action> {
        let mut out = Vec::new();
        self.take_queued(&mut out);
        self.tick(now, random, &mut out);
        let _ = self.pump(now, random, &mut out);
        self.take_queued(&mut out);
        out
    }

    /// A new device reads a pairing code (`spec/sync.md` section 9), with `device`, the keys it
    /// made for the database: the caller keeps their seeds, to store the keys with the database
    /// once it joins. The core must hold no data for the database: once confirmed, it joins on
    /// this connection (the app checks the database is empty before it reads the code).
    /// Returns the pairing and the keys' fingerprint, for the app to show part of it beside the
    /// part the current device shows, with what the caller does first, as
    /// [`Connection::start_pairing`] does. The pairing then runs over this connection, once it
    /// is started; [`Action::Pairing`] tells the app the comparison code
    /// of a typed code ([`PairingUpdate::Compare`]), and when the database joins
    /// ([`PairingUpdate::Joining`]): the connection then syncs it.
    ///
    /// # Errors
    ///
    /// [`SendError::Refused`] with [`crate::Error::InvalidValue`] for a code that cannot be
    /// read (a typed code of another length or with other characters, section 9.2), or one
    /// naming a database this connection already syncs; [`crate::Error::UnsupportedVersion`]
    /// for a scanned code of a later version; [`SendError::Random`] when the random source
    /// fails.
    pub fn pair_with_code<R: RandomSource + ?Sized>(
        &mut self,
        code: CodeInput<'_>,
        device: PrivateKeys,
        now: u64,
        random: &R,
    ) -> Result<(PairingId, Fingerprint, Vec<Action>), SendError<R::Error>> {
        if let CodeInput::Scanned(bytes) = code
            && let Ok(read) = crate::pairing::ScannedCode::read(bytes)
            && self.databases.contains_key(&read.sync_id)
        {
            return Err(SendError::Refused(crate::Error::InvalidValue));
        }
        let fingerprint = device.public_keys().fingerprint();
        let id = self.pairings.start_new(code, device, now, random)?;
        Ok((id, fingerprint, self.first_actions(now, random)))
    }

    /// The app confirms a pairing after [`PairingUpdate::AsksToJoin`] (on the current device:
    /// the person saw the same part of the fingerprint, and with a typed code the same
    /// comparison code, on both screens), or after [`PairingUpdate::Compare`] (on the new
    /// device). The current device adds the new one with an `addDevice` and grants of every
    /// epoch key it holds; the new device joins. Returns what the caller does, as
    /// [`Connection::handle`] does.
    ///
    /// # Errors
    ///
    /// [`Failed`], holding the actions up to the failure, and as its error:
    /// [`SendError::Refused`] with [`crate::Error::InvalidValue`] for a pairing that is not
    /// waiting for a confirmation or whose lifetime passed, or, ending the pairing, for a
    /// device already in the list or as [`Connection::start_pairing`] when the database can no
    /// longer add a device; [`SendError::Random`] when the random source fails (the pairing
    /// still waits, and may be confirmed again).
    pub fn confirm_pairing<R: RandomSource + ?Sized>(
        &mut self,
        pairing: PairingId,
        now: u64,
        random: &R,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        let mut out = Vec::new();
        self.take_queued(&mut out);
        let result = match self.pairings.confirm(pairing, now) {
            Err(error) => Err(SendError::Refused(error)),
            Ok(Confirmed::Add { sync_id, keys }) => {
                let added = match self.databases.get_mut(&sync_id) {
                    None => Err(SendError::Refused(crate::Error::InvalidValue)),
                    Some(db) => db
                        .add_paired_device(&keys, random, &mut out)
                        .map(|hash| (hash, db.batch_vector().clone())),
                };
                match added {
                    Ok((hash, held)) => {
                        self.pairings.added(pairing, hash, held);
                        Ok(())
                    }
                    Err(SendError::Refused(error)) => {
                        // The database cannot add this device: the pairing ends.
                        let _ = self.pairings.cancel(pairing);
                        Err(SendError::Refused(error))
                    }
                    Err(error) => Err(error),
                }
            }
            Ok(Confirmed::Join(joining, update)) => {
                self.join_paired(pairing, *joining, update, &mut out);
                Ok(())
            }
        }
        .and_then(|()| {
            self.tick(now, random, &mut out);
            self.pump(now, random, &mut out).map_err(SendError::Random)
        });
        self.take_queued(&mut out);
        match result {
            Ok(()) => Ok(out),
            Err(error) => Err(Failed {
                actions: out,
                error,
            }),
        }
    }

    /// Ends a pairing that is still going, on either side: nothing more is read or written,
    /// and nothing more is added. The other side's pairing runs out of time. Returns the
    /// device the current device already added, if it confirmed before: it stays added (once
    /// the relay stores it), and the new device cannot learn it, so the app may offer to remove
    /// it.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidValue`] for a pairing that is not going.
    pub fn cancel_pairing(
        &mut self,
        pairing: PairingId,
    ) -> Result<Option<Fingerprint>, crate::Error> {
        let added = self.pairings.cancel(pairing)?;
        self.forget_ended_adds();
        Ok(added)
    }

    /// The databases forget the paired `addDevice` entries no pairing waits for any more.
    fn forget_ended_adds(&mut self) {
        let waited = self
            .pairings
            .waiting_adds()
            .into_iter()
            .map(|(_, _, hash)| hash)
            .collect();
        for db in self.databases.values_mut() {
            db.keep_paired_adds(&waited);
        }
    }

    /// Stops syncing a database on this connection: it is forgotten, with what waits for it.
    fn drop_database(&mut self, sync_id: &SyncId) {
        self.databases.remove(sync_id);
        self.tokens.remove(sync_id);
        self.login_queue.retain(|queued| queued != sync_id);
        self.creating.remove(sync_id);
    }

    /// The new device has what it needs to join: the database joins on this connection (7.3).
    fn join_paired(
        &mut self,
        pairing: PairingId,
        joining: Joining,
        update: PairingUpdate,
        out: &mut Vec<Action>,
    ) {
        let update = if self.databases.contains_key(&joining.sync_id) {
            PairingUpdate::Failed {
                error: PairingError::InvalidValue,
                added: None,
            }
        } else {
            self.add(DatabaseSync::join(joining));
            update
        };
        out.push(Action::Pairing { pairing, update });
    }

    /// Runs one step of a database's lifetime, then sends what is due. On an error the
    /// actions made up to it are kept, as [`Connection::handle`] keeps them.
    fn lifecycle_step<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: &SyncId,
        now: u64,
        random: &R,
        step: impl FnOnce(&mut DatabaseSync, &mut Vec<Action>) -> Result<(), SendError<R::Error>>,
    ) -> Result<Vec<Action>, Failed<SendError<R::Error>>> {
        let mut out = Vec::new();
        self.take_queued(&mut out);
        let result = match self.databases.get_mut(sync_id) {
            None => Err(SendError::Refused(crate::Error::InvalidValue)),
            Some(db) => step(db, &mut out),
        }
        .and_then(|()| {
            self.tick(now, random, &mut out);
            self.pump(now, random, &mut out).map_err(SendError::Random)
        });
        self.take_queued(&mut out);
        match result {
            Ok(()) => Ok(out),
            Err(error) => Err(Failed {
                actions: out,
                error,
            }),
        }
    }

    fn take_event<R: RandomSource + ?Sized>(
        &mut self,
        event: Event<'_>,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        match event {
            Event::Start => {
                if self.phase == Phase::Off {
                    for db in self.databases.values_mut() {
                        db.started();
                    }
                    self.connect(now, out);
                }
            }
            Event::Stop => {
                if matches!(self.phase, Phase::Open | Phase::Connecting) {
                    out.push(Action::Close);
                }
                self.forget_connection();
                self.phase = Phase::Off;
            }
            Event::Connected => {
                if self.phase == Phase::Connecting {
                    self.opened(now);
                }
            }
            Event::Closed => self.closed(now, random),
            Event::Received(bytes) => {
                if self.phase == Phase::Open {
                    self.last_received = now;
                    self.received(bytes, now, random, out);
                }
            }
            Event::Timer => {}
            Event::Transactions {
                sync_id,
                transactions,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.own_transactions(transactions, now);
                }
            }
            Event::Applied {
                sync_id,
                version_vector,
                refused,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.applied(version_vector, &refused, out);
                }
            }
            Event::Flush { sync_id } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.flush_window();
                }
            }
            Event::SyncNow => {
                for db in self.databases.values_mut() {
                    db.flush_window();
                    db.sync_now();
                }
                if self.phase == Phase::Waiting {
                    self.connect(now, out);
                }
            }
            Event::ClearNotices { sync_id } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.clear_notices(out);
                }
            }
            Event::Admission { sync_id, admission } => {
                if self.phase == Phase::Open
                    && let Some(db) = self.databases.get_mut(&sync_id)
                {
                    db.admission_given(admission, now);
                }
            }
            Event::AppendEntries {
                sync_id,
                entries,
                grants,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id)
                    && let Err(error) = db.append(entries, grants, out)
                {
                    db.set_error(error.name(), None, None);
                }
            }
            event @ (Event::CoreState { .. }
            | Event::OwnCompared { .. }
            | Event::OwnBatchesRead { .. }
            | Event::IdNotOwned { .. }
            | Event::SetAside { .. }
            | Event::LeftStays { .. }
            | Event::Uploads { .. }) => self.core_event(event, out),
            event @ (Event::SnapshotMade { .. }
            | Event::SnapshotNotMade { .. }
            | Event::SnapshotLoaded { .. }
            | Event::SnapshotCompared { .. }
            | Event::SnapshotNotLoaded { .. }) => self.snapshot_event(event, now, out),
        }
        self.tick(now, random, out);
        self.pump(now, random, out)
    }

    /// The events that tell what the core holds.
    fn core_event(&mut self, event: Event<'_>, out: &mut Vec<Action>) {
        match event {
            Event::CoreState {
                sync_id,
                version_vector,
                schema,
                quarantined,
                refused,
                set_aside,
                copied,
                brought,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.core_holds(version_vector);
                    db.core_state(schema, quarantined, refused, set_aside);
                    db.ids_copied(copied);
                    db.writes_brought(brought);
                }
            }
            Event::OwnCompared {
                sync_id,
                device_id,
                number,
                made_here,
                holds_all,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.own_compared(device_id, number, made_here, holds_all, out);
                }
            }
            Event::OwnBatchesRead {
                sync_id,
                device_id,
                batches,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.own_batches_read(device_id, batches);
                }
            }
            Event::IdNotOwned { sync_id } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.id_not_owned();
                }
            }
            Event::SetAside {
                sync_id,
                transactions,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.notice(Notice::Quarantined {
                        transactions,
                        reason: QuarantineReason::Removed,
                    });
                }
            }
            Event::LeftStays { sync_id, device_id } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.left_stays(&device_id, out);
                }
            }
            Event::Uploads { sync_id, wait } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.uploads_wait(wait);
                }
            }
            _ => {}
        }
    }

    fn connect(&mut self, now: u64, out: &mut Vec<Action>) {
        self.phase = Phase::Connecting;
        self.connecting_since = now;
        out.push(Action::Connect);
    }

    /// When a connection that has not opened is given up (4.2): a relay or a network may take
    /// it and never answer.
    fn connect_by(&self) -> u64 {
        self.connecting_since
            .saturating_add(self.options.reply_timeout.max(OPEN_WAIT))
    }

    fn opened(&mut self, now: u64) {
        self.phase = Phase::Open;
        // The relay sends a challenge on opening a WebSocket (4.2): the first login waits for
        // it, for a while, rather than asking for another.
        self.challenge_asked = true;
        self.connected_at = now;
        self.last_sent = now;
        self.last_received = now;
        self.next_heads_at = now.saturating_add(self.options.interval);
    }

    /// The connection closed: requests in flight are lost; the machine waits a random time up
    /// to the backoff, at least what the relay asked, and connects again (4.2). Without random
    /// bytes it waits the whole backoff. The waits spread devices out but do not by themselves
    /// keep within the relay's logins a minute (section 14): its `rateLimited` sets the wait.
    fn closed<R: RandomSource + ?Sized>(&mut self, now: u64, random: &R) {
        if !matches!(self.phase, Phase::Open | Phase::Connecting) {
            return;
        }
        let first = self.requests.values().min_by_key(|w| w.order);
        self.goes_last = first.and_then(|waiting| match &waiting.request {
            Request::Database(sync_id, _) => Some(*sync_id),
            _ => None,
        });
        for waiting in self.requests.values() {
            if let Request::Database(sync_id, requested) = &waiting.request
                && let Some(db) = self.databases.get_mut(sync_id)
            {
                db.cut_off(requested);
            }
        }
        if self.phase == Phase::Open && now.saturating_sub(self.connected_at) >= STEADY {
            self.backoff = self.options.reconnect.first;
        }
        let mut bytes = [0; 8];
        let wait = match random.fill_random(&mut bytes) {
            Ok(()) => u64::from_le_bytes(bytes) % self.backoff.saturating_add(1),
            Err(_) => self.backoff,
        };
        self.retry_at = now.saturating_add(wait).max(self.least_retry_at);
        self.backoff = self
            .backoff
            .saturating_mul(2)
            .min(self.options.reconnect.max);
        self.forget_connection();
        self.phase = Phase::Waiting;
    }

    fn forget_connection(&mut self) {
        // A token belongs to the session the connection logged in: it goes with it.
        self.tokens.clear();
        self.requests.clear();
        self.nonce = None;
        self.challenge_asked = false;
        self.login_queue.clear();
        self.logging_in = None;
        self.creating.clear();
        if let Some(lookup) = &mut self.lookup {
            lookup.connection_closed();
        }
        self.pairings.connection_closed();
        for db in self.databases.values_mut() {
            db.connection_closed();
        }
    }

    /// Closes the connection after a fault, and waits before connecting again.
    fn fail<R: RandomSource + ?Sized>(&mut self, now: u64, random: &R, out: &mut Vec<Action>) {
        out.push(Action::Close);
        self.closed(now, random);
    }

    /// Whether another request may wait for its reply.
    fn has_room(&self) -> bool {
        self.requests.len() < MAX_WAITING_REQUESTS
    }

    /// Whether a ping may go: it leaves a place for a request, and with that many waiting, their
    /// replies show that the relay lives.
    fn may_ping(&self) -> bool {
        self.requests.len() + 1 < MAX_WAITING_REQUESTS
    }

    fn challenge_in_flight(&self) -> bool {
        self.requests
            .values()
            .any(|w| matches!(w.request, Request::Challenge))
    }

    /// When the connection is given up (4.2): `deadAfter` with no message, or `replyTimeout`
    /// after a request's turn came. Both are longer while a message is waited for that was not
    /// done in time before and cannot be smaller ("Slow links").
    ///
    /// A device sees whole messages only, so a relay that sends one a few bytes at a time looks
    /// like a slow link. These times bound it: one reply is waited for at most
    /// `LONGEST_WAIT`, or the option if that is longer, and only replies to the requests before
    /// it, at most 31, start its time again.
    fn dead_at(&self) -> u64 {
        let (up, down) = self.large_waiting();
        let time = |option: u64| {
            let up = if up {
                self.patience_up
            } else {
                Patience::default()
            };
            let down = if down {
                self.patience_down
            } else {
                Patience::default()
            };
            up.stretch(down.stretch(option))
        };
        let silent = self
            .last_received
            .saturating_add(time(self.options.dead_after));
        let oldest = self.requests.values().map(|w| w.since).min();
        oldest.map_or(silent, |since| {
            silent.min(since.saturating_add(time(self.options.reply_timeout)))
        })
    }

    /// The time a message has before the connection is given up, with no longer wait.
    fn message_time(&self) -> u64 {
        self.options.dead_after.min(self.options.reply_timeout)
    }

    /// The way of the large message that the device cannot make smaller which `waiting` may be,
    /// or its reply: entries, grants and reports have no size to ask for, and one batch goes
    /// whole.
    fn large_way(&self, waiting: &Waiting) -> Option<Way> {
        let Request::Database(sync_id, requested) = &waiting.request else {
            return None;
        };
        let db = self.databases.get(sync_id)?;
        let long = may_take_longer(waiting.length, self.message_time());
        match requested {
            Requested::Batches | Requested::Conflict(..) | Requested::LookAgain(..) => {
                db.fetches_least().then_some(Way::Down)
            }
            Requested::Entries | Requested::Grants | Requested::Reports => Some(Way::Down),
            Requested::Put(sent) | Requested::PutAgain(sent) => {
                (long && (sent.len() == 1 || db.sends_least())).then_some(Way::Up)
            }
            Requested::Append { .. } => long.then_some(Way::Up),
            _ => None,
        }
    }

    /// Whether such a message is waited for, to the relay and from it.
    fn large_waiting(&self) -> (bool, bool) {
        let ways = || self.requests.values().filter_map(|w| self.large_way(w));
        (
            ways().any(|way| way == Way::Up),
            ways().any(|way| way == Way::Down),
        )
    }

    /// Whether no database here has anything on its way or due, or waits for its login's turn.
    fn is_quiet(&self) -> bool {
        self.phase == Phase::Open
            && self.logging_in.is_none()
            && self.login_queue.is_empty()
            && self.creating.is_empty()
            && self.databases.values().all(DatabaseSync::is_quiet)
    }

    /// A reply of `length` bytes to `waiting` came. The wait of the requests after it starts
    /// now; one sent before it that still waits was passed over, and its time runs on. What the
    /// two messages say of the link's speed sets how much goes at once from now on.
    fn note_reply(&mut self, waiting: &Waiting, length: u64, now: u64) {
        for later in self.requests.values_mut() {
            if later.order > waiting.order {
                later.since = now;
            }
        }
        let elapsed = now.saturating_sub(waiting.since);
        let time = self.message_time();
        self.patience_up.moved(waiting.length, elapsed, time);
        self.patience_down.moved(length, elapsed, time);
        if elapsed <= time / 4
            && let Request::Database(sync_id, requested) = &waiting.request
            && let Some(db) = self.databases.get_mut(sync_id)
        {
            db.moved_quickly(requested, waiting.length, length);
        }
    }

    /// Timers: connecting again after the backoff, a connection that never opened, keepalive, a
    /// dead connection or a reply that never came, the pushed challenge that never came, and the
    /// interval.
    fn tick<R: RandomSource + ?Sized>(&mut self, now: u64, random: &R, out: &mut Vec<Action>) {
        for db in self.databases.values_mut() {
            db.snapshot_tick(now);
            db.waits_tick(now);
            db.drop_old_waiting(now);
        }
        for (pairing, sync_id, hash) in self.pairings.waiting_adds() {
            let Some(db) = self.databases.get_mut(&sync_id) else {
                self.pairings.add_answered(pairing, false, now, out);
                continue;
            };
            match db.take_paired_add(&hash) {
                None => {}
                Some(AddAnswer::Stored) => self.pairings.add_answered(pairing, true, now, out),
                Some(AddAnswer::Refused) => self.pairings.add_answered(pairing, false, now, out),
                Some(AddAnswer::Outdated(keys)) => match db.add_paired_device(&keys, random, out) {
                    Ok(hash) => {
                        let held = db.batch_vector().clone();
                        self.pairings.added(pairing, hash, held);
                    }
                    Err(_) => self.pairings.add_answered(pairing, false, now, out),
                },
            }
        }
        self.pairings.tick(now, out);
        self.forget_ended_adds();
        for db in self.databases.values_mut() {
            for (fingerprint, stored) in db.take_restored_adds() {
                let (error, added) = if stored {
                    (PairingError::Interrupted, Some(fingerprint))
                } else {
                    (PairingError::AddRefused, None)
                };
                let pairing = self.pairings.new_id();
                let update = PairingUpdate::Failed { error, added };
                out.push(Action::Pairing { pairing, update });
            }
        }
        let not_added: Vec<SyncId> = self
            .databases
            .iter()
            .filter(|(_, db)| db.join_failed())
            .map(|(&sync_id, _)| sync_id)
            .collect();
        for sync_id in not_added {
            self.drop_database(&sync_id);
            out.push(Action::JoinFailed {
                sync_id,
                error: PairingError::NotAdded,
            });
        }
        match self.phase {
            Phase::Waiting if now >= self.retry_at => self.connect(now, out),
            Phase::Connecting if now >= self.connect_by() => self.fail(now, random, out),
            Phase::Open if now >= self.dead_at() => {
                let (up, down) = self.large_waiting();
                if up {
                    self.patience_up.longer(self.message_time());
                }
                if down {
                    self.patience_down.longer(self.message_time());
                }
                self.fail(now, random, out);
            }
            Phase::Open => {
                if self.challenge_asked
                    && !self.challenge_in_flight()
                    && now >= self.connected_at.saturating_add(CHALLENGE_WAIT)
                {
                    self.send(Body::GetChallenge, Request::Challenge, now, out);
                }
                if self.may_ping() && now >= self.last_sent.saturating_add(self.options.keep_alive)
                {
                    self.send(Body::Ping, Request::Ping, now, out);
                }
                if self.options.when == When::Interval && now >= self.next_heads_at {
                    self.next_heads_at = now.saturating_add(self.options.interval);
                    for db in self.databases.values_mut() {
                        db.ask_for_heads();
                    }
                }
            }
            _ => {}
        }
        if self.lookup.as_ref().is_some_and(Lookup::is_lost) {
            self.lookup = None;
            let error = RecoveryError::Offline;
            out.push(Action::Recovery(RecoveryUpdate::Failed { error }));
        }
    }

    /// Sends what is due: `createDatabase` for new databases, logins, and each open
    /// database's next request.
    fn pump<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        if self.phase != Phase::Open {
            return Ok(());
        }
        let mut creates = Vec::new();
        let mut ids: Vec<SyncId> = self.databases.keys().copied().collect();
        let after = ids.partition_point(|id| self.goes_last.is_some_and(|last| *id <= last));
        ids.rotate_left(after);
        for sync_id in &ids {
            let db = self.databases.get_mut(sync_id).expect("listed");
            if db.is_new() {
                if !self.creating.contains(sync_id)
                    && let Some(body) = db.create_request(now, out)
                {
                    creates.push((*sync_id, body));
                }
            } else {
                self.queue_login(sync_id, now);
            }
        }
        for (sync_id, body) in creates {
            self.creating.insert(sync_id);
            self.send(
                body,
                Request::Database(sync_id, Requested::Create),
                now,
                out,
            );
        }
        self.try_login(now, random, out)?;
        // Mailbox requests need no login (9.4).
        let room = MAX_WAITING_REQUESTS.saturating_sub(self.requests.len());
        for (id, body) in self.pairings.requests(now, room) {
            self.send(body, Request::Pairing(id), now, out);
        }
        for &sync_id in &ids {
            if !self.has_room() {
                break;
            }
            let db = self.databases.get_mut(&sync_id).expect("listed");
            db.prepare(now, random, out)?;
            if let Some((body, requested)) = db.next_request(now) {
                if let Requested::Put(sent) = &requested {
                    db.batches_go(sent, out);
                }
                self.send(body, Request::Database(sync_id, requested), now, out);
            }
        }
        // A database whose reset is due logs in as the identity now.
        for sync_id in &ids {
            self.queue_login(sync_id, now);
        }
        self.try_login(now, random, out)?;
        // All that was large came through: a connection that dies from now on is found in the
        // normal time.
        if self.is_quiet() {
            self.patience_up = Patience::default();
            self.patience_down = Patience::default();
        }
        Ok(())
    }

    /// Queues the login of a database that wants one.
    fn queue_login(&mut self, sync_id: &SyncId, now: u64) {
        let db = self.databases.get_mut(sync_id).expect("listed");
        if db.wants_login(now)
            && self.logging_in != Some(*sync_id)
            && !self.login_queue.contains(sync_id)
        {
            db.hold_over();
            self.login_queue.push_back(*sync_id);
        }
    }

    /// Logs the next database in, with the challenge's nonce, or asks for a fresh challenge:
    /// one login per nonce (7.1).
    fn try_login<R: RandomSource + ?Sized>(
        &mut self,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) -> Result<(), R::Error> {
        let looks = self.lookup.as_ref();
        if self.logging_in.is_some() || looks.is_some_and(Lookup::is_logging_in) {
            return Ok(());
        }
        let lookup = looks.filter(|lookup| lookup.wants_login());
        let next = self.login_queue.front().copied();
        if lookup.is_none() && next.is_none() {
            return Ok(());
        }
        // A connection has one nonce at a time, and `getChallenge` replaces it: while one is
        // asked for, the nonce held may be stale already.
        if self.challenge_asked {
            return Ok(());
        }
        match self.nonce {
            Some((nonce, at)) if now.saturating_sub(at) < NONCE_LIFETIME => {
                if let Some(lookup) = lookup {
                    let body = login(&lookup.identity, &self.origin, &nonce, &[], random)?;
                    self.nonce = None;
                    self.lookup.iter_mut().for_each(Lookup::login_sent);
                    self.send(body, Request::Lookup, now, out);
                    return Ok(());
                }
                let sync_id = next.expect("checked above");
                let db = &self.databases[&sync_id];
                let keys = db.login_keys();
                let body = login(keys, &self.origin, &nonce, &[sync_id], random)?;
                self.login_signer = Some(keys.public_keys().fingerprint());
                self.nonce = None;
                self.login_queue.pop_front();
                self.logging_in = Some(sync_id);
                self.send(body, Request::Database(sync_id, Requested::Login), now, out);
            }
            _ => {
                self.nonce = None;
                self.challenge_asked = true;
                self.send(Body::GetChallenge, Request::Challenge, now, out);
            }
        }
        Ok(())
    }

    fn send(&mut self, body: Body, request: Request, now: u64, out: &mut Vec<Action>) {
        let id = self.request_id();
        let bytes = Message::new(id, body).encode();
        self.sent += 1;
        let waiting = Waiting {
            request,
            order: self.sent,
            since: now,
            length: bytes.len() as u64,
        };
        self.requests.insert(id, waiting);
        out.push(Action::Send(bytes));
        self.last_sent = now;
    }

    /// A request id not used by a request still waiting: from 1 to 2³² − 1.
    fn request_id(&mut self) -> u32 {
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.checked_add(1).unwrap_or(1);
            if !self.requests.contains_key(&id) {
                return id;
            }
        }
    }

    /// A message from the relay.
    fn received<R: RandomSource + ?Sized>(
        &mut self,
        bytes: &[u8],
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) {
        let Ok(Message { request_id, body }) = Message::decode(bytes) else {
            return self.fail(now, random, out);
        };
        // A `ping` from the relay carries the relay's own id, which may equal one of the
        // device's (5.1): it is echoed and matches no request.
        if body == Body::Ping {
            out.push(Action::Send(Message::new(request_id, Body::Pong).encode()));
            self.last_sent = now;
            return;
        }
        let request = if request_id == 0 {
            None
        } else {
            self.requests.remove(&request_id).map(|waiting| {
                self.note_reply(&waiting, bytes.len() as u64, now);
                waiting.request
            })
        };
        match (request, body) {
            (request @ (None | Some(Request::Challenge)), Body::Challenge { version, nonce }) => {
                if version != 1 {
                    return self.fail(now, random, out);
                }
                // A challenge pushed while the device's own `getChallenge` waits is replaced
                // by its reply: the device logs in only after that (7.1).
                if request.is_some() || !self.challenge_in_flight() {
                    self.challenge_asked = false;
                }
                self.nonce = Some((nonce, now));
            }
            (None, Body::Heads { databases }) => {
                // A push starts an exchange only in `live` mode; otherwise the heads count
                // for the status, and the interval or the app starts the exchange.
                let live = self.options.when == When::Live;
                for heads in databases {
                    if let Some(db) = self.databases.get_mut(&heads.sync_id) {
                        db.on_heads(heads, live);
                    }
                }
            }
            (None, Body::Goodbye { retry_after, .. }) => {
                self.least_retry_at = now.saturating_add(retry_after.min(MAX_RETRY_WAIT));
                self.fail(now, random, out);
            }
            (Some(Request::Database(sync_id, requested)), body) => {
                self.reply(sync_id, requested, body, now, random, out);
            }
            (Some(Request::Pairing(id)), body) => match self.pairings.reply(id, body, now, out) {
                Replied::Nothing => {}
                Replied::Join(joining, update) => self.join_paired(id, *joining, update, out),
                Replied::Unexpected => self.fail(now, random, out),
            },
            (Some(Request::Lookup), body) => self.looked(body, now, random, out),
            // A pong, a reply to a request no longer waiting (sent before a login again), or
            // a push this version does not expect: nothing to do.
            (Some(Request::Ping), Body::Pong) | (None, _) => {}
            // A reply of the wrong type for its request.
            (Some(_), _) => self.fail(now, random, out),
        }
    }

    /// A reply to a database's request.
    #[expect(clippy::too_many_lines, reason = "one arm for each kind of reply")]
    fn reply<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: SyncId,
        requested: Requested,
        body: Body,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) {
        let Some(db) = self.databases.get_mut(&sync_id) else {
            // The database was dropped while its request was in flight.
            if matches!(requested, Requested::Login) {
                self.logging_in = None;
            }
            return;
        };
        if !matches!(requested, Requested::Create | Requested::Login) {
            db.reply_came();
        }
        match (requested, body) {
            (requested, body) if is_about_snapshots(&requested, &body) => {
                self.snapshot_reply(sync_id, &requested, body, now, random, out);
            }
            (Requested::Create, body) if is_created(&body) => {
                db.created(out);
                self.creating.remove(&sync_id);
            }
            (Requested::Login, Body::LoginResult { results, token, .. }) => {
                self.logging_in = None;
                match results.get(&sync_id) {
                    Some(0) => {
                        db.logged_in();
                        if let Some(signer) = self.login_signer.take() {
                            self.tokens
                                .insert(sync_id, (SessionToken::new(token), signer));
                        }
                    }
                    Some(&code) => self.login_failed(sync_id, code, &Value::Null, now, random, out),
                    None => self.fail(now, random, out),
                }
            }
            (Requested::Login, Body::Error { code, value }) => {
                self.logging_in = None;
                self.login_failed(sync_id, code, &value, now, random, out);
            }
            (Requested::Heads, Body::Heads { databases }) => {
                for heads in databases {
                    if heads.sync_id == sync_id {
                        db.on_heads(heads, true);
                    }
                }
            }
            (Requested::Append { entries, grants }, Body::Results { results })
                if results.len() == entries + grants =>
            {
                db.appended(entries, grants, &results, now, out);
            }
            (
                Requested::Entries,
                Body::Entries {
                    sync_id: id,
                    entries,
                    more,
                },
            ) if id == sync_id => db.on_entries(&entries, more, now, out),
            (
                Requested::Grants,
                Body::Grants {
                    sync_id: id,
                    grants,
                    more,
                },
            ) if id == sync_id => db.on_grants(&grants, more, out),
            (
                Requested::Batches,
                Body::Batches {
                    sync_id: id,
                    batches,
                    more,
                },
            ) if id == sync_id => db.on_batches(batches, more, now, out),
            (Requested::Put(sent), Body::Results { results }) if results.len() == sent.len() => {
                db.on_put_results(&sent, &results, now, out);
            }
            (Requested::PutAgain(sent), Body::Results { results })
                if results.len() == sent.len() =>
            {
                db.on_again_results(&sent, &results, now, out);
            }
            (
                Requested::LookAgain(device_id, number),
                Body::Batches {
                    sync_id: id,
                    batches,
                    ..
                },
            ) if id == sync_id => db.on_look_again(device_id, number, &batches, out),
            (
                Requested::Conflict(device_id, number),
                Body::Batches {
                    sync_id: id,
                    batches,
                    more,
                },
            ) if id == sync_id => {
                db.on_conflict_batches(device_id, number, &batches, more, now, out);
            }
            (
                Requested::Reports,
                Body::Reports {
                    sync_id: id,
                    reports,
                },
            ) if id == sync_id => db.on_reports(&reports, now, out),
            (Requested::Report, Body::Ok) => db.report_stored(out),
            // A refused report is not sent again: another is made, after the interval (8.1).
            (Requested::Report, Body::Error { code, .. }) if report_refusal(code).is_some() => {
                db.report_refused(report_refusal(code).expect("checked above"));
            }
            (requested, Body::Error { code, value }) => {
                match &requested {
                    // Sent again by `pump` once the hold is over.
                    Requested::Create => {
                        self.creating.remove(&sync_id);
                    }
                    // Asked again after the hold: nothing else would ask.
                    Requested::Heads => db.ask_for_heads(),
                    _ => {}
                }
                self.request_failed(sync_id, &requested, code, &value, now, random, out);
            }
            _ => self.fail(now, random, out),
        }
    }

    /// An event about snapshots (`spec/sync.md` section 8.4).
    fn snapshot_event(&mut self, event: Event<'_>, now: u64, out: &mut Vec<Action>) {
        match event {
            Event::SnapshotMade {
                sync_id,
                snapshot_id,
                address,
                size,
                content,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.snapshot_made(snapshot_id, address, size, content, out);
                }
            }
            Event::SnapshotNotMade {
                sync_id,
                snapshot_id,
                too_large,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.snapshot_not_made(snapshot_id, too_large);
                }
            }
            Event::SnapshotLoaded {
                sync_id,
                snapshot_id,
                frontier,
                version_vector,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.snapshot_loaded(snapshot_id, &frontier, &version_vector, out);
                }
            }
            Event::SnapshotCompared {
                sync_id,
                snapshot_id,
                compared,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.snapshot_compared(snapshot_id, &compared, now, out);
                }
            }
            Event::SnapshotNotLoaded {
                sync_id,
                snapshot_id,
                reason,
            } => {
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.snapshot_not_loaded(snapshot_id, reason, now);
                }
            }
            _ => {}
        }
    }

    /// A reply about snapshots (8.4): `snapshotRequired` for batches asked for, the relay's
    /// current snapshot, or the answer to `putSnapshot`. Refusals the device answers itself hold
    /// nothing back; others go on as for any request.
    fn snapshot_reply<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: SyncId,
        requested: &Requested,
        body: Body,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) {
        let Some(db) = self.databases.get_mut(&sync_id) else {
            return;
        };
        match (requested, body) {
            (Requested::Batches, Body::Error { value, .. }) => db.snapshot_required(&value, now),
            (
                Requested::Snapshot,
                Body::Snapshot {
                    sync_id: id,
                    header,
                },
            ) if id == sync_id => {
                db.on_snapshot(header, now, out);
            }
            (Requested::PutSnapshot, Body::Ok) => db.snapshot_stored(out),
            (Requested::PutSnapshot, Body::Error { code, value }) => {
                let known = ErrorCode::from_code(code).unwrap_or(ErrorCode::Internal);
                if db.snapshot_refused(known, &value, now, out) {
                    self.request_failed(sync_id, requested, code, &value, now, random, out);
                }
            }
            (_, Body::Error { code, value }) => {
                self.request_failed(sync_id, requested, code, &value, now, random, out);
            }
            _ => self.fail(now, random, out),
        }
    }

    /// A login refused for one database (7.1), with the value of the `error` that refused it: `notDevice` and
    /// `unknownDatabase` while joining are tried again a little later, by that database alone
    /// (the partner's `createDatabase` or entry may not be stored yet), and so is `notDevice` when
    /// this device's own list says that it is current; a retry code
    /// (`rateLimited` among them) holds that database alone back for the wait given, or
    /// `retryLater`, and the connection, shared with other databases, stays open; codes to log
    /// in again close the connection and wait; other codes stop the database until the app
    /// asks again.
    fn login_failed<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: SyncId,
        code: u64,
        value: &Value,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) {
        let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::Internal);
        let db = self
            .databases
            .get_mut(&sync_id)
            .expect("a database's request");
        if code == ErrorCode::NotDevice && db.is_confirming_keys() {
            // After a restart the new keys logged in, and the relay says it does not know them:
            // the old keys log in again and ask for the entry adding them, which decides (7.9).
            db.new_keys_login_refused(out);
            return;
        }
        if code == ErrorCode::NotDevice && db.needs_words_to_go_on() {
            return;
        }
        if matches!(code, ErrorCode::NotDevice | ErrorCode::UnknownDatabase) && db.is_joining() {
            // Only this database waits: the connection, shared with others, stays open.
            db.not_added_yet(code, now);
            return;
        }
        if code == ErrorCode::NotDevice && db.was_added() {
            // The relay lost the entry that adds this device: another device brings it back (7.5).
            db.not_added_yet(code, now);
            return;
        }
        match code.handling() {
            Handling::Retry => {
                let wait = match value {
                    Value::Uint(wait) => (*wait).clamp(MIN_RETRY, MAX_RETRY_WAIT),
                    _ => self.options.retry_later,
                };
                let until = now.saturating_add(wait);
                db.hold_until(until);
                db.set_error(code.name(), Some(code), Some(until));
            }
            Handling::Login => {
                self.fail(now, random, out);
                let retry_at = self.retry_at;
                if let Some(db) = self.databases.get_mut(&sync_id) {
                    db.set_error(code.name(), Some(code), Some(retry_at));
                }
            }
            _ => db.stop(code),
        }
    }

    /// An `error` reply to a database's request (section 13). `unauthenticated` and
    /// `sessionExpired` log in again; a retry code holds that database back for the time given
    /// (the connection, shared with other databases, stays open); a code to fix, or to report
    /// for one item, holds it back and tries again later; a code that is about the whole
    /// database stops it until the app asks again. Refused batches and reports hold back only
    /// the asking for them: the database's own changes still go. Batches the relay has no room for
    /// hold back nothing else.
    #[expect(clippy::too_many_arguments, reason = "the parts of one refusal")]
    fn request_failed<R: RandomSource + ?Sized>(
        &mut self,
        sync_id: SyncId,
        requested: &Requested,
        code: u64,
        value: &Value,
        now: u64,
        random: &R,
        out: &mut Vec<Action>,
    ) {
        let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::Internal);
        if code.handling() == Handling::Login {
            return self.fail(now, random, out);
        }
        let Some(db) = self.databases.get_mut(&sync_id) else {
            return;
        };
        let wait = match (code.handling(), value) {
            (Handling::Retry, Value::Uint(wait)) => (*wait).clamp(MIN_RETRY, MAX_RETRY_WAIT),
            _ => self.options.retry_later,
        };
        if let (Requested::Put(sent) | Requested::PutAgain(sent), ErrorCode::QuotaExceeded) =
            (requested, code)
        {
            db.put_has_no_room(sent, now);
        } else if stops_the_database(code) {
            db.stop(code);
        } else {
            let until = now.saturating_add(wait);
            db.refused(requested, code, until);
            db.set_error(code.name(), Some(code), Some(until));
        }
    }
}

/// Whether `origin` is an origin as RFC 6454 section 6.2 serialises it: scheme, lowercase
/// host, a port that is not the scheme's default, and no path.
fn is_serialized_origin(origin: &str) -> bool {
    let (rest, default_port) = if let Some(rest) = origin.strip_prefix("https://") {
        (rest, "443")
    } else if let Some(rest) = origin.strip_prefix("http://") {
        (rest, "80")
    } else {
        return false;
    };
    // An IPv6 host is in brackets, and holds colons of its own.
    let (host, port) = if rest.starts_with('[') {
        let Some(close) = rest.find(']') else {
            return false;
        };
        let (host, after) = rest.split_at(close + 1);
        match after.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if after.is_empty() => (host, None),
            None => return false,
        }
    } else {
        match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        }
    };
    let port_ok = port.is_none_or(|port| {
        port != default_port && !port.starts_with('0') && port.parse::<u16>().is_ok()
    });
    let host_ok = !host.is_empty()
        && host.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'.' | b'-' | b'[' | b']' | b':')
        });
    host_ok && port_ok
}

#[cfg(test)]
#[test]
fn origins_must_be_serialised() {
    for good in [
        "https://relay.example.org",
        "http://localhost:8080",
        "https://[::1]:8443",
        "https://10.0.0.1",
    ] {
        assert!(is_serialized_origin(good), "{good}");
    }
    for bad in [
        "https://Relay.example.org",
        "https://relay.example.org/",
        "https://relay.example.org:443",
        "http://relay.example.org:80",
        "wss://relay.example.org",
        "https://",
        "https://relay.example.org:x",
        "https://relay.example.org:080",
    ] {
        assert!(!is_serialized_origin(bad), "{bad}");
    }
}

/// Whether the reply to `createDatabase` says the database exists: `ok`, or
/// `databaseExists` when an earlier request whose reply was lost stored it (the login tells).
fn is_created(body: &Body) -> bool {
    match body {
        Body::Ok => true,
        Body::Error { code, .. } => *code == ErrorCode::DatabaseExists.code(),
        _ => false,
    }
}

/// Whether a reply is about snapshots (8.4): `snapshotRequired` for batches asked for, or the
/// answer to `fetchSnapshot` or `putSnapshot`.
fn is_about_snapshots(requested: &Requested, body: &Body) -> bool {
    match (requested, body) {
        (Requested::Batches, Body::Error { code, .. }) => {
            *code == ErrorCode::SnapshotRequired.code()
        }
        (Requested::Snapshot | Requested::PutSnapshot, _) => true,
        _ => false,
    }
}

/// The code of a refused report that the device notes and goes on from: any but those that
/// log in again or say to wait.
fn report_refusal(code: u64) -> Option<ErrorCode> {
    ErrorCode::from_code(code)
        .filter(|code| !matches!(code.handling(), Handling::Login | Handling::Retry))
}

/// Whether an error is about the database as a whole, not one request or item: the device
/// cannot go on with it until the app changes something (section 13, "report").
fn stops_the_database(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::BadLogin
            | ErrorCode::NotDevice
            | ErrorCode::DeviceRemoved
            | ErrorCode::UnknownDatabase
            | ErrorCode::AdmissionRefused
            | ErrorCode::QuotaExceeded
            | ErrorCode::UnsupportedVersion
            | ErrorCode::UnsupportedSuite
    )
}
