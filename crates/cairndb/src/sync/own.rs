//! This device's own ids, keys and transactions (`spec/sync.md` section 7.9): whether the
//! keys own the id the core writes under, new keys when they do not, the transactions handed to
//! the machine, and the earlier keys forgotten once the device has left.

use std::collections::{BTreeMap, BTreeSet};

use cairndb_core::{Database, Result, SyncChange, SyncMeta};
use cairndb_crypto::OsRandom;
use cairndb_sync::SendError;
use cairndb_sync::device_list::{DeviceId, Fingerprint, device_id};
use cairndb_sync::protocol::{Action, DatabaseSync, Event, Failed};

use super::actions::Kept;
use super::host::{SyncHost, no_random, take_offset};
use super::keys;

impl SyncHost {
    /// Forgets the seeds of this device's earlier keys once this device has left the
    /// database: until then a copy on this machine may still find its keys by them
    /// (`spec/storage.md` section 15.1).
    /// Earlier keys the device list still shows current stay even then: a copy on this
    /// machine uses them. The current keys stay, for [`SyncHost::resume`];
    /// [`forget_device_keys`](super::forget_device_keys) forgets them when the database is
    /// deleted.
    pub(super) fn forget_removed_keys(&mut self) -> Result<()> {
        let left = self
            .sync_id
            .and_then(|sync_id| self.machine.database(&sync_id))
            .is_some_and(DatabaseSync::has_left);
        if !left {
            return Ok(());
        }
        let Some(status) = self.status() else {
            return Ok(());
        };
        // Earlier keys the list still shows current are another copy's on this machine, which
        // shares the key store: they stay for it.
        let current: BTreeSet<Fingerprint> = status
            .devices
            .iter()
            .filter(|d| d.current)
            .map(|d| d.fingerprint)
            .collect();
        for (fingerprint, _) in &self.state.earlier_keys {
            if !current.contains(fingerprint) && self.forgotten.insert(*fingerprint) {
                keys::forget(self.store.as_ref(), fingerprint)?;
            }
        }
        Ok(())
    }

    /// Whether the core writes under an id the device's current keys own: one the machine
    /// seals under (`spec/sync.md` section 7.9).
    fn owns_core_id(&self, db: &Database) -> bool {
        self.sync_id
            .and_then(|sync_id| self.machine.database(&sync_id))
            .is_some_and(|sync| sync.device_ids().contains(&db.device_id()))
    }

    /// When the core writes under an id the keys do not own (a copy or a restore, or a cut-off
    /// that set this device's writes aside), or the log holds writes it never sent
    /// under an earlier id, tells the machine, before anything
    /// is handed: it asks for new keys, and seals and reports nothing until they come. While
    /// a change of keys is under way the machine seals nothing either, and is told once it
    /// ends.
    pub(super) fn check_owned(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        if self.joining() || self.state.new_keys_needed.is_some() || self.previous.is_some() {
            return Ok(());
        }
        if self.owns_core_id(db) && !db.has_unsent_under_earlier_id()? {
            return Ok(());
        }
        // The keys that the `create` names must stay until the relay has it, and until what other
        // ids wrote before is sent: no later keys own those ids.
        if !self.state.created || !self.unsent_first_ids(db)?.is_empty() {
            return Ok(());
        }
        self.handle(db, Event::IdNotOwned { sync_id }, now)
    }

    /// The other ids that the `create` names beside the core's, with writes in no batch yet: those
    /// of a database that started over, or was copied before it synced. Each is sent under itself,
    /// as moving them together would make each write count as having seen those before it, and
    /// close open conflicts (`spec/sync.md` section 7.9). Each with its last write.
    ///
    /// Not an id left for another copy, which holds the same writes and sends them, nor one with
    /// a cut-off.
    pub(super) fn unsent_first_ids(&self, db: &Database) -> Result<Vec<(DeviceId, u64)>> {
        let (Some(sync_id), Some(keys)) = (self.sync_id, self.keys) else {
            return Ok(Vec::new());
        };
        let Some(sync) = self.machine.database(&sync_id) else {
            return Ok(Vec::new());
        };
        let core = db.device_id();
        let derived = device_id(&sync_id, &keys);
        let mut first = sync.bound_ids();
        first.retain(|id| *id != core && *id != derived);
        if first.is_empty() {
            return Ok(Vec::new());
        }
        let excluded = db.excluded_ids()?;
        let sealed: BTreeMap<DeviceId, u64> = db.sealed_own_ids()?.into_iter().collect();
        let held = db.version_vector()?;
        Ok(first
            .into_iter()
            .filter(|id| !excluded.contains(id))
            .filter_map(|id| Some((id, *held.get(&id)?, *sealed.get(&id)?)))
            .filter(|(_, held, sealed)| held > sealed)
            .map(|(id, held, _)| (id, held))
            .collect())
    }

