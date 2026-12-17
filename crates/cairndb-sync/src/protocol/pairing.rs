//! The steps of pairing over the relay's mailbox (`spec/sync.md` section 9), on both sides: the
//! current device `E` that makes a code, and the new device `N` that reads it. Each pairing reads
//! and writes one slot at a time; what the app must see or decide comes back as
//! [`Action::Pairing`] with a [`PairingUpdate`].
//!
//! A pairing lives in memory only: it lasts `pairingLifetime` (10 minutes by default), and a
//! restart ends it (the app starts again). The [`Connection`](super::Connection) carries its
//! requests, which need no login (9.4), once the connection is started.

use std::collections::BTreeMap;

use cairndb_crypto::{Key, PrivateKeys, RandomSource};

use super::codes::{ErrorCode, Handling};
use super::database::Joining;
use super::events::Action;
use super::message::{Body, Value};
use super::options::{MAX_PAIRING_LIFETIME, MAX_RETRY_WAIT, SyncOptions};
use crate::device_list::{DeviceId, Fingerprint, Hash, KeyBytes, SyncId};
use crate::pairing::{
    Answer, Facts, MailboxId, ScannedCode, TypedCode, commitment, comparison_code, device_payload,
    open_commitment, open_slot_body, opening, read_device_payload, slot_body,
};

/// The first wait before reading an empty slot again, and after each step forward.
const FIRST_READ_WAIT: u64 = 1_000;
/// The longest wait between reads of an empty slot: a pairing reads at most about 8 times a
/// minute, within the relay's 60 mailbox requests a minute per address (section 14).
const MAX_READ_WAIT: u64 = 8_000;

/// A pairing's id on its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PairingId(pub u64);

/// The kind of code a current device makes (section 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeKind {
    /// Bytes to show as a QR code, for the new device to scan (9.1).
    Scanned,
    /// Twelve characters for the person to type on the new device (9.2).
    Typed,
}

/// A code for the app to show on the current device. CairnDB draws nothing. It holds the
/// pairing's secret: it does not compare (no `PartialEq`), and its `Debug` shows nothing.
#[derive(Clone)]
pub enum PairingCode {
    /// A scanned code's bytes (9.1), for example for a QR code.
    Scanned(Vec<u8>),
    /// A typed code's 12 characters (9.2), in capitals with no separators.
    Typed(String),
}

impl std::fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scanned(_) => f.write_str("Scanned(..)"),
            Self::Typed(_) => f.write_str("Typed(..)"),
        }
    }
}

/// A code as the new device read it.
#[derive(Clone, Copy)]
pub enum CodeInput<'a> {
    /// A scanned code's bytes.
    Scanned(&'a [u8]),
    /// A typed code, as the person typed it.
    Typed(&'a str),
}

impl std::fmt::Debug for CodeInput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scanned(_) => f.write_str("Scanned(..)"),
            Self::Typed(_) => f.write_str("Typed(..)"),
        }
    }
}

