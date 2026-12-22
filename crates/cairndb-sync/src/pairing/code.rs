//! Pairing codes (`spec/sync.md` sections 9.1 and 9.2): the bytes of a scanned code and the
//! text of a typed one, and the mailbox id and MAC key their secrets give.

use std::fmt;

use zeroize::Zeroize;

use cairndb_crypto::{DeriveLabel, Key, RandomSource, derive};

use crate::cbor::Item;
use crate::device_list::{Fingerprint, SyncId};
use crate::error::Error;

/// The characters of a typed code: Crockford's base32, each worth its place (`0` is 0, `Z` 31).
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// How many characters a typed code has: 12, five bits each.
pub const TYPED_CODE_LENGTH: usize = 12;

/// The bits of a typed code's secret.
const TYPED_SECRET_BITS: u32 = 60;

/// A mailbox id (section 9.4).
pub type MailboxId = [u8; 16];

/// A scanned code (9.1): a random 32-byte secret, the database's sync id and its identity's
/// fingerprint, which the new device checks the device list against. Its `Debug` shows no
/// secret.
pub struct ScannedCode {
    secret: Key,
    /// The database's sync id.
    pub sync_id: SyncId,
    /// The identity's fingerprint.
    pub identity: Fingerprint,
}

impl ScannedCode {
    /// A code with a fresh random secret.
    ///
    /// # Errors
    ///
    /// The random source's error.
    pub fn new<R: RandomSource + ?Sized>(
        sync_id: SyncId,
        identity: Fingerprint,
        random: &R,
    ) -> Result<Self, R::Error> {
        let mut secret = [0; 32];
        let filled = random.fill_random(&mut secret);
        let key = Key::from_bytes(secret);
        secret.zeroize();
        filled?;
        Ok(Self::from_secret(key, sync_id, identity))
    }

    /// A code with the given secret.
    #[must_use]
    pub fn from_secret(secret: Key, sync_id: SyncId, identity: Fingerprint) -> Self {
        Self {
            secret,
            sync_id,
            identity,
        }
    }

    /// The code's bytes, for the app to show (for example as a QR code): the deterministic
    /// CBOR of `[1, secret, syncId, identity]`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut code = Item::Array(vec![
            Item::Unsigned(1),
            Item::Bytes(self.secret.as_bytes().to_vec()),
            Item::Bytes(self.sync_id.to_vec()),
            Item::Bytes(self.identity.to_vec()),
        ]);
        let bytes = code.encode();
        if let Item::Array(items) = &mut code {
            wipe(items);
        }
        bytes
    }

    /// Reads a code's bytes.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedVersion`] for a code of another version; [`Error::InvalidValue`]
    /// for bytes that are not a code.
    pub fn read(bytes: &[u8]) -> Result<Self, Error> {
        let Ok(Item::Array(mut items)) = Item::decode(bytes) else {
            return Err(Error::InvalidValue);
        };
        let read = Self::from_items(&items);
        wipe(&mut items);
        read
    }

    fn from_items(items: &[Item]) -> Result<Self, Error> {
        let [
            version,
            Item::Bytes(secret),
            Item::Bytes(sync_id),
            Item::Bytes(identity),
        ] = items
        else {
            return Err(Error::InvalidValue);
        };
        match version {
            Item::Unsigned(1) => {}
            Item::Unsigned(_) => return Err(Error::UnsupportedVersion),
            _ => return Err(Error::InvalidValue),
        }
        let mut secret: [u8; 32] = secret
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidValue)?;
        let key = Key::from_bytes(secret);
        secret.zeroize();
        Ok(Self {
            secret: key,
            sync_id: sync_id
                .as_slice()
                .try_into()
                .map_err(|_| Error::InvalidValue)?,
            identity: identity
                .as_slice()
                .try_into()
                .map_err(|_| Error::InvalidValue)?,
        })
    }

    /// The mailbox id: the first 16 bytes of `derive(secret, "pairing-mailbox", "")`.
    #[must_use]
    pub fn mailbox(&self) -> MailboxId {
        mailbox(self.secret.as_bytes())
    }

    /// The key of the slots' MACs: `derive(secret, "pairing-mac", "")`.
    #[must_use]
    pub fn mac_key(&self) -> Key {
        derive(self.secret.as_bytes(), DeriveLabel::PairingMac, &[])
    }
}

/// Wipes the byte strings of a code's CBOR items, which hold its secret.
fn wipe(items: &mut [Item]) {
    for item in items {
        if let Item::Bytes(bytes) = item {
            bytes.zeroize();
        }
    }
}

impl fmt::Debug for ScannedCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScannedCode")
            .field("sync_id", &self.sync_id)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// A typed code (9.2): a 60-bit random secret, written as 12 characters of Crockford's base32.
/// Its `Debug` shows no secret.
pub struct TypedCode {
    /// The secret as key material: the 8-byte big-endian number.
    secret: Key8,
}

/// Eight secret bytes, wiped when dropped.
struct Key8([u8; 8]);

