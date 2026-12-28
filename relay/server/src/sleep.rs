//! A relay whose host drops its memory while its sockets stay open, as a serverless platform
//! does after some quiet seconds ("sleep"): each connection's state as bytes that the host keeps
//! with the socket ([`Relay::save_connection`]), a new relay that takes them back
//! ([`Relay::restore_connection`], then [`Relay::woke`]), and until when the host must not let it
//! sleep, since it would forget what still counts ([`Relay::awake_until`]).
//!
//! The bytes hold the address given to [`Relay::connect`]. The relay must not store IP addresses
//! (`spec/sync.md` section 10.1), so a host that writes the bytes to disk gives [`Relay::connect`]
//! something else in their place, the same for the same address, which does not tell the address.
//! They hold the app's own token too, if [`Relay::connect`] got one: such a host gives none, and has
//! no access hook that needs it.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use crate::access::Access;
use crate::relay::{Connection, ConnectionId, Relay, Session};
use crate::settings::TOKEN_AFTER_CLOSE;
use crate::store::RelayStore;

/// The form of the bytes: a relay with another form does not take them, and the device connects
/// again.
const FORM: u8 = 1;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// The state of `connection`, for [`Relay::restore_connection`]; `None` when it is not open.
    #[must_use]
    pub fn save_connection(&self, connection: ConnectionId) -> Option<Vec<u8>> {
        let c = self.connections.get(&connection)?;
        let mut out = vec![FORM];
        bytes(&mut out, c.address.to_string().as_bytes());
        optional(&mut out, c.app_token.as_deref());
        out.push(u8::from(c.nonce.is_some()));
        if let Some((nonce, at)) = &c.nonce {
            out.extend(nonce);
            out.extend(at.to_be_bytes());
        }
        count(&mut out, c.sessions.len());
        for (id, session) in &c.sessions {
            out.extend(id);
            out.extend(session.signer);
            out.push(u8::from(session.identity));
        }
        optional(&mut out, c.identity.as_ref().map(<[u8; 32]>::as_slice));
        count(&mut out, c.tokens.len());
        for (hash, expires) in &c.tokens {
            out.extend(hash);
            out.extend(expires.to_be_bytes());
        }
        out.extend(c.heard.to_be_bytes());
        out.extend(c.asked.to_be_bytes());
        out.extend(c.last_push.unwrap_or(0).to_be_bytes());
        out.extend(c.silence_check.to_be_bytes());
        count(&mut out, c.pending_push.len());
        for id in &c.pending_push {
            out.extend(id);
        }
        Some(out)
    }

    /// Takes back a connection saved by [`Relay::save_connection`]. False when `saved` is not one
    /// or has another form: the host then closes the socket, and the device connects again.
    #[must_use]
    pub fn restore_connection(&mut self, connection: ConnectionId, saved: &[u8]) -> bool {
        let mut from = Reader(saved);
        let Some(open) = read(&mut from).filter(|_| from.0.is_empty()) else {
            return false;
        };
        self.connections.insert(connection, open);
        self.schedule(connection);
        true
    }

    /// The relay woke, and every connection still open is restored. A token whose connection is
    /// not among them ends within 10 minutes (7.1 step 4): the connection may have gone while
    /// nothing was told of it, as when the host itself started again.
    ///
    /// # Errors
    ///
    /// The store's error: the host must not go on with this relay, but wake it again.
    pub fn woke(&mut self, now: u64) -> Result<(), S::Error> {
        let until = now + TOKEN_AFTER_CLOSE;
        let open: BTreeSet<_> = self
            .connections
            .values()
            .flat_map(|c| c.tokens.iter().map(|(token, _)| *token))
            .collect();
        // Written to the store: what [`Relay::start`] keeps in memory, the next sleep forgets.
        for token in self.store.sessions_after(until)? {
            if !open.contains(&token)
                && let Some(mut session) = self.store.session(&token)?
            {
                session.expires = until;
                self.store.put_session(&token, session)?;
            }
        }
        self.find_mailbox_due(now);
        Ok(())
    }

    /// Until when the host must keep the relay in memory, when it lets it sleep after `quiet`
    /// milliseconds with nothing to do; `None` when it may sleep. What it would forget no longer
    /// counts by then: the requests of an address or a device that used so much of its limit that
    /// forgetting them every `quiet` milliseconds would let it pass the limit, and the time given
    /// to removals to come first (6.7). It does not count the databases created a day from an
    /// address ([`Settings::databases_per_address`](crate::Settings::databases_per_address)): a
    /// relay with that limit must not sleep.
    #[must_use]
    pub fn awake_until(&self, quiet: u64, now: u64) -> Option<u64> {
        let removals = self.removals_first.values().copied().max();
        self.limits
            .awake_until(&self.settings, quiet, now)
            .into_iter()
            .chain(removals)
            .max()
            .filter(|until| *until > now)
    }
}

fn count(out: &mut Vec<u8>, count: usize) {
    out.extend((count as u64).to_be_bytes());
}

fn bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    count(out, bytes.len());
    out.extend(bytes);
}

fn optional(out: &mut Vec<u8>, value: Option<&[u8]>) {
    out.push(u8::from(value.is_some()));
    bytes(out, value.unwrap_or_default());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(head)
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_be_bytes)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.u64()?).ok()?;
        self.take(length)
    }
    /// What [`optional`] wrote: whether there is a value, and its bytes.
    fn optional(&mut self) -> Option<(bool, &'a [u8])> {
        let is_some = self.array::<1>()? == [1];
        Some((is_some, self.bytes()?))
    }
}

fn read(from: &mut Reader<'_>) -> Option<Connection> {
    if from.array()? != [FORM] {
        return None;
    }
    let address: IpAddr = std::str::from_utf8(from.bytes()?).ok()?.parse().ok()?;
    let (is_some, token) = from.optional()?;
    let app_token = is_some.then(|| token.to_vec());
    let nonce = if from.array::<1>()? == [1] {
        Some((from.array()?, from.u64()?))
    } else {
        None
    };
    let mut sessions = BTreeMap::new();
    for _ in 0..from.u64()? {
        let id = from.array()?;
        let signer = from.array()?;
        let identity = from.array::<1>()? == [1];
        sessions.insert(id, Session { signer, identity });
    }
    let identity = match from.optional()? {
        (true, bytes) => Some(bytes.try_into().ok()?),
        (false, _) => None,
    };
    let mut tokens = Vec::new();
    for _ in 0..from.u64()? {
        tokens.push((from.array()?, from.u64()?));
    }
    let (heard, asked) = (from.u64()?, from.u64()?);
    let last_push = Some(from.u64()?).filter(|at| *at > 0);
    let silence_check = from.u64()?;
    let mut pending_push = BTreeSet::new();
    for _ in 0..from.u64()? {
        pending_push.insert(from.array()?);
    }
    Some(Connection {
        address,
        app_token,
        nonce,
        sessions,
        identity,
        tokens,
        heard,
        asked,
        last_push,
        pending_push,
        silence_check,
        scheduled: u64::MAX,
    })
}
