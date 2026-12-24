//! A change of the database's devices that the app asked for and the relay has not taken yet
//! (`spec/sync.md` sections 7.7 and 7.8): what is kept of it, and what the app is shown.

use std::collections::BTreeMap;

use crate::cbor::Item;
use crate::device_list::{DeviceId, Fingerprint};
use crate::error::Error;

/// What the app asked for: kept with the caller from the call until the relay stored it, so that
/// a restart neither forgets it nor does it twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskedChange {
    /// The change.
    pub kind: ChangeKind,
    /// The person chose that a leave or a reset does not wait. For a removal, each device of
    /// [`AskedChange::removes`] has a choice of its own.
    pub anyway: bool,
    /// The devices to remove (7.7), each with whether the person chose not to wait for its last
    /// batches. For a reset, those of the removal it took the place of, but for the ones it
    /// keeps: that removal is asked for again if the reset is not made. Empty for a leave.
    pub removes: BTreeMap<Fingerprint, bool>,
    /// The devices a reset (7.8) keeps besides this one, in increasing order.
    pub keep: Vec<Fingerprint>,
    /// For a reset, every device in the list the app was shown, in increasing order: one that a
    /// kept device added since is not cut off unseen.
    pub known: Vec<Fingerprint>,
    /// The first target: the relay's batch heads when it first answered after the request, of
    /// the ids this device did not hold up to there. Empty for a leave.
    pub target: BTreeMap<DeviceId, u64>,
    /// How much of [`AskedChange::target`] this device held, the most so far. For a leave: 2⁶⁴ − 1
    /// less the fewest own transactions that waited to be sent.
    pub arrived: u64,
    /// For how many milliseconds each device id's batches were waited for, in steps of
    /// 10 seconds: while connected, since [`AskedChange::arrived`] last grew, across connections
    /// and restarts.
    pub waited: BTreeMap<DeviceId, u64>,
}

/// The step in which [`AskedChange::waited`] is kept, in milliseconds.
pub(super) const WAIT_STEP: u64 = 10_000;

/// A change of devices not made yet, for the app to show.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PendingChange {
    /// What was asked for.
    pub kind: ChangeKind,
    /// The devices to remove; empty for a leave and for a reset.
    pub devices: Vec<Fingerprint>,
    /// The devices a reset keeps besides this one: every other device goes. Empty for a removal
    /// and a leave.
    pub keep: Vec<Fingerprint>,
    /// What it waits for now.
    pub waits_for: ChangeWait,
    /// The devices that go, or are gone, of which the relay held more batches when the change was
    /// asked for than this device holds or can prove, and how many. Asked again with `anyway`,
    /// the change leaves them out for good.
    pub missing: Vec<(Fingerprint, u64)>,
}

/// The kinds of [`PendingChange`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeKind {
    /// Devices are removed.
    Remove,
    /// This device leaves.
    Leave,
    /// A reset.
    Reset,
}

/// What a [`PendingChange`] waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeWait {
    /// A connection to the relay.
    Connection,
    /// The recovery words, given again after a restart
    /// ([`Connection::send_reset`](super::Connection::send_reset)).
    Words,
    /// The last batches of the devices that go. It ends by itself: after 2 minutes connected in
    /// which none came, the change goes on without the rest. Asking again with `anyway` goes on
    /// at once.
    Batches,
    /// Nothing more came for 2 minutes connected, but a reset would leave out batches above a
    /// removed device's cut-off that this device cannot prove ([`PendingChange::missing`]). It
    /// does not end by itself, unless they come after all. Asking again with `anyway` goes on
    /// without them.
    Unproven,
    /// This device has not loaded the database, and the devices that go may be the last that can
    /// give it the records. It does not end by itself: another device has to be online. Asking
    /// again with `anyway` goes on, and may lose the records for good.
    Loading,
    /// This device's own writes, on their way to the relay. Asking again to leave with `anyway`
    /// ends the wait once the number that waits has not gone down for 2 minutes connected; the
    /// others never see those left.
    OwnWrites,
    /// The report of another current device that it holds everything this one does: asking again
    /// with `anyway` leaves without it, and what only this device holds is lost to the others.
    OtherDevice,
    /// The relay: its newest list, or its answer to the entry sent.
    Relay,
}

