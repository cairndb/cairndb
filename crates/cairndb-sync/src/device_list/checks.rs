//! The checks of an entry on receipt that need keys (`spec/sync.md` 6.2 step 3, and the
//! identity's grant of 6.3), turning an entry whose parents are all held into the facts the rules
//! read ([`Node`]). A device and the relay make them the same way; what each does with an entry
//! whose parents are missing differs, and is not here.

use cairndb_crypto::{PublicKeys, verify_grant};

use super::entry::{Body, Entry, Fingerprint, Hash, Kind, SyncId, device_id};
use super::graph::{Action, Node, Signer};
use crate::error::Error;

/// The most parents an entry may name (6.1).
const MAX_PARENTS: usize = 256;

/// Why an entry was refused, and whether the refusal holds for every copy of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    pub(crate) error: Error,
    /// Whether the refusal depends only on the body, and so on the hash: then every copy of the
    /// entry is refused, and so is every entry built on it. A signature that does not check is
    /// not lasting: the same body, signed by its signer, may still come.
    pub(crate) lasting: bool,
    /// Whether the signature checked before the refusal: only then is the entry one that a
    /// device of the list made, which honest devices may have seen and name as a parent. Other
    /// refusals cost an attacker nothing to make, so they are not kept for good.
    pub(crate) signed: bool,
}

impl From<Error> for Refused {
    fn from(error: Error) -> Self {
        Self {
            error,
            lasting: error != Error::BadSignature,
            signed: false,
        }
    }
}

/// The form of an entry's lists, checked on arrival, before it waits for its parents (section
/// 2, "sorted"; 6.1): parents, device ids and kept devices sorted with no repeats; from 1 to 256
/// parents, none for `create`; a `create` lists at least one device id, a `reset` keeps at least
/// one device.
pub(crate) fn check_form(entry: &Entry) -> Result<(), Error> {
    let body = entry.body();
    check_sorted(&body.parents)?;
    let is_create = matches!(body.kind, Kind::Create { .. });
    let parents_allowed = if is_create { 0..=0 } else { 1..=MAX_PARENTS };
    if !parents_allowed.contains(&body.parents.len()) {
        return Err(Error::InvalidEntry);
    }
    match &body.kind {
        Kind::Create { device_ids, .. } if device_ids.is_empty() => Err(Error::InvalidEntry),
        Kind::Create { device_ids, .. } => check_sorted(device_ids),
        Kind::Reset { keep, .. } if keep.is_empty() => Err(Error::InvalidEntry),
        Kind::Reset { keep, .. } => check_sorted(keep),
        _ => Ok(()),
    }
}

/// An entry that passed the checks of this module, ready for authorisation.
pub(crate) struct Checked {
    pub(crate) node: Node,
    /// The public keys it carries, checked, to keep once the entry is kept.
    pub(crate) new_keys: Vec<(Fingerprint, PublicKeys)>,
    /// Whether the identity's grant of the epoch it starts passes 6.3's checks (true when it
    /// starts none).
    pub(crate) identity_grant_passes: bool,
}