/// What the app sees or decides of a pairing (section 9), in [`Action::Pairing`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PairingUpdate {
    /// On the current device: a device asks to join. Show part of its fingerprint (for example
    /// its first 8 hexadecimal digits), which the new device's app shows too, and with a typed
    /// code the comparison code; then call
    /// [`Connection::confirm_pairing`](super::Connection::confirm_pairing) once the person saw
    /// the same on both screens, or [`Connection::cancel_pairing`](super::Connection::cancel_pairing).
    AsksToJoin {
        /// The new device's fingerprint.
        fingerprint: Fingerprint,
        /// With a typed code, the six-digit comparison code; with a scanned code, none.
        comparison: Option<String>,
    },
    /// On the new device, with a typed code: show the six-digit comparison code, and confirm
    /// once the person saw the same on both screens, or cancel.
    Compare {
        /// The comparison code.
        comparison: String,
    },
    /// On the current device: the new device is added, the relay having stored its
    /// `addDevice` (with a scanned code, the answer is in slot 2 too); the pairing is over.
    Added {
        /// The new device's fingerprint.
        fingerprint: Fingerprint,
    },
    /// On the new device: the database joins (`spec/sync.md` section 7.3), and the connection
    /// syncs it from now on. Keep these, with the keys given to
    /// [`Connection::pair_with_code`](super::Connection::pair_with_code), as the database's
    /// [`Stored`](super::Stored) (`device_ids` the one id derived from the keys, `created`
    /// true); the pairing is over. The database must be empty: the core refuses to join with
    /// one that holds data.
    Joining {
        /// The database's sync id.
        sync_id: SyncId,
        /// The identity's fingerprint.
        identity: Fingerprint,
        /// The partner's batch vector: the database is joining until it reaches it.
        target: BTreeMap<DeviceId, u64>,
        /// The hash of the partner's `addDevice` of this device, with a scanned code.
        added_by: Option<Hash>,
        /// The time (ms) by which the list must add this device: 10 minutes after the
        /// pairing's end. Not added by then, the join fails with
        /// [`PairingError::NotAdded`] ([`Action::JoinFailed`]).
        added_before: Option<u64>,
    },
    /// The pairing is over and no device joined through it: the error `pairingFailed`
    /// (`spec/data-model.md` section 10), with the reason.
    Failed {
        /// Why.
        error: PairingError,
        /// On the current device: the device was added (its `addDevice` made, and maybe
        /// stored) before the failure, and cannot learn it. The app may offer to remove it.
        added: Option<Fingerprint>,
    },
}

/// Why a pairing failed. Every reason is the error `pairingFailed`
/// ([`PairingError::name`]); [`PairingError::reason`] says which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PairingError {
    /// Its lifetime passed.
    Expired,
    /// Its lifetime passed, and a slot held a body that failed its check: the relay, or
    /// someone who saw the code, changed it.
    Tampered,
    /// A slot this device was to write already held other bytes (`slotTaken`): someone who saw
    /// the code wrote first.
    SlotTaken,
    /// The relay refused a mailbox request with an error to report (section 13).
    Relay(ErrorCode),
    /// On the new device, with a typed code: the code names a database this connection
    /// already syncs, or the database could not join.
    InvalidValue,
    /// On the current device: the relay refused the new device's `addDevice`.
    AddRefused,
    /// On the new device: it joined, but after 10 minutes from the pairing's end the relay
    /// showed that the device list does not add it ([`Action::JoinFailed`]).
    NotAdded,
    /// On the current device: it restarted after the app confirmed, before the relay stored
    /// the `addDevice`; the relay stored it since. The pairing itself was lost with the
    /// restart: `added` names the device, which the app may remove.
    Interrupted,
}

impl PairingError {
    /// The error's name, the same in every language: `pairingFailed`.
    #[must_use]
    pub fn name(self) -> &'static str {
        "pairingFailed"
    }

    /// Why, in a word the same in every language: `expired`, `tampered`, `slotTaken`,
    /// `invalidValue`, `addRefused`, `notAdded`, `interrupted`, or the name of the relay's
    /// error.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Tampered => "tampered",
            Self::SlotTaken => "slotTaken",
            Self::Relay(code) => code.name(),
            Self::InvalidValue => "invalidValue",
            Self::AddRefused => "addRefused",
            Self::NotAdded => "notAdded",
            Self::Interrupted => "interrupted",
        }
    }
}

/// What each side holds, by its kind of code, and how far it is.
enum Role {
    /// `E` with a scanned code.
    ExistingScanned {
        sync_id: SyncId,
        mac_key: Key,
        /// The new device's keys, from slot 1.
        keys: Option<KeyBytes>,
    },
    /// `E` with a typed code.
    ExistingTyped {
        sync_id: SyncId,
        /// `payloadE`, `rE` and `commitE`.
        payload: Vec<u8>,
        r: [u8; 32],
        commit: Hash,
        /// `commitN`, from slot 1.
        commit_new: Option<Hash>,
        /// The new device's keys and the comparison code, from slot 3.
        keys: Option<KeyBytes>,
        comparison: Option<String>,
    },
    /// `N` with a scanned code.
    NewScanned {
        device: PrivateKeys,
        sync_id: SyncId,
        identity: Fingerprint,
        mac_key: Key,
        /// `E`'s answer, from slot 2.
        answer: Option<Answer>,
    },
    /// `N` with a typed code.
    NewTyped {
        device: PrivateKeys,
        /// `payloadN`, `rN` and `commitN`.
        payload: Vec<u8>,
        r: [u8; 32],
        commit: Hash,
        /// `commitE`, from slot 2.
        commit_existing: Option<Hash>,
        /// `payloadE` and the comparison code, from slot 4.
        facts: Option<Facts>,
        comparison: Option<String>,
    },
}

