//! Taking in a sealed batch (`spec/encryption.md` section 9.4): every check, in its order, before
//! any of its transactions is taken in.
//!
//! [`take_in`] runs them all. Its parts are public too, for a caller that holds less: [`open`]
//! (steps 1 to 5), [`check_chain`] (6), [`is_quarantined`] (7) and [`check_writes`] (8).

use std::collections::BTreeMap;

use cairndb_crypto::{Error as CryptoError, PublicKeys, SignatureLabel, open as open_seal};

use super::format::{Batch, HEADER_LENGTH, Header, MAX_SEALED_BATCH_BYTES};
use super::transaction::span;
use crate::device_list::{Cutoff, DeviceId, DeviceList, Hash};
use crate::error::Error;
use crate::keys::EpochKeys;

/// What a device knows of the device ids in its device list: the keys a device id is bound to,
/// and the cut-off of a removed device's id. [`DeviceList`] answers from its state.
pub trait Devices {
    /// The public keys of the device `device_id` belongs to, current or removed; `None` if no
    /// entry held adds a device with that id.
    fn keys_of(&self, device_id: &DeviceId) -> Option<&PublicKeys>;

    /// The cut-off of `device_id` if its device is removed (`spec/sync.md` 6.4 step 8).
    fn cutoff(&self, device_id: &DeviceId) -> Option<&Cutoff>;

    /// The key check values of the entries that start `epoch`: a batch that no held key opens
    /// waits while one of them names a key not held (encryption.md 9.4 step 2).
    fn epoch_key_checks(&self, epoch: u32) -> Vec<[u8; 32]>;
}

impl Devices for DeviceList {
    /// The keys of the device `device_id` is bound to, if that device is current, or the id has
    /// a cut-off that bounds what is taken from it. A device that some entry adds but whose adds
    /// are all void (7.8) is neither: its batches wait, as for a device not yet known.
    fn keys_of(&self, device_id: &DeviceId) -> Option<&PublicKeys> {
        let state = self.state();
        let (fingerprint, _) = state
            .known_device_ids()
            .iter()
            .find(|(_, ids)| ids.contains(device_id))?;
        (state.is_current(fingerprint) || state.cutoffs().contains_key(device_id))
            .then(|| self.public_keys(fingerprint))
            .flatten()
    }

    fn cutoff(&self, device_id: &DeviceId) -> Option<&Cutoff> {
        self.state().cutoffs().get(device_id)
    }

    fn epoch_key_checks(&self, epoch: u32) -> Vec<[u8; 32]> {
        DeviceList::epoch_key_checks(self, epoch)
    }
}

/// What a device keeps of each batch it holds, to check the batches next to it (9.4 steps 6
/// and 8): kept with the batch, by device id and number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    /// The batch's hash.
    pub hash: Hash,
    /// The hash it names as the batch before it.
    pub previous: Hash,
    /// The first write number of its first transaction.
    pub first_write: u64,
    /// The last write number of its last transaction.
    pub last_write: u64,
    /// Whether its transactions were quarantined for its removed device's cut-off (9.4 step 7).
    /// It holds for the cut-offs of the list it was taken in with: when the device list's
    /// cut-off for this device id appears or changes, the caller takes the held batches of the
    /// id in again, from the cut-off's number down, before it takes in any other batch of it.
    pub quarantined: bool,
}

/// The batches a device holds, as their [`Link`]s: what [`take_in`] checks a batch against.
pub trait HeldBatches {
    /// The link of batch `number` of `device_id`, if held.
    fn link(&self, device_id: &DeviceId, number: u64) -> Option<Link>;
}

impl HeldBatches for BTreeMap<(DeviceId, u64), Link> {
    fn link(&self, device_id: &DeviceId, number: u64) -> Option<Link> {
        self.get(&(*device_id, number)).copied()
    }
}

/// What a batch waits for before it can be checked further (9.4 steps 2 and 4). The caller
/// keeps it back, within `catchUpMemory` (`spec/sync.md` section 7.6), and tries again once it
/// has the grant or the entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// No key of this epoch is held yet: the device fetches its grant.
    Key {
        /// The epoch the batch's header names.
        epoch: u32,
    },
    /// No device of the list held has this device id yet: the device fetches entries.
    Device {
        /// The device id the batch's header names.
        device_id: DeviceId,
    },
}

/// A batch that passed steps 1 to 5: opened, and signed by the keys its device id is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    /// Its clear header.
    pub header: Header,
    /// The batch.
    pub batch: Batch,
    /// Its hash.
    pub hash: Hash,
}

/// A batch that passed every check of 9.4.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
    /// Its clear header.
    pub header: Header,
    /// The batch, its transactions in order: the caller takes each in (`spec/storage.md`
    /// section 5.5), or quarantines them all if `quarantined`.
    pub batch: Batch,
    /// What to keep with it for the batches next to it.
    pub link: Link,
    /// Whether it comes after its removed device's cut-off (9.4 step 7, `spec/sync.md` 6.6): its
    /// transactions are quarantined with reason `removed`, not taken in.
    pub quarantined: bool,
}

