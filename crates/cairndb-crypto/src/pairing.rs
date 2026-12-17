//! The MAC of a scanned pairing code's mailbox slots (`spec/sync.md` section 9.1).

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::Key;

/// `HMAC-SHA-256(mac_key, slot || payload)`: the MAC of a scanned pairing code's slot body, with
/// the MAC key derived from the code's secret (`derive(secret, "pairing-mac", "")`). A receiver
/// checks it with [`verify_pairing_mac`].
#[must_use]
pub fn pairing_mac(mac_key: &Key, slot: u8, payload: &[u8]) -> [u8; 32] {
    slot_mac(mac_key, slot, payload)
        .finalize()
        .into_bytes()
        .into()
}

/// Whether `mac` is the MAC of `payload` in `slot` ([`pairing_mac`]), compared in constant
/// time. A MAC of another length is not.
#[must_use]
pub fn verify_pairing_mac(mac_key: &Key, slot: u8, payload: &[u8], mac: &[u8]) -> bool {
    slot_mac(mac_key, slot, payload).verify_slice(mac).is_ok()
}

fn slot_mac(mac_key: &Key, slot: u8, payload: &[u8]) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(mac_key.as_bytes())
        .expect("HMAC takes a key of any length");
    mac.update(&[slot]);
    mac.update(payload);
    mac
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn a_mac_checks_only_for_its_key_slot_and_payload() {
        let key = Key::from_bytes([1; 32]);
        let mac = pairing_mac(&key, 1, b"payload");
        assert!(verify_pairing_mac(&key, 1, b"payload", &mac));
        assert!(!verify_pairing_mac(
            &Key::from_bytes([2; 32]),
            1,
            b"payload",
            &mac
        ));
        assert!(!verify_pairing_mac(&key, 2, b"payload", &mac));
        assert!(!verify_pairing_mac(&key, 1, b"payloaD", &mac));
        let mut changed = mac;
        changed[31] ^= 1;
        assert!(!verify_pairing_mac(&key, 1, b"payload", &changed));
        assert!(
            !verify_pairing_mac(&key, 1, b"payload", &mac[..31]),
            "a shorter MAC"
        );
        assert!(!verify_pairing_mac(&key, 1, b"payload", &[]));
    }
}
