//! Logging in (`spec/sync.md` section 7.1): the message a device signs, bound to the relay's
//! origin, the relay's nonce, the device's own nonce and the databases it opens.

use cairndb_crypto::{PrivateKeys, PublicKeys, RandomSource, SUITE_1, SignatureLabel};
use sha2::{Digest, Sha256};

use super::message::Body;
use crate::cbor::Item;
use crate::device_list::SyncId;
use crate::error::Error;

/// The signed fields of a login, after the label: `suite (u16) || SHA-256(origin) || nonce ||
/// clientNonce || signer || SHA-256(CBOR of syncIds)`. `origin` is the relay's origin as the
/// app configured it, in the form of RFC 6454 section 6.2 (for example
/// `https://relay.example.org`).
#[must_use]
pub fn login_fields(
    suite: u16,
    origin: &str,
    nonce: &[u8; 32],
    client_nonce: &[u8; 32],
    signer: &[u8; 32],
    sync_ids: &[SyncId],
) -> Vec<u8> {
    let ids = Item::Array(sync_ids.iter().map(|id| Item::Bytes(id.to_vec())).collect());
    let mut fields = Vec::with_capacity(2 + 32 * 5);
    fields.extend_from_slice(&suite.to_be_bytes());
    fields.extend_from_slice(&Sha256::digest(origin.as_bytes()));
    fields.extend_from_slice(nonce);
    fields.extend_from_slice(client_nonce);
    fields.extend_from_slice(signer);
    fields.extend_from_slice(&Sha256::digest(ids.encode()));
    fields
}

/// A device's `login` to the databases `sync_ids` at `origin`, answering the relay's `nonce`:
/// a fresh client nonce, and the hybrid signature of the device's `keys`. With no sync id, the
/// identity logs in to ask which databases it created (7.3).
///
/// # Errors
///
/// When `random` has no random bytes to give; its error is returned unchanged.
pub fn login<R: RandomSource + ?Sized>(
    keys: &PrivateKeys,
    origin: &str,
    nonce: &[u8; 32],
    sync_ids: &[SyncId],
    random: &R,
) -> Result<Body, R::Error> {
    let mut client_nonce = [0; 32];
    random.fill_random(&mut client_nonce)?;
    let signer = keys.public_keys().fingerprint();
    let fields = login_fields(SUITE_1, origin, nonce, &client_nonce, &signer, sync_ids);
    let signature = keys.sign(SignatureLabel::Login, &fields, random)?;
    Ok(Body::Login {
        client_nonce,
        signer,
        sync_ids: sync_ids.to_vec(),
        suite: u64::from(SUITE_1),
        signature: signature.to_vec(),
    })
}

/// Checks a `login`'s signature with the signer's `keys`, as the relay does (7.1 step 3), for a
/// relay whose own public origin is `origin` and that sent `nonce`.
///
/// # Errors
///
/// [`Error::UnsupportedSuite`] for a suite other than 1; [`Error::Malformed`] when `body` is
/// not a login; [`Error::BadSignature`] when the signature does not check (`badLogin`).
pub fn check_login(
    body: &Body,
    origin: &str,
    nonce: &[u8; 32],
    keys: &PublicKeys,
) -> Result<(), Error> {
    let Body::Login {
        client_nonce,
        signer,
        sync_ids,
        suite,
        signature,
    } = body
    else {
        return Err(Error::Malformed);
    };
    if *suite != u64::from(SUITE_1) {
        return Err(Error::UnsupportedSuite);
    }
    let fields = login_fields(SUITE_1, origin, nonce, client_nonce, signer, sync_ids);
    keys.verify(SignatureLabel::Login, &fields, signature)
        .map_err(|_| Error::BadSignature)
}