/// What became of a received batch that was not refused: it passed the checks asked for, or it
/// waits for a key or an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received<T> {
    /// It passed the checks: [`Opened`] from [`open`], [`Taken`] from [`take_in`].
    Ready(T),
    /// It waits for a key or an entry.
    Waiting(Waiting),
}

/// Takes in the sealed batch `object` with every check of 9.4, in its order, against the keys
/// held, the device list (or what stands for it) and the batches held. Nothing of a batch is
/// taken in unless this returns [`Received::Ready`].
///
/// # Errors
///
/// As [`open`], [`check_chain`] and [`check_writes`]; and [`Error::BrokenChain`] when another
/// batch is held under the same device id and number: two validly signed batches, which the
/// caller keeps as proof and reports as `equivocation` (`spec/sync.md` 6.6).
pub fn take_in(
    object: &[u8],
    keys: &EpochKeys,
    devices: &dyn Devices,
    held: &dyn HeldBatches,
) -> Result<Received<Taken>, Error> {
    let opened = match open(object, keys, devices)? {
        Received::Ready(opened) => opened,
        Received::Waiting(waiting) => return Ok(Received::Waiting(waiting)),
    };
    let Opened {
        header,
        batch,
        hash,
    } = opened;
    let device_id = header.device_id;
    if held
        .link(&device_id, header.number)
        .is_some_and(|same| same.hash != hash)
    {
        return Err(Error::BrokenChain);
    }
    let before = header
        .number
        .checked_sub(1)
        .filter(|&number| number > 0)
        .and_then(|number| held.link(&device_id, number));
    let after = header
        .number
        .checked_add(1)
        .and_then(|number| held.link(&device_id, number));
    check_chain(&batch, &hash, before.as_ref(), after.as_ref())?;
    let quarantined = is_quarantined(&header, &hash, devices, after.as_ref());
    let (first_write, last_write) = check_writes(&batch, before.as_ref(), after.as_ref())?;
    Ok(Received::Ready(Taken {
        header,
        link: Link {
            hash,
            previous: batch.previous(),
            first_write,
            last_write,
            quarantined,
        },
        batch,
        quarantined,
    }))
}

/// Steps 1 to 5 of 9.4: the kind byte and suite, the size, a key of the batch's epoch, the seal
/// and the body, the device the device id is bound to, and the signature over `M` rebuilt from
/// the header, the body and the transactions' digests. Returns the batch, or what it waits for.
///
/// # Errors
///
/// [`Error::Tampered`] when the kind byte is not `0x01`, the header names another sync id, no
/// key of the epoch opens it, or its padding or body is not in form;
/// [`Error::UnsupportedSuite`] when the header or the body names a suite other than suite 1;
/// [`Error::TooLarge`] when it is longer than [`MAX_SEALED_BATCH_BYTES`];
/// [`Error::BadSignature`] when the signature does not check under the keys its device id is
/// bound to.
pub fn open(
    object: &[u8],
    keys: &EpochKeys,
    devices: &dyn Devices,
) -> Result<Received<Opened>, Error> {
    // Step 1. A newer suite than the database's would need a suite change, which no suite but
    // suite 1 has yet: knowing the suite is the whole check.
    let header = Header::read(object)?;
    if object.len() > MAX_SEALED_BATCH_BYTES {
        return Err(Error::TooLarge);
    }
    if header.sync_id != keys.sync_id() {
        return Err(Error::Tampered);
    }

    // Steps 2 and 3: each key of the epoch in turn; the commitment says which one sealed it.
    if !keys.holds(header.epoch) {
        return Ok(Received::Waiting(Waiting::Key {
            epoch: header.epoch,
        }));
    }
    let header_bytes = &object[..HEADER_LENGTH];
    let sealed = &object[HEADER_LENGTH..];
    let mut plaintext = None;
    for database_key in keys.of_epoch(header.epoch) {
        match open_seal(
            &keys.batch_key(database_key, header.epoch),
            header_bytes,
            sealed,
        ) {
            Ok(opened) => {
                plaintext = Some(opened);
                break;
            }
            Err(CryptoError::Commitment) => {}
            Err(_) => return Err(Error::Tampered),
        }
    }
    let Some(plaintext) = plaintext else {
        // No held key commits to it: if the list starts this epoch with a key not held (the
        // other branch of a fork), the batch waits for that grant; otherwise it is junk.
        return if keys.lacks_one_of(header.epoch, &devices.epoch_key_checks(header.epoch)) {
            Ok(Received::Waiting(Waiting::Key {
                epoch: header.epoch,
            }))
        } else {
            Err(Error::Tampered)
        };
    };
    let batch = Batch::from_plaintext(&header, &plaintext)?;

    // Step 4.
    let Some(signer) = devices.keys_of(&header.device_id) else {
        return Ok(Received::Waiting(Waiting::Device {
            device_id: header.device_id,
        }));
    };

    // Step 5.
    signer
        .verify(
            SignatureLabel::Batch,
            &batch.signed_fields(),
            batch.signature(),
        )
        .map_err(|_| Error::BadSignature)?;
    let hash = batch.hash();
    Ok(Received::Ready(Opened {
        header,
        batch,
        hash,
    }))
}

