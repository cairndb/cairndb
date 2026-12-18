//! Admission by token (`spec/sync.md` section 10.3): the app's server signs a token for each
//! database it lets a device create, with a key it shares with the relay, and the device sends
//! it as the admission value of `createDatabase`. The token names the database, the time it
//! expires and the app's own account for it (its subject), so it creates that one database,
//! only until then; a token sent again finds the database there (`databaseExists`). A token
//! whose expiry is further ahead than the policy's longest life is refused too, so that a
//! server that writes the time in the wrong unit does not make tokens that never expire.
//!
//! A token's bytes: version 1 (1 byte), the sync id (16), the expiry in milliseconds since
//! the Unix epoch (8, big-endian), the subject's length (1 byte, at most 64) and the subject,
//! then `HMAC-SHA-256(key, "cairndb/admission-token" || 0x00 || everything before)` (32).

use cairndb_crypto::{Key, admission_mac, verify_admission_mac};
use cairndb_sync::device_list::SyncId;

use crate::access::{Access, AdmissionRequest, Admit};

/// The version byte of an admission token.
pub const ADMISSION_TOKEN_VERSION: u8 = 1;
/// The longest subject an admission token may name, in bytes.
pub const MAX_ADMISSION_SUBJECT: usize = 64;

/// The bytes before the subject: version, sync id, expiry and the subject's length.
const HEAD: usize = 1 + 16 + 8 + 1;
/// The MAC's length.
const MAC: usize = 32;

/// An admission token for `sync_id`, valid until `expires` (milliseconds since the Unix
/// epoch), for the app's account `subject`: what an app's server makes. `None` when
/// `subject` is longer than [`MAX_ADMISSION_SUBJECT`].
#[must_use]
pub fn admission_token(
    key: &Key,
    sync_id: &SyncId,
    expires: u64,
    subject: &[u8],
) -> Option<Vec<u8>> {
    if subject.len() > MAX_ADMISSION_SUBJECT {
        return None;
    }
    let mut token = Vec::with_capacity(HEAD + subject.len() + MAC);
    token.push(ADMISSION_TOKEN_VERSION);
    token.extend_from_slice(sync_id);
    token.extend_from_slice(&expires.to_be_bytes());
    token.push(u8::try_from(subject.len()).ok()?);
    token.extend_from_slice(subject);
    let mac = admission_mac(key, &token);
    token.extend_from_slice(&mac);
    Some(token)
}

/// The admission policy that creates a database only for a valid token signed with one of
/// its keys: more than one while the operator moves from an old key to a new one. Anything
/// else is refused: no token, a token of another form or version, a MAC that no key gives,
/// another database's token, or one expired. Connections, logins and blob requests pass.
///
/// The databases-per-admission quota counts each database under its token's subject; a
/// database whose token has an empty subject is not counted.
#[derive(Clone)]
pub struct TokenAdmission {
    keys: Vec<Key>,
    longest_life: u64,
}

/// The longest a token may be valid from when the relay checks it, unless set otherwise: an
/// hour, in milliseconds.
pub const ADMISSION_TOKEN_LONGEST_LIFE: u64 = 60 * 60_000;

impl TokenAdmission {
    /// The policy with these keys, refusing tokens that expire more than
    /// [`ADMISSION_TOKEN_LONGEST_LIFE`] after they are checked; `None` when there is no key.
    #[must_use]
    pub fn new(keys: Vec<Key>) -> Option<Self> {
        (!keys.is_empty()).then_some(Self {
            keys,
            longest_life: ADMISSION_TOKEN_LONGEST_LIFE,
        })
    }

    /// The same policy, refusing tokens that expire more than `longest_life` milliseconds after
    /// they are checked.
    #[must_use]
    pub fn with_longest_life(mut self, longest_life: u64) -> Self {
        self.longest_life = longest_life;
        self
    }

    /// The subject of `token` if it is a valid token for `sync_id` at `now`.
    #[must_use]
    pub fn check(&self, token: &[u8], sync_id: &SyncId, now: u64) -> Option<Vec<u8>> {
        let (body, mac) = token.split_at_checked(token.len().checked_sub(MAC)?)?;
        if body.len() < HEAD || body[0] != ADMISSION_TOKEN_VERSION {
            return None;
        }
        let subject = &body[HEAD..];
        if usize::from(body[HEAD - 1]) != subject.len() || subject.len() > MAX_ADMISSION_SUBJECT {
            return None;
        }
        // Only the token's form is read before its MAC checks; no field counts until then.
        // Every key is tried, so the time taken does not tell which one matched.
        let signed = self.keys.iter().fold(false, |found, key| {
            verify_admission_mac(key, body, mac) | found
        });
        if !signed || body[1..17] != sync_id[..] {
            return None;
        }
        let expires = u64::from_be_bytes(body[17..25].try_into().ok()?);
        let in_life = now < expires && expires - now <= self.longest_life;
        in_life.then(|| subject.to_vec())
    }
}

