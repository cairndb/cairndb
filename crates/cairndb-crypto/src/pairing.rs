//! The MAC of a scanned pairing code's mailbox slots (`spec/sync.md` section 9.1).

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::Key;

/// `HMAC-SHA-256(mac_key, slot || payload)`: the MAC of a scanned pairing code's slot body, with
/// the MAC key derived from the code's secret (`derive(secret, "pairing-mac", "")`). A receiver
/// compares it in constant time ([`check_values_match`](crate::check_values_match)).
#[must_use]
pub fn pairing_mac(mac_key: &Key, slot: u8, payload: &[u8]) -> [u8; 32] {
    let mut mac = hmac(mac_key);
    mac.update(&[slot]);
    mac.update(payload);
    mac.finalize().into_bytes().into()
}

fn hmac(key: &Key) -> Hmac<Sha256> {
    <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes())
        .expect("HMAC takes a key of any length")
}