/// The next thing a pairing does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// Read this slot until it holds a body that passes its check.
    Read(u8),
    /// Put this body in this slot.
    Put(u8, Vec<u8>),
    /// Wait for the app to confirm or cancel.
    Confirm,
    /// On `E`: wait for the relay to store the `addDevice` with this hash; with a scanned
    /// code, `held` then goes in slot 2.
    Stored {
        add_entry: Hash,
        held: BTreeMap<DeviceId, u64>,
    },
}

/// One pairing, on either side.
struct Pairing {
    mailbox: MailboxId,
    role: Role,
    step: Step,
    expires_at: u64,
    /// Not before this time is the next request sent.
    next_at: u64,
    wait: u64,
    in_flight: bool,
    /// A slot held a body that failed its check.
    tampered: bool,
    /// On `E`: the new device was added, before the relay stored it or slot 2 was put.
    added: Option<Fingerprint>,
}

/// What confirming a pairing asks of the connection.
pub(crate) enum Confirmed {
    /// On `E`: add the device with these keys to this database, then give the result to
    /// [`Pairings::added`].
    Add { sync_id: SyncId, keys: KeyBytes },
    /// On `N`: the database joins.
    Join(Box<Joining>, PairingUpdate),
}

/// What a reply did to a pairing that the connection carries on.
pub(crate) enum Replied {
    /// Nothing for the connection.
    Nothing,
    /// On `N`: the database joins.
    Join(Box<Joining>, PairingUpdate),
    /// A reply of another type than the request's: the connection is faulty.
    Unexpected,
}

/// The pairings of a connection.
pub(crate) struct Pairings {
    next: u64,
    active: BTreeMap<PairingId, Pairing>,
    /// `pairingLifetime`.
    lifetime: u64,
}