impl std::fmt::Debug for TokenAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TokenAdmission({} keys)", self.keys.len())
    }
}

impl Access for TokenAdmission {
    fn admit(&self, request: &AdmissionRequest<'_>) -> Admit {
        let subject = request
            .admission
            .and_then(|token| self.check(token, request.sync_id, request.now));
        match subject {
            None => Admit::Refused,
            Some(subject) => Admit::Admitted {
                counted_as: (!subject.is_empty()).then_some(subject),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNC_ID: SyncId = [7; 16];
    const NOW: u64 = 1_800_000_000_000;

    fn key(byte: u8) -> Key {
        Key::from_bytes([byte; 32])
    }

    fn policy() -> TokenAdmission {
        TokenAdmission::new(vec![key(1)]).unwrap()
    }

    #[test]
    fn a_token_admits_its_database_until_it_expires() {
        let token = admission_token(&key(1), &SYNC_ID, NOW + 1, b"account-1").unwrap();
        assert_eq!(token.len(), HEAD + 9 + MAC);
        assert_eq!(
            policy().check(&token, &SYNC_ID, NOW),
            Some(b"account-1".to_vec())
        );
        assert_eq!(policy().check(&token, &SYNC_ID, NOW + 1), None, "expired");
        assert_eq!(
            policy().check(&token, &[8; 16], NOW),
            None,
            "another database"
        );
        let hour = ADMISSION_TOKEN_LONGEST_LIFE;
        let far = admission_token(&key(1), &SYNC_ID, NOW + hour + 1, b"").unwrap();
        assert_eq!(policy().check(&far, &SYNC_ID, NOW), None, "too far ahead");
        assert!(policy().check(&far, &SYNC_ID, NOW + 1).is_some());
        let longer = policy().with_longest_life(2 * hour);
        assert!(longer.check(&far, &SYNC_ID, NOW).is_some());
    }

    #[test]
    fn a_forged_or_changed_token_is_refused() {
        let token = admission_token(&key(1), &SYNC_ID, NOW + 60_000, b"").unwrap();
        assert!(policy().check(&token, &SYNC_ID, NOW).is_some());
        let forged = admission_token(&key(2), &SYNC_ID, NOW + 60_000, b"").unwrap();
        assert_eq!(policy().check(&forged, &SYNC_ID, NOW), None);
        for at in 0..token.len() {
            let mut changed = token.clone();
            changed[at] ^= 1;
            assert_eq!(policy().check(&changed, &SYNC_ID, NOW), None, "byte {at}");
        }
        for length in 0..token.len() {
            assert_eq!(policy().check(&token[..length], &SYNC_ID, NOW), None);
        }
        let mut longer = token.clone();
        longer.push(0);
        assert_eq!(policy().check(&longer, &SYNC_ID, NOW), None);
    }

    #[test]
    fn every_key_given_is_accepted() {
        let both = TokenAdmission::new(vec![key(1), key(2)]).unwrap();
        for byte in [1, 2] {
            let token = admission_token(&key(byte), &SYNC_ID, NOW + 1, b"a").unwrap();
            assert!(both.check(&token, &SYNC_ID, NOW).is_some());
        }
        assert!(TokenAdmission::new(Vec::new()).is_none());
        assert_eq!(format!("{both:?}"), "TokenAdmission(2 keys)");
    }

    #[test]
    fn the_subject_is_what_the_quota_counts() {
        let request = |admission| AdmissionRequest {
            app_token: None,
            admission,
            sync_id: &SYNC_ID,
            now: NOW,
        };
        assert_eq!(policy().admit(&request(None)), Admit::Refused);
        let named = admission_token(&key(1), &SYNC_ID, NOW + 1, b"account-1").unwrap();
        assert_eq!(
            policy().admit(&request(Some(&named))),
            Admit::Admitted {
                counted_as: Some(b"account-1".to_vec())
            }
        );
        let unnamed = admission_token(&key(1), &SYNC_ID, NOW + 1, b"").unwrap();
        assert_eq!(
            policy().admit(&request(Some(&unnamed))),
            Admit::Admitted { counted_as: None }
        );
        let shown = format!("{:?}", request(Some(&named)));
        assert!(shown.contains("admission: Some(\"67 bytes\")"), "{shown}");
        assert!(!shown.contains("97"), "no byte of the token: {shown}");
        assert!(admission_token(&key(1), &SYNC_ID, NOW, &[0; 65]).is_none());
        assert!(admission_token(&key(1), &SYNC_ID, NOW, &[0; 64]).is_some());
    }
}