/// Checks `entry` (whose form [`check_form`] passed), of the database `sync_id` whose identity
/// is `identity`, whose hash is `hash` and whose parents are all held: the keys it carries
/// (encryption.md section 7), the signature under its signer's keys (unless `verify` is false,
/// for an entry checked before), and the identity's grant.
/// `keys` gives the keys of a device or of the identity once a held entry carries them; the
/// caller then checks that one of the entry's ancestors adds a device signer (6.2 step 3).
pub(crate) fn check<'a>(
    entry: &Entry,
    hash: Hash,
    sync_id: &SyncId,
    identity: &Fingerprint,
    verify: bool,
    keys: impl Fn(&Fingerprint) -> Option<&'a PublicKeys>,
) -> Result<Checked, Refused> {
    let body = entry.body();
    let signer = if body.signer == *identity {
        Signer::Identity
    } else {
        Signer::Device(body.signer)
    };

    // The public keys the entry carries, checked before anything is kept.
    let mut new_keys = Vec::new();
    let action = match &body.kind {
        Kind::Create {
            identity_keys,
            device_keys,
            device_ids,
            ..
        } => {
            if identity_keys.fingerprint() != *identity {
                return Err(Error::InvalidEntry.into());
            }
            let device = device_keys.fingerprint();
            new_keys.push((*identity, identity_keys.check()?));
            new_keys.push((device, device_keys.check()?));
            Action::Create {
                device,
                ids: device_ids.clone(),
            }
        }
        Kind::AddDevice { device_keys } => {
            let device = device_keys.fingerprint();
            new_keys.push((device, device_keys.check()?));
            Action::AddDevice {
                device,
                ids: vec![device_id(sync_id, &device)],
            }
        }
        Kind::RemoveDevice {
            device,
            cutoffs,
            epoch,
        } => Action::RemoveDevice {
            device: *device,
            cutoffs: cutoffs.clone(),
            epoch: epoch.as_ref().map(|epoch| epoch.epoch),
        },
        Kind::Rotate(epoch) => Action::Rotate { epoch: epoch.epoch },
        Kind::Reset {
            keep,
            cutoffs,
            epoch,
        } => Action::Reset {
            keep: keep.iter().copied().collect(),
            cutoffs: cutoffs.clone(),
            epoch: epoch.epoch,
        },
    };
    // The identity's keys are never a device's.
    let is_create = matches!(action, Action::Create { .. });
    if new_keys
        .iter()
        .skip(usize::from(is_create))
        .any(|(fingerprint, _)| fingerprint == identity)
    {
        return Err(Error::InvalidEntry.into());
    }

    // The signature, under the signer's keys as the entry's ancestors give them: for `create`,
    // the identity keys it carries. A signer no held entry adds has no keys, so no signature of
    // its can check, for any copy of the entry.
    let no_keys = Refused {
        error: Error::BadSignature,
        lasting: true,
        signed: false,
    };
    let signer_keys = match (is_create, signer) {
        (true, Signer::Identity) => &new_keys[0].1,
        (true, Signer::Device(_)) => return Err(Error::InvalidEntry.into()),
        (false, Signer::Identity) => keys(identity).ok_or(no_keys)?,
        (false, Signer::Device(device)) => keys(&device).ok_or(no_keys)?,
    };
    if verify {
        entry.verify(signer_keys)?;
    }
    // An entry whose identity's grant fails is refused and never stored (`Graph`), so a stored
    // one's passed, like its signature.
    let identity_grant_passes =
        !verify || identity_grant_passes(body, signer_keys, sync_id, identity);

    let node = Node {
        hash,
        number: body.number,
        parents: body.parents.clone(),
        signer,
        action,
    };
    Ok(Checked {
        node,
        new_keys,
        identity_grant_passes,
    })
}

/// The checks of the identity's grant in 6.3, for an entry that starts an epoch: a well-formed
/// grant of the suite, naming this sync id, the entry's epoch and the identity as recipient, made
/// and validly signed by the entry's signer. An entry that starts no epoch has none to check.
fn identity_grant_passes(
    body: &Body,
    signer: &PublicKeys,
    sync_id: &SyncId,
    identity: &Fingerprint,
) -> bool {
    let (Some(epoch), Some((_, grant))) = (body.epoch(), body.key_check_and_grant()) else {
        return true;
    };
    verify_grant(grant, signer).is_ok_and(|header| {
        header.sync_id == *sync_id && header.epoch == epoch && header.recipient == *identity
    })
}

/// Lists the spec calls sorted are in increasing byte order with no repeats (section 2).
fn check_sorted<const N: usize>(list: &[[u8; N]]) -> Result<(), Error> {
    if list.windows(2).all(|pair| pair[0] < pair[1]) {
        Ok(())
    } else {
        Err(Error::InvalidEntry)
    }
}
