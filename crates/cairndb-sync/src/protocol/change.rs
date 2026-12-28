//! A change of the database's devices that the app asked for and the relay has not taken yet
//! (`spec/sync.md` sections 7.7 and 7.8): what is kept of it, and what the app is shown.

use std::collections::BTreeMap;

use crate::cbor::Item;
use crate::device_list::{DeviceId, Fingerprint};
use crate::error::Error;

use super::status::AttachmentRef;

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
    /// Once the change is signed, how many batches of each device that the relay held it leaves
    /// out: the app is told when the relay stored it, also after a restart.
    pub leaves_out: BTreeMap<Fingerprint, u64>,
    /// Once a reset is signed, the removals it undoes, for the same: each as the device removed
    /// and the one that removed it, in increasing order.
    pub undoes: Vec<(Fingerprint, Fingerprint)>,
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
    /// For a leave, this device's files that the relay refused and does not hold, or that are
    /// damaged or cannot be read on this device, as
    /// [`Notice::AttachmentNotUploaded`](super::Notice::AttachmentNotUploaded) says why. The
    /// leave waits for them, tried again or not, until no record shows them or it is asked again
    /// with `anyway`. Given by the host that runs the machine against the database.
    pub not_uploaded: Vec<NotUploaded>,
}

/// Files that were not uploaded for one reason ([`PendingChange::not_uploaded`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NotUploaded {
    /// The attachments that show them.
    pub attachments: Vec<AttachmentRef>,
    /// The error's name.
    pub reason: &'static str,
}

impl NotUploaded {
    /// `attachments`, refused with `reason`.
    #[must_use]
    pub fn new(attachments: Vec<AttachmentRef>, reason: &'static str) -> Self {
        Self {
            attachments,
            reason,
        }
    }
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
    /// removed device's cut-off that this device cannot prove, or lower a cut-off since nobody
    /// shows the batch it names ([`PendingChange::missing`]). It
    /// does not end by itself, unless they come after all. Asking again with `anyway` goes on
    /// without them.
    Unproven,
    /// This device has not loaded the database, and the devices that go may be the last that can
    /// give it the records. It does not end by itself: another device has to be online. Asking
    /// again with `anyway` goes on, and may lose the records for good.
    Loading,
    /// This device's own writes, on their way to the relay, also those that it lost and gets again.
    /// A removal or a reset that takes this device's earlier keys out waits for those sealed under
    /// them, until none was taken for 2 minutes connected, also with `anyway`. Asking again to
    /// leave with `anyway` ends the wait once the number that waits has not gone down for 2 minutes
    /// connected; the others never see those left.
    OwnWrites,
    /// The files this device put that the relay does not hold yet
    /// ([`Event::Uploads`](super::Event::Uploads)): a leave waits for them, since nobody could
    /// get them later. Asking again with `anyway` leaves without them.
    Attachments,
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
            leaves_out: BTreeMap::new(),
            undoes: Vec::new(),
        }
    }

    /// `[kind, anyway, removes, keep, known, target, arrived, waited, leavesOut, undoes]`
    /// (`spec/storage.md` section 15.1): kind 1 removes, 2 leaves, 3 resets; a part the kind
    /// lacks is empty.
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
        let leaves_out = self.leaves_out.iter();
        let leaves_out = leaves_out.map(|(d, n)| (Item::Bytes(d.to_vec()), Item::Unsigned(*n)));
        let undoes = self.undoes.iter();
        let undoes = undoes.map(|(device, by)| list(&[*device, *by]));
        Item::Array(vec![
            Item::Unsigned(kind),
            Item::Bool(self.anyway),
            Item::Map(removes.collect()),
            list(&self.keep),
            list(&self.known),
            numbers(&self.target),
            Item::Unsigned(self.arrived),
            numbers(&self.waited),
            Item::Map(leaves_out.collect()),
            Item::Array(undoes.collect()),
        ])
    }

    /// Reads [`AskedChange::item`]. Builds before the first release wrote no `leavesOut` and
    /// `undoes`: they are read as empty.
    pub(super) fn read(item: Item) -> Result<Self, Error> {
        let Item::Array(mut parts) = item else {
            return Err(Error::Malformed);
        };
        if parts.len() == 8 {
            parts.extend([Item::Map(Vec::new()), Item::Array(Vec::new())]);
        }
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
                leaves_out,
                undoes,
            ],
        ) = <[Item; 10]>::try_from(parts)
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
        let (leaves_out, undoes) = (numbers(leaves_out)?, pairs(undoes)?);
        let (removal, kept) = (!removes.is_empty(), !keep.is_empty());
        let (whole, undoes_none) = (leaves_out.is_empty(), undoes.is_empty());
        let kind = match (kind, known.is_empty() && undoes_none) {
            (1, true) if removal && !kept && !anyway => ChangeKind::Remove,
            (2, true) if !removal && !kept && whole => ChangeKind::Leave,
            (3, _) if !known.is_empty() => ChangeKind::Reset,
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
            leaves_out,
            undoes,
        })
    }
}

/// A number for each device id, or each device.
fn numbers<const N: usize>(item: Item) -> Result<BTreeMap<[u8; N], u64>, Error> {
    let Item::Map(pairs) = item else {
        return Err(Error::Malformed);
    };
    let read = |pair| match pair {
        (Item::Bytes(id), Item::Unsigned(number)) => {
            let id = <[u8; N]>::try_from(id).map_err(|_| Error::Malformed)?;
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

/// A sorted list of pairs of fingerprints with no repeats.
fn pairs(item: Item) -> Result<Vec<(Fingerprint, Fingerprint)>, Error> {
    let Item::Array(items) = item else {
        return Err(Error::Malformed);
    };
    let read = |item| match item {
        Item::Array(pair) => match <[Item; 2]>::try_from(pair) {
            Ok([Item::Bytes(device), Item::Bytes(by)]) => {
                let device = Fingerprint::try_from(device).map_err(|_| Error::Malformed)?;
                let by = Fingerprint::try_from(by).map_err(|_| Error::Malformed)?;
                Ok((device, by))
            }
            _ => Err(Error::Malformed),
        },
        _ => Err(Error::Malformed),
    };
    let list: Vec<_> = items.into_iter().map(read).collect::<Result<_, _>>()?;
    if list.windows(2).all(|pair| pair[0] < pair[1]) {
        Ok(list)
    } else {
        Err(Error::Malformed)
    }
}
