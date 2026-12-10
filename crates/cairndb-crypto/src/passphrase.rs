//! Stretching a passphrase into a key slot's secret (`spec/encryption.md` section 5.1, kind 2):
//! Argon2id, version 0x13, of the passphrase in Unicode NFC, within fixed limits of cost.

use argon2::{Algorithm, Argon2, Block, Params, Version};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroize;

use crate::error::Error;
use crate::key::{KEY_LENGTH, Key};

/// The Argon2id cost of a passphrase slot: its memory, passes and lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassphraseCost {
    /// Memory in KiB: 65,536 (64 MiB) to 1,048,576 (1 GiB).
    pub memory_kib: u32,
    /// Passes over the memory: 3 to 64.
    pub passes: u32,
    /// Lanes: 1 to 16.
    pub lanes: u8,
}

impl PassphraseCost {
    /// The least cost a slot may have: 64 MiB, 3 passes, 1 lane.
    pub const MINIMUM: Self = Self {
        memory_kib: 65_536,
        passes: 3,
        lanes: 1,
    };

    /// Checks the cost against the limits of section 5.1. A slot outside them is damage, so a
    /// changed key file can neither weaken the stretching nor make a device spend unbounded
    /// memory.
    ///
    /// # Errors
    ///
    /// [`Error::CostOutOfLimits`] when the memory, the passes or the lanes are outside the limits.
    pub fn check(self) -> Result<(), Error> {
        if (65_536..=1_048_576).contains(&self.memory_kib)
            && (3..=64).contains(&self.passes)
            && (1..=16).contains(&self.lanes)
        {
            Ok(())
        } else {
            Err(Error::CostOutOfLimits)
        }
    }
}

/// The secret `S` of a passphrase slot: Argon2id (version 0x13, 32 bytes of output) of
/// `passphrase` as UTF-8 after normalisation to NFC, with `cost` and the slot's 16-byte `salt`.
/// The cost is checked first and Argon2id is never run outside the limits.
///
/// # Errors
///
/// [`Error::CostOutOfLimits`] when `cost` is outside the limits; [`Error::PassphraseTooLong`]
/// when the passphrase is over a third of 4 GiB (its NFC form could pass Argon2's limit);
/// [`Error::OutOfMemory`] when the device cannot give the memory `cost` asks for.
pub fn passphrase_secret(
    passphrase: &str,
    cost: PassphraseCost,
    salt: &[u8; 16],
) -> Result<Key, Error> {
    cost.check()?;
    let params = Params::new(
        cost.memory_kib,
        cost.passes,
        u32::from(cost.lanes),
        Some(KEY_LENGTH),
    )
    .map_err(|_| Error::CostOutOfLimits)?;
    // NFC makes a string at most three times longer (UAX #15), so one allocation holds it and no
    // outgrown copy is freed unwiped; Argon2 takes at most 4 GiB of it.
    let capacity = passphrase.len().saturating_mul(3);
    if u32::try_from(capacity).is_err() {
        return Err(Error::PassphraseTooLong);
    }
    let mut normalised = String::new();
    normalised
        .try_reserve_exact(capacity)
        .map_err(|_| Error::OutOfMemory)?;
    normalised.extend(passphrase.nfc());
    // The working memory, owned here so that it is wiped: its last blocks give the secret.
    let mut memory = Vec::new();
    let result = memory
        .try_reserve_exact(params.block_count())
        .map_err(|_| Error::OutOfMemory)
        .and_then(|()| {
            memory.resize(params.block_count(), Block::new());
            let mut secret = Key::from_bytes([0; KEY_LENGTH]);
            Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
                .hash_password_into_with_memory(
                    normalised.as_bytes(),
                    salt,
                    secret.as_mut_bytes(),
                    &mut memory,
                )
                // The cost, the salt and the passphrase's length are within Argon2's limits.
                .map_err(|_| Error::CostOutOfLimits)?;
            Ok(secret)
        });
    memory.zeroize();
    normalised.zeroize();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn a_cost_outside_the_limits_is_refused_without_running() {
        let cases = [
            (65_535, 3, 1),
            (1_048_577, 3, 1),
            (65_536, 2, 1),
            (65_536, 65, 1),
            (65_536, 3, 0),
            (65_536, 3, 17),
            (u32::MAX, u32::MAX, u8::MAX),
        ];
        for (memory_kib, passes, lanes) in cases {
            let cost = PassphraseCost {
                memory_kib,
                passes,
                lanes,
            };
            assert_eq!(
                passphrase_secret("x", cost, &[0; 16]).unwrap_err(),
                Error::CostOutOfLimits,
                "{cost:?}"
            );
        }
        for (memory_kib, passes, lanes) in [(65_536, 3, 1), (1_048_576, 64, 16)] {
            let cost = PassphraseCost {
                memory_kib,
                passes,
                lanes,
            };
            assert_eq!(cost.check(), Ok(()));
        }
    }
}