impl std::fmt::Debug for Pairings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairings")
            .field("active", &self.active.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Pairings {
    /// No pairings yet, with the lifetime of `options`.
    pub(crate) fn new(options: &SyncOptions) -> Self {
        Self {
            next: 0,
            active: BTreeMap::new(),
            lifetime: options.pairing_lifetime,
        }
    }

    /// `E` makes a code for the database `sync_id`, whose identity is `identity` and whose
    /// batch vector is `held` (for a typed code's `payloadE`).
    pub(crate) fn start_existing<R: RandomSource + ?Sized>(
        &mut self,
        kind: CodeKind,
        sync_id: SyncId,
        identity: Fingerprint,
        held: BTreeMap<DeviceId, u64>,
        now: u64,
        random: &R,
    ) -> Result<(PairingId, PairingCode), R::Error> {
        let (mailbox, role, step, code) = match kind {
            CodeKind::Scanned => {
                let code = ScannedCode::new(sync_id, identity, random)?;
                let role = Role::ExistingScanned {
                    sync_id,
                    mac_key: code.mac_key(),
                    keys: None,
                };
                (
                    code.mailbox(),
                    role,
                    Step::Read(1),
                    PairingCode::Scanned(code.encode()),
                )
            }
            CodeKind::Typed => {
                let code = TypedCode::new(random)?;
                let mut r = [0; 32];
                random.fill_random(&mut r)?;
                let payload = Facts {
                    sync_id,
                    identity,
                    held,
                }
                .encode();
                let role = Role::ExistingTyped {
                    sync_id,
                    commit: commitment(&payload, &r),
                    payload,
                    r,
                    commit_new: None,
                    keys: None,
                    comparison: None,
                };
                (
                    code.mailbox(),
                    role,
                    Step::Read(1),
                    PairingCode::Typed(code.text()),
                )
            }
        };
        Ok((self.insert(mailbox, role, step, now), code))
    }

    /// `N` reads a code and puts its first slot, with its new keys `device`.
    pub(crate) fn start_new<R: RandomSource + ?Sized>(
        &mut self,
        code: CodeInput<'_>,
        device: PrivateKeys,
        now: u64,
        random: &R,
    ) -> Result<PairingId, crate::SendError<R::Error>> {
        let payload = device_payload(&KeyBytes::of(device.public_keys()));
        let (mailbox, role, step) = match code {
            CodeInput::Scanned(bytes) => {
                let code = ScannedCode::read(bytes).map_err(crate::SendError::Refused)?;
                let mac_key = code.mac_key();
                let body = slot_body(&mac_key, 1, &payload);
                let role = Role::NewScanned {
                    device,
                    sync_id: code.sync_id,
                    identity: code.identity,
                    mac_key,
                    answer: None,
                };
                (code.mailbox(), role, Step::Put(1, body))
            }
            CodeInput::Typed(text) => {
                let code = TypedCode::read(text).map_err(crate::SendError::Refused)?;
                let mut r = [0; 32];
                random
                    .fill_random(&mut r)
                    .map_err(crate::SendError::Random)?;
                let commit = commitment(&payload, &r);
                let role = Role::NewTyped {
                    device,
                    payload,
                    r,
                    commit,
                    commit_existing: None,
                    facts: None,
                    comparison: None,
                };
                (code.mailbox(), role, Step::Put(1, commit.to_vec()))
            }
        };
        Ok(self.insert(mailbox, role, step, now))
    }

    /// A pairing id not given before on this connection.
    pub(crate) fn new_id(&mut self) -> PairingId {
        self.next += 1;
        PairingId(self.next)
    }

    fn insert(&mut self, mailbox: MailboxId, role: Role, step: Step, now: u64) -> PairingId {
        let id = self.new_id();
        self.active.insert(
            id,
            Pairing {
                mailbox,
                role,
                step,
                expires_at: now.saturating_add(self.lifetime),
                next_at: now,
                wait: FIRST_READ_WAIT,
                in_flight: false,
                tampered: false,
                added: None,
            },
        );
        id
    }

    /// Ends a pairing, if it is still going: nothing more is read or written. Gives the
    /// device it added, if it added one.
    pub(crate) fn cancel(&mut self, id: PairingId) -> Result<Option<Fingerprint>, crate::Error> {
        let pairing = self.active.remove(&id).ok_or(crate::Error::InvalidValue)?;
        Ok(pairing.added)
    }

    /// The app confirms a pairing that waits for it, and has time left.
    pub(crate) fn confirm(&mut self, id: PairingId, now: u64) -> Result<Confirmed, crate::Error> {
        let pairing = self.active.get_mut(&id).ok_or(crate::Error::InvalidValue)?;
        if pairing.step != Step::Confirm || now >= pairing.expires_at {
            return Err(crate::Error::InvalidValue);
        }
        match &mut pairing.role {
            Role::ExistingScanned { sync_id, keys, .. }
            | Role::ExistingTyped { sync_id, keys, .. } => Ok(Confirmed::Add {
                sync_id: *sync_id,
                keys: keys.clone().ok_or(crate::Error::InvalidValue)?,
            }),
            Role::NewTyped { .. } => {
                let pairing = self.active.remove(&id).expect("found above");
                pairing
                    .join()
                    .ok_or(crate::Error::InvalidValue)
                    .map(|(joining, update)| Confirmed::Join(Box::new(joining), update))
            }
            Role::NewScanned { .. } => Err(crate::Error::InvalidValue),
        }
    }

    /// On `E`, after [`Confirmed::Add`]: the `addDevice` with hash `add_entry` is made. The
    /// pairing waits for the relay to store it ([`Pairings::add_answered`]).
    pub(crate) fn added(&mut self, id: PairingId, add_entry: Hash, held: BTreeMap<DeviceId, u64>) {
        let Some(pairing) = self.active.get_mut(&id) else {
            return;
        };
        let fingerprint = match &pairing.role {
            Role::ExistingScanned { keys, .. } | Role::ExistingTyped { keys, .. } => {
                keys.as_ref().map(KeyBytes::fingerprint)
            }
            _ => None,
        };
        pairing.added = fingerprint;
        pairing.step = Step::Stored { add_entry, held };
    }

    /// The pairings waiting for the relay to store their `addDevice`: each with its database
    /// and the entry's hash.
    pub(crate) fn waiting_adds(&self) -> Vec<(PairingId, SyncId, Hash)> {
        self.active
            .iter()
            .filter_map(|(&id, pairing)| match (&pairing.step, &pairing.role) {
                (
                    Step::Stored { add_entry, .. },
                    Role::ExistingScanned { sync_id, .. } | Role::ExistingTyped { sync_id, .. },
                ) => Some((id, *sync_id, *add_entry)),
                _ => None,
            })
            .collect()
    }

    /// The relay stored the `addDevice` of a pairing waiting for it (`stored`), or refused it.
    /// Stored, with a scanned code the answer goes in slot 2, and with a typed code the
    /// pairing is over; refused, the pairing fails.
    pub(crate) fn add_answered(
        &mut self,
        id: PairingId,
        stored: bool,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        let Some(pairing) = self.active.get_mut(&id) else {
            return;
        };
        let Step::Stored { add_entry, held } = &pairing.step else {
            return;
        };
        if !stored {
            self.active.remove(&id);
            out.push(failed(id, PairingError::AddRefused, None));
            return;
        }
        let (add_entry, held) = (*add_entry, held.clone());
        let fingerprint = match &pairing.role {
            Role::ExistingScanned { keys, .. } | Role::ExistingTyped { keys, .. } => {
                keys.as_ref().map(KeyBytes::fingerprint)
            }
            _ => None,
        };
        let Some(fingerprint) = fingerprint else {
            return;
        };
        if let Role::ExistingScanned { mac_key, .. } = &pairing.role {
            let answer = Answer { add_entry, held }.encode();
            pairing.step = Step::Put(2, slot_body(mac_key, 2, &answer));
            pairing.next_at = now;
        } else {
            self.active.remove(&id);
            out.push(update(id, PairingUpdate::Added { fingerprint }));
        }
    }

    /// The next request of each pairing that has one due, with its pairing.
    pub(crate) fn requests(&mut self, now: u64, room: usize) -> Vec<(PairingId, Body)> {
        let mut requests = Vec::new();
        for (&id, pairing) in &mut self.active {
            if requests.len() >= room {
                break;
            }
            if pairing.in_flight || now < pairing.next_at {
                continue;
            }
            let body = match &pairing.step {
                Step::Read(slot) => Body::MailboxGet {
                    mailbox: pairing.mailbox,
                    slot: u64::from(*slot),
                },
                Step::Put(slot, body) => Body::MailboxPut {
                    mailbox: pairing.mailbox,
                    slot: u64::from(*slot),
                    body: body.clone(),
                },
                Step::Confirm | Step::Stored { .. } => continue,
            };
            pairing.in_flight = true;
            requests.push((id, body));
        }
        requests
    }

    /// The connection closed: requests in flight are sent again on the next one.
    pub(crate) fn connection_closed(&mut self) {
        for pairing in self.active.values_mut() {
            pairing.in_flight = false;
        }
    }

    /// Pairings whose lifetime passed end.
    pub(crate) fn tick(&mut self, now: u64, out: &mut Vec<Action>) {
        let expired: Vec<PairingId> = self
            .active
            .iter()
            .filter(|(_, pairing)| now >= pairing.expires_at)
            .map(|(&id, _)| id)
            .collect();
        for id in expired {
            let pairing = self.active.remove(&id).expect("listed");
            let error = if pairing.tampered {
                PairingError::Tampered
            } else {
                PairingError::Expired
            };
            out.push(failed(id, error, pairing.added));
        }
    }

    /// When a pairing next has something to do: a request to send (only when `open`, the
    /// connection being open) or its end.
    pub(crate) fn wakes_at(&self, open: bool) -> Option<u64> {
        self.active
            .values()
            .map(|pairing| {
                let waits = matches!(pairing.step, Step::Confirm | Step::Stored { .. });
                let request = open && !pairing.in_flight && !waits;
                if request {
                    pairing.next_at.min(pairing.expires_at)
                } else {
                    pairing.expires_at
                }
            })
            .min()
    }

    /// The relay's reply to a pairing's request.
    pub(crate) fn reply(
        &mut self,
        id: PairingId,
        body: Body,
        now: u64,
        out: &mut Vec<Action>,
    ) -> Replied {
        let Some(pairing) = self.active.get_mut(&id) else {
            // Cancelled, or ended, while the request was in flight.
            return Replied::Nothing;
        };
        pairing.in_flight = false;
        if now >= pairing.expires_at {
            // Too late: the relay may have deleted the mailbox, whose slots anyone who saw the
            // code may then write again. The next tick ends the pairing.
            return Replied::Nothing;
        }
        let step = pairing.step.clone();
        match (step, body) {
            (Step::Read(slot), Body::MailboxBody { body: Some(body) }) => {
                self.read(id, slot, &body, now, out)
            }
            (Step::Read(_), Body::MailboxBody { body: None }) => {
                pairing.read_later(now);
                Replied::Nothing
            }
            (Step::Put(slot, _), Body::Ok) => {
                self.put(id, slot, now, out);
                Replied::Nothing
            }
            (Step::Read(_) | Step::Put(..), Body::Error { code, value }) => {
                let code = ErrorCode::from_code(code).unwrap_or(ErrorCode::Internal);
                let error = match code {
                    ErrorCode::SlotTaken => Some(PairingError::SlotTaken),
                    code if matches!(code.handling(), Handling::Report | Handling::Drop) => {
                        Some(PairingError::Relay(code))
                    }
                    _ => None,
                };
                if let Some(error) = error {
                    let added = pairing.added;
                    self.active.remove(&id);
                    out.push(failed(id, error, added));
                } else {
                    let wait = match value {
                        Value::Uint(wait) if code.handling() == Handling::Retry => {
                            wait.clamp(1, MAX_RETRY_WAIT)
                        }
                        _ => MAX_READ_WAIT,
                    };
                    pairing.next_at = now.saturating_add(wait);
                }
                Replied::Nothing
            }
            _ => Replied::Unexpected,
        }
    }

    /// A body read from `slot`: the pairing moves on if it passes its check, and reads the slot
    /// again otherwise (9.1: a body that fails is ignored).
    fn read(
        &mut self,
        id: PairingId,
        slot: u8,
        body: &[u8],
        now: u64,
        out: &mut Vec<Action>,
    ) -> Replied {
        let pairing = self.active.get_mut(&id).expect("found by the caller");
        let moved = pairing.take_body(slot, body);
        let Some(next) = moved else {
            pairing.tampered = true;
            pairing.read_later(now);
            return Replied::Nothing;
        };
        pairing.step_forward(now);
        match next {
            Next::Step(step) => {
                pairing.step = step;
                if pairing.step == Step::Confirm
                    && let Some(shown) = pairing.shown()
                {
                    out.push(update(id, shown));
                }
                Replied::Nothing
            }
            Next::Join => {
                let pairing = self.active.remove(&id).expect("found above");
                match pairing.join() {
                    Some((joining, update)) => Replied::Join(Box::new(joining), update),
                    None => Replied::Nothing,
                }
            }
        }
    }

    /// `slot` was put: the pairing moves on.
    fn put(&mut self, id: PairingId, slot: u8, now: u64, out: &mut Vec<Action>) {
        let pairing = self.active.get_mut(&id).expect("found by the caller");
        pairing.step_forward(now);
        match (&pairing.role, slot) {
            (Role::ExistingScanned { .. }, 2) => {
                let fingerprint = pairing.added.expect("added before slot 2");
                self.active.remove(&id);
                out.push(update(id, PairingUpdate::Added { fingerprint }));
            }
            (Role::ExistingTyped { .. }, 4) => {
                pairing.step = Step::Confirm;
                if let Some(shown) = pairing.shown() {
                    out.push(update(id, shown));
                }
            }
            (Role::ExistingTyped { .. }, _) => pairing.step = Step::Read(3),
            (Role::NewScanned { .. }, _) | (Role::NewTyped { .. }, 1) => {
                pairing.step = Step::Read(2);
            }
            (Role::NewTyped { .. }, _) => pairing.step = Step::Read(4),
            (Role::ExistingScanned { .. }, _) => {}
        }
    }
}

/// Where a body that passed its check takes a pairing.
enum Next {
    Step(Step),
    /// `N` has what it needs to join.
    Join,
}

impl Pairing {
    /// Reads the empty or refused slot again after a while, waiting longer each time.
    fn read_later(&mut self, now: u64) {
        self.next_at = now.saturating_add(self.wait);
        self.wait = (self.wait * 2).min(MAX_READ_WAIT);
    }

    /// A step forward: the next request goes at once, and reads start again from the first
    /// wait.
    fn step_forward(&mut self, now: u64) {
        self.next_at = now;
        self.wait = FIRST_READ_WAIT;
    }

    /// Checks a body read from `slot` and keeps what it holds. `None` when it fails its check.
    fn take_body(&mut self, slot: u8, body: &[u8]) -> Option<Next> {
        match (&mut self.role, slot) {
            (Role::ExistingScanned { mac_key, keys, .. }, 1) => {
                let payload = open_slot_body(mac_key, 1, body)?;
                *keys = Some(checked_keys(&payload)?);
                Some(Next::Step(Step::Confirm))
            }
            (
                Role::ExistingTyped {
                    commit, commit_new, ..
                },
                1,
            ) => {
                let received: Hash = body.try_into().ok()?;
                // `E`'s own commitment, sent back by the relay, is not `N`'s.
                if received == *commit {
                    return None;
                }
                *commit_new = Some(received);
                Some(Next::Step(Step::Put(2, commit.to_vec())))
            }
            (
                Role::ExistingTyped {
                    payload,
                    r,
                    commit,
                    commit_new: Some(commit_new),
                    keys,
                    comparison,
                    ..
                },
                3,
            ) => {
                let (payload_new, r_new) = open_commitment(body, commit_new)?;
                *keys = Some(checked_keys(&payload_new)?);
                *comparison = Some(comparison_code(commit_new, commit, &r_new, r));
                Some(Next::Step(Step::Put(4, opening(payload, r))))
            }
            (
                Role::NewScanned {
                    mac_key, answer, ..
                },
                2,
            ) => {
                let payload = open_slot_body(mac_key, 2, body)?;
                *answer = Some(Answer::read(&payload).ok()?);
                Some(Next::Join)
            }
            (
                Role::NewTyped {
                    commit,
                    commit_existing,
                    payload,
                    r,
                    ..
                },
                2,
            ) => {
                let received: Hash = body.try_into().ok()?;
                // `N`'s own commitment, sent back by the relay, is not `E`'s.
                if received == *commit {
                    return None;
                }
                *commit_existing = Some(received);
                Some(Next::Step(Step::Put(3, opening(payload, r))))
            }
            (
                Role::NewTyped {
                    r,
                    commit,
                    commit_existing: Some(commit_existing),
                    facts,
                    comparison,
                    ..
                },
                4,
            ) => {
                let (payload_existing, r_existing) = open_commitment(body, commit_existing)?;
                *facts = Some(Facts::read(&payload_existing).ok()?);
                *comparison = Some(comparison_code(commit, commit_existing, r, &r_existing));
                Some(Next::Step(Step::Confirm))
            }
            _ => None,
        }
    }

    /// What the app sees when the pairing waits for its confirmation.
    fn shown(&self) -> Option<PairingUpdate> {
        match &self.role {
            Role::ExistingScanned {
                keys: Some(keys), ..
            } => Some(PairingUpdate::AsksToJoin {
                fingerprint: keys.fingerprint(),
                comparison: None,
            }),
            Role::ExistingTyped {
                keys: Some(keys),
                comparison: Some(comparison),
                ..
            } => Some(PairingUpdate::AsksToJoin {
                fingerprint: keys.fingerprint(),
                comparison: Some(comparison.clone()),
            }),
            Role::NewTyped {
                comparison: Some(comparison),
                ..
            } => Some(PairingUpdate::Compare {
                comparison: comparison.clone(),
            }),
            _ => None,
        }
    }

    /// On `N`, once it has `E`'s answer or facts: what the database joins with, and the update
    /// for the app. The list must add the device within 10 minutes after the pairing's end, the
    /// longest lifetime, whatever the partner's.
    fn join(self) -> Option<(Joining, PairingUpdate)> {
        let (device, sync_id, identity, target, added_by) = match self.role {
            Role::NewScanned {
                device,
                sync_id,
                identity,
                answer: Some(answer),
                ..
            } => (
                device,
                sync_id,
                identity,
                answer.held,
                Some(answer.add_entry),
            ),
            Role::NewTyped {
                device,
                facts: Some(facts),
                ..
            } => (device, facts.sync_id, facts.identity, facts.held, None),
            _ => return None,
        };
        // The longest lifetime, as the partner's may be longer than this device's.
        let added_before = Some(self.expires_at.saturating_add(MAX_PAIRING_LIFETIME));
        let update = PairingUpdate::Joining {
            sync_id,
            identity,
            target: target.clone(),
            added_by,
            added_before,
        };
        let joining = Joining {
            sync_id,
            identity,
            device,
            target,
            added_by,
            added_before,
        };
        Some((joining, update))
    }
}

fn checked_keys(payload: &[u8]) -> Option<KeyBytes> {
    let keys = read_device_payload(payload).ok()?;
    keys.check().ok()?;
    Some(keys)
}

fn update(pairing: PairingId, update: PairingUpdate) -> Action {
    Action::Pairing { pairing, update }
}

fn failed(pairing: PairingId, error: PairingError, added: Option<Fingerprint>) -> Action {
    update(pairing, PairingUpdate::Failed { error, added })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use cairndb_crypto::{PrivateKeys, Seeds};
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    use super::{CodeKind, PairingCode, PairingUpdate, Pairings};
    use crate::device_list::KeyBytes;
    use crate::pairing::{ScannedCode, device_payload, slot_body};
    use crate::protocol::events::Action;
    use crate::protocol::message::Body;
    use crate::protocol::options::SyncOptions;
    use crate::testing::Counter;

    /// A valid slot 1 that comes back at or after the pairing's lifetime is not taken: the
    /// mailbox may be gone and written again by someone who saw the code. Just before, it is.
    #[test]
    fn a_mailbox_reply_after_the_lifetime_is_ignored() {
        let random = Counter::new();
        let keys = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
        let body = |code: &PairingCode| {
            let PairingCode::Scanned(bytes) = code else {
                unreachable!()
            };
            let mac_key = ScannedCode::read(bytes).unwrap().mac_key();
            let payload = device_payload(&KeyBytes::of(keys.public_keys()));
            slot_body(&mac_key, 1, &payload)
        };
        let lifetime = SyncOptions::default().pairing_lifetime;
        for (reply_at, taken) in [(lifetime - 1, true), (lifetime, false)] {
            let mut pairings = Pairings::new(&SyncOptions::default());
            let (id, code) = pairings
                .start_existing(
                    CodeKind::Scanned,
                    [9; 16],
                    [7; 32],
                    BTreeMap::new(),
                    0,
                    &random,
                )
                .unwrap();
            assert_eq!(pairings.requests(0, 1).len(), 1, "slot 1 is read");
            let mut out = Vec::new();
            let reply = Body::MailboxBody {
                body: Some(body(&code)),
            };
            pairings.reply(id, reply, reply_at, &mut out);
            let asks = matches!(
                out[..],
                [Action::Pairing {
                    update: PairingUpdate::AsksToJoin { .. },
                    ..
                }]
            );
            assert_eq!(asks, taken, "a reply at {reply_at}");
        }
    }
}