impl Drop for Key8 {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl TypedCode {
    /// A code with a fresh random secret.
    ///
    /// # Errors
    ///
    /// The random source's error.
    pub fn new<R: RandomSource + ?Sized>(random: &R) -> Result<Self, R::Error> {
        let mut bytes = [0; 8];
        let filled = random.fill_random(&mut bytes);
        let mut secret = u64::from_be_bytes(bytes) >> (64 - TYPED_SECRET_BITS);
        bytes.zeroize();
        let code = Self::from_number(secret);
        secret.zeroize();
        filled?;
        Ok(code)
    }

    /// The code of a secret below 2⁶⁰ (higher bits are dropped).
    fn from_number(secret: u64) -> Self {
        let mut secret = secret & ((1 << TYPED_SECRET_BITS) - 1);
        let code = Self {
            secret: Key8(secret.to_be_bytes()),
        };
        secret.zeroize();
        code
    }

    /// The code of a secret, for the vectors.
    #[cfg(test)]
    pub(crate) fn from_number_for_test(secret: u64) -> Self {
        Self::from_number(secret)
    }

    /// The code's text, for the app to show: 12 characters, most significant bits first, in
    /// capitals with no separators (the app may group them as it likes).
    #[must_use]
    pub fn text(&self) -> String {
        let mut secret = u64::from_be_bytes(self.secret.0);
        let text = (0..TYPED_CODE_LENGTH)
            .rev()
            .map(|place| {
                let digit = ((secret >> (5 * place)) & 0x1f).to_le_bytes()[0];
                char::from(CROCKFORD[usize::from(digit)])
            })
            .collect();
        secret.zeroize();
        text
    }

    /// Reads a code as a person typed it: case, spaces and hyphens are ignored, and `I` and `L`
    /// read as `1`, `O` as `0`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidValue`] for any other character, or another number of characters.
    pub fn read(text: &str) -> Result<Self, Error> {
        let mut secret: u64 = 0;
        let read = read_digits(text, &mut secret).map(|()| Self::from_number(secret));
        secret.zeroize();
        read
    }

    /// The mailbox id: the first 16 bytes of `derive(secret, "pairing-mailbox", "")`, with the
    /// secret as its 8-byte big-endian number.
    #[must_use]
    pub fn mailbox(&self) -> MailboxId {
        mailbox(&self.secret.0)
    }
}

/// Reads a typed code's characters into `secret`, which the caller wipes whatever the result.
fn read_digits(text: &str, secret: &mut u64) -> Result<(), Error> {
    let mut count = 0;
    for c in text.chars() {
        if matches!(c, ' ' | '-') {
            continue;
        }
        let c = match c.to_ascii_uppercase() {
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        };
        let digit = u8::try_from(c)
            .ok()
            .and_then(|c| CROCKFORD.iter().zip(0..).find(|&(&d, _)| d == c))
            .map(|(_, value): (&u8, u64)| value)
            .ok_or(Error::InvalidValue)?;
        count += 1;
        if count > TYPED_CODE_LENGTH {
            return Err(Error::InvalidValue);
        }
        *secret = (*secret << 5) | digit;
    }
    if count != TYPED_CODE_LENGTH {
        return Err(Error::InvalidValue);
    }
    Ok(())
}

impl fmt::Debug for TypedCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedCode").finish_non_exhaustive()
    }
}

fn mailbox(secret: &[u8]) -> MailboxId {
    let key = derive(secret, DeriveLabel::PairingMailbox, &[]);
    key.as_bytes()[..16].try_into().expect("16 of 32 bytes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_codes_round_trip_and_refuse_other_text() {
        for secret in [0, 1, (1 << 60) - 1, 0x0bf7_6764_dcd7_5118] {
            let code = TypedCode::from_number(secret);
            let text = code.text();
            assert_eq!(text.len(), TYPED_CODE_LENGTH);
            let read = TypedCode::read(&text).unwrap();
            assert_eq!(read.secret.0, secret.to_be_bytes());
        }
        for bad in [
            "",
            "QXV7CKEDEM8RQ",
            "QXV7CKEDEM8U",
            "QXV7CKEDEM8*",
            "QXV7CKEDEM8é",
        ] {
            assert_eq!(
                TypedCode::read(bad).unwrap_err(),
                Error::InvalidValue,
                "{bad}"
            );
        }
    }

    #[test]
    fn scanned_codes_refuse_other_bytes() {
        let code = ScannedCode::from_secret(Key::from_bytes([7; 32]), [1; 16], [2; 32]);
        let read = ScannedCode::read(&code.encode()).unwrap();
        assert_eq!(read.mailbox(), code.mailbox());
        assert_eq!((read.sync_id, read.identity), ([1; 16], [2; 32]));
        let other = |version: u64, secret: usize| {
            Item::Array(vec![
                Item::Unsigned(version),
                Item::Bytes(vec![7; secret]),
                Item::Bytes(vec![1; 16]),
                Item::Bytes(vec![2; 32]),
            ])
            .encode()
        };
        assert_eq!(
            ScannedCode::read(&other(2, 32)).unwrap_err(),
            Error::UnsupportedVersion
        );
        assert_eq!(
            ScannedCode::read(&other(1, 31)).unwrap_err(),
            Error::InvalidValue
        );
        assert_eq!(ScannedCode::read(b"").unwrap_err(), Error::InvalidValue);
        assert!(!format!("{code:?}").contains("7, 7"));
    }
}