impl AskedChange {
    pub(super) fn new(kind: ChangeKind, anyway: bool) -> Self {
        Self {
            kind,
            anyway,
            removes: BTreeMap::new(),
            keep: Vec::new(),
            known: Vec::new(),
            target: BTreeMap::new(),
            arrived: 0,
            waited: BTreeMap::new(),
        }
    }

    /// `[kind, anyway, removes, keep, known, target, arrived, waited]` (`spec/storage.md` section 15.1): kind 1
    /// removes, 2 leaves, 3 resets; a part the kind lacks is empty.
    pub(super) fn item(&self) -> Item {
        let list = |devices: &[Fingerprint]| {
            Item::Array(devices.iter().map(|d| Item::Bytes(d.to_vec())).collect())
        };
        let kind = match self.kind {
            ChangeKind::Remove => 1,
            ChangeKind::Leave => 2,
            ChangeKind::Reset => 3,
        };
        let removes = self.removes.iter();
        let removes = removes.map(|(d, anyway)| (Item::Bytes(d.to_vec()), Item::Bool(*anyway)));
        let numbers = |numbers: &BTreeMap<DeviceId, u64>| {
            let numbers = numbers.iter();
            let numbers = numbers.map(|(id, n)| (Item::Bytes(id.to_vec()), Item::Unsigned(*n)));
            Item::Map(numbers.collect())
        };
        Item::Array(vec![
            Item::Unsigned(kind),
            Item::Bool(self.anyway),
            Item::Map(removes.collect()),
            list(&self.keep),
            list(&self.known),
            numbers(&self.target),
            Item::Unsigned(self.arrived),
            numbers(&self.waited),
        ])
    }

    /// Reads [`AskedChange::item`].
    pub(super) fn read(item: Item) -> Result<Self, Error> {
        let Item::Array(parts) = item else {
            return Err(Error::Malformed);
        };
        let Ok(
            [
                Item::Unsigned(kind),
                Item::Bool(anyway),
                Item::Map(removes),
                keep,
                known,
                target,
                Item::Unsigned(arrived),
                waited,
            ],
        ) = <[Item; 8]>::try_from(parts)
        else {
            return Err(Error::Malformed);
        };
        let removes = removes.into_iter().map(|pair| match pair {
            (Item::Bytes(device), Item::Bool(anyway)) => {
                let device = Fingerprint::try_from(device).map_err(|_| Error::Malformed)?;
                Ok((device, anyway))
            }
            _ => Err(Error::Malformed),
        });
        let removes: BTreeMap<_, _> = removes.collect::<Result<_, _>>()?;
        let (keep, known) = (fingerprints(keep)?, fingerprints(known)?);
        let (removal, kept) = (!removes.is_empty(), !keep.is_empty());
        let kind = match (kind, known.is_empty()) {
            (1, true) if removal && !kept && !anyway => ChangeKind::Remove,
            (2, true) if !removal && !kept => ChangeKind::Leave,
            (3, false) => ChangeKind::Reset,
            _ => return Err(Error::Malformed),
        };
        Ok(Self {
            kind,
            anyway,
            removes,
            keep,
            known,
            target: numbers(target)?,
            arrived,
            waited: numbers(waited)?,
        })
    }
}

/// A number for each device id.
fn numbers(item: Item) -> Result<BTreeMap<DeviceId, u64>, Error> {
    let Item::Map(pairs) = item else {
        return Err(Error::Malformed);
    };
    let read = |pair| match pair {
        (Item::Bytes(id), Item::Unsigned(number)) => {
            let id = DeviceId::try_from(id).map_err(|_| Error::Malformed)?;
            Ok((id, number))
        }
        _ => Err(Error::Malformed),
    };
    pairs.into_iter().map(read).collect()
}

/// A sorted list of fingerprints with no repeats.
fn fingerprints(item: Item) -> Result<Vec<Fingerprint>, Error> {
    let Item::Array(items) = item else {
        return Err(Error::Malformed);
    };
    let read = |item| match item {
        Item::Bytes(bytes) => Fingerprint::try_from(bytes).map_err(|_| Error::Malformed),
        _ => Err(Error::Malformed),
    };
    let list: Vec<Fingerprint> = items.into_iter().map(read).collect::<Result<_, _>>()?;
    if list.windows(2).all(|pair| pair[0] < pair[1]) {
        Ok(list)
    } else {
        Err(Error::Malformed)
    }
}
