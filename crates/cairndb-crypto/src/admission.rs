//! The MAC of an admission token, which an app's server makes and a relay checks before it
//! creates a database (`spec/sync.md` section 10.3).

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::Key;

/// What every admission token's MAC starts with, so that no other MAC of the same key could
/// pass for one.
const LABEL: &[u8] = b"cairndb/admission-token\0";

/// `HMAC-SHA-256(key, "cairndb/admission-token" || 0x00 || body)`: the MAC of an admission
/// token's `body`, everything before the MAC. A relay checks it with [`verify_admission_mac`].
#[must_use]
pub fn admission_mac(key: &Key, body: &[u8]) -> [u8; 32] {
    token_mac(key, body).finalize().into_bytes().into()
}

/// Whether `mac` is the MAC of `body` under `key` ([`admission_mac`]), compared in constant
/// time. A MAC of another length is not.
#[must_use]
pub fn verify_admission_mac(key: &Key, body: &[u8], mac: &[u8]) -> bool {
    token_mac(key, body).verify_slice(mac).is_ok()
}

fn token_mac(key: &Key, body: &[u8]) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes())
        .expect("HMAC takes a key of any length");
    mac.update(LABEL);
    mac.update(body);
    mac
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn a_mac_checks_only_for_its_key_and_body() {
        let key = Key::from_bytes([1; 32]);
        let mac = admission_mac(&key, b"body");
        assert!(verify_admission_mac(&key, b"body", &mac));
        assert!(!verify_admission_mac(
            &Key::from_bytes([2; 32]),
            b"body",
            &mac
        ));
        assert!(!verify_admission_mac(&key, b"bodY", &mac));
        let mut changed = mac;
        changed[0] ^= 1;
        assert!(!verify_admission_mac(&key, b"body", &changed));
        assert!(!verify_admission_mac(&key, b"body", &mac[..31]));
        assert!(!verify_admission_mac(&key, b"body", &[]));
    }

    #[test]
    fn the_label_is_in_the_mac() {
        let key = Key::from_bytes([1; 32]);
        let plain: [u8; 32] = <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes())
            .unwrap()
            .chain_update(b"body")
            .finalize()
            .into_bytes()
            .into();
        assert_ne!(admission_mac(&key, b"body"), plain);
    }
}
