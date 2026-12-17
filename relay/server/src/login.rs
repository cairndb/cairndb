//! Logging in (`spec/sync.md` section 7.1): challenges, the checks of a `login`, its sessions
//! and tokens, and `findDatabases` for the identity.

use std::collections::BTreeMap;

use cairndb_crypto::RandomSource;
use cairndb_sync::device_list::{Fingerprint, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, Value, check_login};

use crate::access::Access;
use crate::relay::{Answer, ConnectionId, Refusal, Relay, Session, internal, random_bytes, sha256};
use crate::settings::{NONCE_LIFETIME, TOKEN_LIFETIME};
use crate::store::{RelayStore, SessionRecord};

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `getChallenge`: a fresh nonce, which replaces the connection's last (7.1 step 1).
    pub(crate) fn challenge(
        &mut self,
        connection: ConnectionId,
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Result<Body, Refusal> {
        let nonce = random_bytes(random).ok_or(Refusal::new(ErrorCode::Internal))?;
        let open = self.connections.get_mut(&connection).expect("open");
        open.nonce = Some((nonce, now));
        Ok(Body::Challenge { version: 1, nonce })
    }

    /// `login` (7.1 step 3): the address's rate, the nonce, then for each sync id the database,
    /// the signer and its signature; then the app's access hook. A login whose every id fails
    /// is refused, and closes a connection on which nothing is open yet.
    pub(crate) fn login(
        &mut self,
        connection: ConnectionId,
        body: &Body,
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Answer {
        let reply = self.try_login(connection, body, now, random);
        let close = reply.is_err()
            && self
                .connections
                .get(&connection)
                .is_some_and(|c| c.sessions.is_empty() && c.identity.is_none());
        Answer {
            close,
            ..Answer::reply(reply)
        }
    }

    fn try_login(
        &mut self,
        connection: ConnectionId,
        body: &Body,
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Result<Body, Refusal> {
        let Body::Login {
            signer, sync_ids, ..
        } = body
        else {
            unreachable!("called for a login");
        };
        let open = self.connections.get_mut(&connection).expect("open");
        let address = open.address;
        // The nonce goes with the first login that names it, whatever comes of the login.
        let nonce = open.nonce.take();
        let per_minute = self.settings.logins_per_minute;
        if let Err(wait) = self.limits.login(address, per_minute, now) {
            return Err(Refusal::with(ErrorCode::RateLimited, Value::Uint(wait)));
        }
        let Some((nonce, sent)) = nonce.filter(|(_, sent)| now < sent + NONCE_LIFETIME) else {
            return Err(ErrorCode::Unauthenticated.into());
        };
        let _ = sent;
        if sync_ids.is_empty() {
            return self.identity_login(connection, body, signer, &nonce, now, random);
        }
        let mut results = BTreeMap::new();
        let mut opened = BTreeMap::new();
        for sync_id in sync_ids {
            match self.check_signer(body, signer, sync_id, sync_ids.len(), &nonce, now) {
                Ok(identity) => {
                    results.insert(*sync_id, 0);
                    opened.insert(
                        *sync_id,
                        Session {
                            signer: *signer,
                            identity,
                        },
                    );
                }
                Err(refusal) if refusal.code == ErrorCode::Internal => return Err(refusal),
                Err(refusal) => {
                    results.insert(*sync_id, refusal.code.code());
                }
            }
        }
        if opened.is_empty() {
            // Every id failed: the first id's code is the login's.
            let code = results
                .values()
                .next()
                .and_then(|c| ErrorCode::from_code(*c))
                .unwrap_or(ErrorCode::NotDevice);
            return Err(code.into());
        }
        let ids: Vec<SyncId> = opened.keys().copied().collect();
        self.allowed(connection, signer, &ids)?;
        let identity = opened.values().any(|s| s.identity);
        let (token, expires) = self.new_session(
            connection,
            SessionRecord {
                signers: opened.iter().map(|(id, s)| (*id, s.signer)).collect(),
                identity,
                expires: now + TOKEN_LIFETIME,
            },
            random,
        )?;
        let open = self.connections.get_mut(&connection).expect("open");
        open.sessions.extend(opened);
        Ok(Body::LoginResult {
            token,
            expires,
            results,
        })
    }

    /// One sync id of a login: the database, the signer current or its identity (a removed
    /// device within the race window too, 6.7), and the signature. Returns whether the signer
    /// is the identity.
    fn check_signer(
        &mut self,
        body: &Body,
        signer: &Fingerprint,
        sync_id: &SyncId,
        ids: usize,
        nonce: &[u8; 32],
        now: u64,
    ) -> Result<bool, Refusal> {
        let race_window = self.settings.race_window;
        let origin = self.settings.origin.clone();
        let db = self.database(sync_id)?;
        let identity = *signer == db.record.identity;
        if !identity {
            let state = db.list.state();
            // A device's keys belong to one database: its login opens exactly one.
            if ids > 1 {
                return Err(ErrorCode::NotDevice.into());
            }
            if state.removed().contains(signer) {
                if !db.within_race_window(signer, race_window, now) {
                    return Err(ErrorCode::DeviceRemoved.into());
                }
            } else if !state.is_current(signer) {
                return Err(ErrorCode::NotDevice.into());
            }
        }
        let keys = db
            .list
            .public_keys(signer)
            .ok_or(Refusal::new(ErrorCode::NotDevice))?;
        check_login(body, &origin, nonce, keys).map_err(|_| Refusal::new(ErrorCode::BadLogin))?;
        Ok(identity)
    }

    /// The identity's login with no sync ids (7.1): checked with the identity keys of a
    /// `create` that names it, so that it may find its databases.
    fn identity_login(
        &mut self,
        connection: ConnectionId,
        body: &Body,
        signer: &Fingerprint,
        nonce: &[u8; 32],
        now: u64,
        random: &(impl RandomSource + ?Sized),
    ) -> Result<Body, Refusal> {
        let databases = self.store.databases_of(signer).map_err(internal)?;
        let Some(sync_id) = databases.first() else {
            return Err(ErrorCode::NotDevice.into());
        };
        let origin = self.settings.origin.clone();
        let db = self.database(sync_id)?;
        let keys = db
            .list
            .public_keys(signer)
            .ok_or(Refusal::new(ErrorCode::NotDevice))?;
        check_login(body, &origin, nonce, keys).map_err(|_| Refusal::new(ErrorCode::BadLogin))?;
        self.allowed(connection, signer, &[])?;
        let (token, expires) = self.new_session(
            connection,
            SessionRecord {
                signers: BTreeMap::new(),
                identity: true,
                expires: now + TOKEN_LIFETIME,
            },
            random,
        )?;
        self.connections
            .get_mut(&connection)
            .expect("open")
            .identity = Some(*signer);
        Ok(Body::LoginResult {
            token,
            expires,
            results: BTreeMap::new(),
        })
    }

    /// The app's access hook on a login that passed the relay's checks.
    fn allowed(
        &self,
        connection: ConnectionId,
        signer: &Fingerprint,
        sync_ids: &[SyncId],
    ) -> Result<(), Refusal> {
        let app_token = self.connections[&connection].app_token.as_deref();
        if self.access.login(app_token, signer, sync_ids) {
            Ok(())
        } else {
            Err(ErrorCode::Unauthenticated.into())
        }
    }

    /// Stores a session under a fresh token, which holds 256 random bits (7.1 step 4).
    fn new_session(
        &mut self,
        connection: ConnectionId,
        session: SessionRecord,
        random: &(impl RandomSource + ?Sized),
    ) -> Result<([u8; 32], u64), Refusal> {
        let token = random_bytes(random).ok_or(Refusal::new(ErrorCode::Internal))?;
        let hash = sha256(&token);
        let expires = session.expires;
        self.store.put_session(&hash, session).map_err(internal)?;
        self.connections
            .get_mut(&connection)
            .expect("open")
            .tokens
            .push((hash, expires));
        Ok((token, expires))
    }

    /// `findDatabases` (7.1): the databases whose `create` names the identity logged in.
    pub(crate) fn find_databases(&self, connection: ConnectionId) -> Result<Body, Refusal> {
        let identity = self
            .connections
            .get(&connection)
            .and_then(|c| {
                c.identity
                    .or_else(|| c.sessions.values().find(|s| s.identity).map(|s| s.signer))
            })
            .ok_or(Refusal::new(ErrorCode::Unauthenticated))?;
        let sync_ids = self.store.databases_of(&identity).map_err(internal)?;
        Ok(Body::Databases { sync_ids })
    }
}