/// Step 6 of 9.4: batch 1 names no batch before it; a held batch before this one is the one it
/// names as `previous`, and a held batch after it names this one. A batch with neither held
/// passes for now: the check runs again when a neighbour arrives, as the neighbour's.
///
/// # Errors
///
/// [`Error::Tampered`] when batch 1's `previous` is not 32 zero bytes;
/// [`Error::BrokenChain`] when a held neighbour disagrees: two validly signed batches of one
/// device id that do not chain, which the caller keeps as proof.
pub fn check_chain(
    batch: &Batch,
    hash: &Hash,
    before: Option<&Link>,
    after: Option<&Link>,
) -> Result<(), Error> {
    if batch.number() == 1 && batch.previous() != [0; 32] {
        return Err(Error::Tampered);
    }
    if before.is_some_and(|before| before.hash != batch.previous())
        || after.is_some_and(|after| after.previous != *hash)
    {
        return Err(Error::BrokenChain);
    }
    Ok(())
}

/// Step 7 of 9.4 (`spec/sync.md` 6.6): whether the batch's transactions are quarantined for its
/// removed device's cut-off. A cut-off at number `n` with hash `h` accepts batch `n` only with
/// hash `h`, and the batches it chains back to: a batch below `n` is accepted only once the
/// held batch after it (`after`) was accepted and names it as `previous`. Until then it is
/// quarantined, and the caller takes it in again when the batch after it arrives, as cut-offs
/// that follow the state ask (6.6). A disputed cut-off accepts no batch at `n`; below it, 6.6
/// accepts the batches that every named batch chains back to, which needs every named chain
/// held: until the caller has them, such a batch stays quarantined.
///
/// `after.quarantined` must be current: a batch taken in again because the batch after it
/// arrived can change, in turn, the answer for the batch below it, and a change of the cut-off
/// changes them all (see [`Link::quarantined`]).
#[must_use]
pub fn is_quarantined(
    header: &Header,
    hash: &Hash,
    devices: &dyn Devices,
    after: Option<&Link>,
) -> bool {
    devices.cutoff(&header.device_id).is_some_and(|cutoff| {
        match header.number.cmp(&cutoff.number) {
            std::cmp::Ordering::Less => {
                !after.is_some_and(|after| !after.quarantined && after.previous == *hash)
            }
            std::cmp::Ordering::Equal => {
                cutoff.is_disputed() || cutoff.hashes.first() != Some(hash)
            }
            std::cmp::Ordering::Greater => true,
        }
    })
}

/// Step 8 of 9.4: every transaction was made under the batch's device id, and they are
/// consecutive: each begins with the write number after the last write of the one before; the
/// first begins at write 1 for batch 1, or after the last write of a held batch before it; and
/// a held batch after it begins after its last write. Returns the batch's first and last write
/// numbers.
///
/// # Errors
///
/// [`Error::Tampered`] when a transaction does not start as a transaction does, was made under
/// another device id, or the write numbers are not consecutive within it, or batch 1 does not
/// begin at write 1; [`Error::BrokenChain`] when a held batch next to it, which chains to it by
/// hash, does not meet it at the write numbers: the device's keys signed both, so the pair is
/// proof, as in step 6.
pub fn check_writes(
    batch: &Batch,
    before: Option<&Link>,
    after: Option<&Link>,
) -> Result<(u64, u64), Error> {
    // The batch on its own: one device id, consecutive write numbers, batch 1 from write 1.
    let mut span_of_batch: Option<(u64, u64)> = None;
    for transaction in batch.transactions() {
        let span = span(transaction).ok_or(Error::Tampered)?;
        let follows = span_of_batch.is_none_or(|(_, last)| last.checked_add(1) == Some(span.first));
        if span.device_id != batch.device_id() || !follows {
            return Err(Error::Tampered);
        }
        span_of_batch = Some((
            span_of_batch.map_or(span.first, |(first, _)| first),
            span.last,
        ));
    }
    let (first, last) = span_of_batch.ok_or(Error::Tampered)?;
    if batch.number() == 1 && first != 1 {
        return Err(Error::Tampered);
    }
    // Against the held batches next to it, both signed by the same keys.
    if before.is_some_and(|before| before.last_write.checked_add(1) != Some(first))
        || after.is_some_and(|after| last.checked_add(1) != Some(after.first_write))
    {
        return Err(Error::BrokenChain);
    }
    Ok((first, last))
}