    /// New device keys (`spec/sync.md` section 7.9), after the machine asked for them. In one
    /// SQLite transaction the file takes the keys' fingerprints, the entry and grants that add
    /// them, the state, and the id they derive, with the transactions the device never sent
    /// moved under it (`spec/storage.md` section 15.1). When that fails, the new keys are
    /// forgotten and the host is broken: the machine already holds them. While the machine
    /// cannot take new keys yet, they are made again at a later call.
    pub(super) fn replace_keys(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let (Some(sync_id), Some(old)) = (self.sync_id, self.keys) else {
            return Ok(());
        };
        // The take's own offset (`spec/storage.md` section 15.1), drawn before anything
        // changes: without random bytes no keys are made and nothing is taken.
        let offset = take_offset()?;
        // Judged while the machine still has the old keys.
        let left = self.left_ids_that_move(db)?;
        let device = keys::make_pending(db, self.store.as_ref())?;
        let new = device.public_keys().fingerprint();
        let actions = match self.machine.replace_keys(&sync_id, device, now, &OsRandom) {
            Ok(actions) => actions,
            Err(Failed { actions, error }) => {
                keys::forget_pending(db, self.store.as_ref())?;
                self.carry(db, actions, now)?;
                return match error {
                    // Not now (a reset or a change under way, not current): a later call.
                    SendError::Refused(_) => Ok(()),
                    SendError::Random(_) => Err(no_random()),
                };
            }
        };
        let id = device_id(&sync_id, &new);
        let mut from = self.unsent(db)?;
        from.extend(&left);
        let mut kept = Kept::default();
        let rest: Vec<Action> = actions
            .into_iter()
            .filter_map(|action| kept.take(action))
            .collect();
        let mut state = self.state.clone();
        state.new_keys_needed = None;
        state.left_ids.extend(left.iter().map(|(id, _)| (*id, 0)));
        kept.put_in(&mut state);
        let encoded = state.encode();
        let mut changes = vec![
            SyncChange::Meta(SyncMeta::PreviousKeys, Some(&old)),
            SyncChange::Meta(SyncMeta::Keys, Some(&new)),
            SyncChange::Meta(SyncMeta::PendingKeys, None),
            SyncChange::Meta(SyncMeta::State, Some(&encoded)),
            SyncChange::TakeDeviceId {
                id,
                from: &from,
                offset,
            },
        ];
        let entries = kept.entries()?;
        changes.extend(kept.changes(&entries));
        if let Err(error) = db.write_sync(&changes) {
            // The machine holds the new keys; the file does not: resume from the file.
            self.broken = true;
            #[cfg(feature = "attachments")]
            cairndb_core::attachments::set_reachable(db, None);
            // The write's error is the one the app hears; a failure to forget is logged, and the
            // keys stay pending in the file, to be forgotten at the next resume.
            if let Err(also) = keys::forget(self.store.as_ref(), &new) {
                db.log_sync_warning(
                    "keysNotForgotten",
                    &format!("new device keys were not forgotten: {}", also.message()),
                );
            }
            return Err(error);
        }
        self.state = state;
        self.previous = Some(old);
        self.keys = Some(new);
        for (moved, kept_last) in from {
            self.handed.insert(moved, kept_last);
        }
        self.handed.insert(id, 0);
        self.carry(db, rest, now)?;
        // What the take moved is set aside no more.
        self.give_core_state(db, now)
    }

    /// The own ids that may hold transactions never sent, each with the last write number that
    /// stays under it, the last one sealed: the current id, and every earlier one. Writes the
    /// original made under its id before a copy stay: the original sends them. So do the
    /// transactions of every id the core left for another copy (`spec/storage.md` section 4.5),
    /// until this device removed its keys ([`SyncHost::left_ids_that_move`]).
    fn unsent(&self, db: &Database) -> Result<Vec<(DeviceId, u64)>> {
        let core = db.device_id();
        let mut from = db.sealed_own_ids()?;
        from.retain(|(id, _)| *id != core);
        if !db.left_device_ids()?.contains(&core) {
            // Also what a copy of the whole machine sent under it, as this device wrote it.
            let sealed = self.chains.get(&core).map_or(0, |chain| chain.last_write);
            let brought = db.brought_writes()?.get(&core).copied().unwrap_or(0);
            from.push((core, sealed.max(brought)));
        }
        Ok(from)
    }

    /// Hands the machine the transactions of the core's current id it has not handed yet, a
    /// part at a time: only while the current keys own that id and no new keys are awaited,
    /// so that nothing is sealed under an id another copy also uses (`spec/sync.md` section
    /// 7.9). Those of the other ids that the `create` names go with them.
    pub(super) fn hand_own(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        if self.joining() || self.state.new_keys_needed.is_some() {
            return Ok(());
        }
        let held = db.version_vector()?;
        let mut last = self.unsent_first_ids(db)?;
        if self.owns_core_id(db) {
            let core = db.device_id();
            last.extend(held.get(&core).map(|held| (core, *held)));
        }
        let handed = |id: &DeviceId| self.handed.get(id).copied().unwrap_or(0);
        last.retain(|(id, held)| *held > handed(id));
        if last.is_empty() {
            return Ok(());
        }
        let generation = self.generation;
        let mut vector: BTreeMap<DeviceId, u64> = held.keys().map(|id| (*id, u64::MAX)).collect();
        vector.extend(last.iter().map(|(id, _)| (*id, handed(id))));
        let mut after = None;
        loop {
            let page = db.entries_page(&vector, after, 1 << 20)?;
            if !page.entries.is_empty() {
                let mut transactions: Vec<Vec<u8>> = page
                    .entries
                    .into_iter()
                    .map(crate::Entry::into_bytes)
                    .collect();
                if last.len() > 1 {
                    // A batch holds one id's: together, they make few batches. A transaction's
                    // encoding starts with the id: an array's head, a byte string's, 16 bytes.
                    transactions.sort_by(|a, b| a.get(2..18).cmp(&b.get(2..18)));
                }
                self.handle(
                    db,
                    Event::Transactions {
                        sync_id,
                        transactions,
                    },
                    now,
                )?;
                // A refused claim made the machine again: it is handed from the file anew.
                if self.generation != generation {
                    return Ok(());
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        self.handed.extend(last);
        Ok(())
    }
}
