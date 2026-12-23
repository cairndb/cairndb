//! The database keys a device holds, by epoch (`spec/encryption.md` section 8, `spec/sync.md`
//! section 6.5), and the keys of batches and reports derived from them.

use std::collections::BTreeMap;

use cairndb_crypto::{DeriveLabel, Key, check_values_match, database_key_check, derive};

use crate::device_list::{DeviceList, SyncId};

/// The database keys of one database that this device holds, from the grants it opened: each
/// with its epoch and key check value. An epoch number may have two keys, one per branch of a
/// forked device list (encryption.md 8.3 step 7); a batch of that epoch is opened with each in
/// turn.
#[derive(Debug)]
pub struct EpochKeys {
    sync_id: SyncId,
    keys: BTreeMap<u32, Vec<([u8; 32], Key)>>,
}

impl EpochKeys {
    /// No keys yet, for the database `sync_id`.
    #[must_use]
    pub fn new(sync_id: SyncId) -> Self {
        Self {
            sync_id,
            keys: BTreeMap::new(),
        }
    }

    /// The database's sync id.
    #[must_use]
    pub fn sync_id(&self) -> SyncId {
        self.sync_id
    }

    /// Keeps `key` as a key of `epoch`, unless it is held already. The caller has opened it from
    /// a grant and checked its key check value against an entry that starts the epoch (8.3).
    pub fn insert(&mut self, epoch: u32, key: Key) {
        let check = database_key_check(&key, &self.sync_id, epoch);
        let keys = self.keys.entry(epoch).or_default();
        if !keys
            .iter()
            .any(|(held, _)| check_values_match(held, &check))
        {
            keys.push((check, key));
        }
    }

    /// Forgets the key of `epoch` whose key check value is `check`: its epoch entry left the
    /// list (the relay refused this device's own entry for good).
    pub fn forget(&mut self, epoch: u32, check: &[u8; 32]) {
        if let Some(keys) = self.keys.get_mut(&epoch) {
            keys.retain(|(held, _)| !check_values_match(held, check));
            if keys.is_empty() {
                self.keys.remove(&epoch);
            }
        }
    }

    /// The keys held of `epoch`: none, one, or two on a forked list.
    pub fn of_epoch(&self, epoch: u32) -> impl Iterator<Item = &Key> {
        self.keys
            .get(&epoch)
            .into_iter()
            .flatten()
            .map(|(_, key)| key)
    }

    /// Whether a key of `epoch` is held.
    #[must_use]
    pub fn holds(&self, epoch: u32) -> bool {
        self.keys.contains_key(&epoch)
    }

    /// Whether the key of `epoch` with the key check value `check` is held. A forked list can
    /// start one epoch number twice, with two keys (6.5): the device needs both.
    #[must_use]
    pub fn holds_check(&self, epoch: u32, check: &[u8; 32]) -> bool {
        self.keys
            .get(&epoch)
            .is_some_and(|keys| keys.iter().any(|(held, _)| check_values_match(held, check)))
    }

    /// Whether an object of `epoch` that no held key opens should wait for a key rather than
    /// be refused: when one of `checks`, the key check values of the entries that start the
    /// epoch, names a key not held (the other branch of a fork, encryption.md 9.4 step 2).
    #[must_use]
    pub fn lacks_one_of(&self, epoch: u32, checks: &[[u8; 32]]) -> bool {
        checks.iter().any(|check| !self.holds_check(epoch, check))
    }

    /// The key of `epoch` whose key check value is `check`, if held.
    #[must_use]
    pub fn with_check(&self, epoch: u32, check: &[u8; 32]) -> Option<&Key> {
        self.keys
            .get(&epoch)?
            .iter()
            .find(|(held, _)| check_values_match(held, check))
            .map(|(_, key)| key)
    }

    /// Every key held, with its epoch, the lowest epoch first.
    pub fn all(&self) -> impl Iterator<Item = (u32, &Key)> {
        self.keys
            .iter()
            .flat_map(|(epoch, keys)| keys.iter().map(move |(_, key)| (*epoch, key)))
    }

    /// The key of the newest epoch held that an entry of `list` starts which is not void: what
    /// a report is sealed under when the device lacks the current epoch's key (`spec/sync.md`
    /// section 8.1).
    #[must_use]
    pub fn newest(&self, list: &DeviceList) -> Option<(u32, &Key)> {
        self.keys.iter().rev().find_map(|(epoch, keys)| {
            let checks = list.epoch_key_checks(*epoch);
            let (_, key) = keys.iter().find(|(held, _)| checks.contains(held))?;
            Some((*epoch, key))
        })
    }

    /// The key new batches and reports are sealed under: that of the current epoch of `list`
    /// (6.5), the one whose key check value the current epoch entry names. `None` when the list
    /// has no current epoch (it needs a rotation, and nothing is sealed until it has one) or this
    /// device lacks that key (it asks for its grant).
    #[must_use]
    pub fn current(&self, list: &DeviceList) -> Option<(u32, &Key)> {
        let epoch = list.state().epoch()?;
        let (check, _) = list.entry(&epoch.entry)?.body().key_check_and_grant()?;
        self.keys
            .get(&epoch.number)?
            .iter()
            .find(|(held, _)| check_values_match(held, check))
            .map(|(_, key)| (epoch.number, key))
    }

    /// The key of one epoch's batches: `derive(database key, "batch-key", sync id || epoch)`
    /// (encryption.md section 9.3).
    #[must_use]
    pub fn batch_key(&self, database_key: &Key, epoch: u32) -> Key {
        derive(
            database_key.as_bytes(),
            DeriveLabel::BatchKey,
            &self.context(epoch),
        )
    }

    /// The key of one epoch's reports: `derive(database key, "report-key", sync id || epoch)`
    /// (sync.md section 8.1).
    #[must_use]
    pub fn report_key(&self, database_key: &Key, epoch: u32) -> Key {
        derive(
            database_key.as_bytes(),
            DeriveLabel::ReportKey,
            &self.context(epoch),
        )
    }

    fn context(&self, epoch: u32) -> [u8; 20] {
        let mut context = [0; 20];
        context[..16].copy_from_slice(&self.sync_id);
        context[16..].copy_from_slice(&epoch.to_be_bytes());
        context
    }
}
