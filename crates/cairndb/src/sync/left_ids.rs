//! What the files hold of an id left to another copy that no batch has (`spec/sync.md` section
//! 7.9): once the person removes the keys of that copy on this device, it goes on under this
//! device's new keys, or the app is told that it reaches nobody.

use cairndb_core::{Database, LeftUnsent, Result};
use cairndb_sync::device_list::DeviceId;
use cairndb_sync::protocol::{DatabaseSync, Event};

use super::host::SyncHost;
use super::record::keep_state;

impl SyncHost {
    /// Notes each id newly left to another copy, with how far the device list went then: what the
    /// keys of that id add later may be the other copy.
    pub(super) fn note_left_ids(&mut self, db: &mut Database) -> Result<()> {
        let mut new = db.left_device_ids()?;
        new.retain(|id| !self.state.left_ids.contains_key(id));
        if new.is_empty() {
            return Ok(());
        }
        let sync = self.sync_id.and_then(|id| self.machine.database(&id));
        let Some(number) = sync.map(DatabaseSync::list_number) else {
            return Ok(());
        };
        let new = new.into_iter().map(|id| (id, number));
        self.state.left_ids.extend(new);
        keep_state(db, &self.state)
    }

    /// Decides about the ids left to another copy whose keys this device removed: asks for new
    /// keys when their writes may move with them, and tells the app when they stay.
    pub(super) fn decide_left_ids(&mut self, db: &mut Database, now: u64) -> Result<()> {
        let Some(sync_id) = self.sync_id else {
            return Ok(());
        };
        if self.state.new_keys_needed.is_some() || self.previous.is_some() {
            return Ok(());
        }
        let judged = self.judge_left_ids(db)?;
        if judged
            .iter()
            .any(|(_, to)| matches!(to, LeftUnsent::Move(_)))
        {
            return self.handle(db, Event::IdNotOwned { sync_id }, now);
        }
        for (device_id, to) in judged {
            // Kept with the notice, so that the app is told once.
            self.state.left_ids.insert(device_id, 0);
            if to == LeftUnsent::Stay {
                self.handle(db, Event::LeftStays { sync_id, device_id }, now)?;
            }
            keep_state(db, &self.state)?;
        }
        Ok(())
    }

    /// The ids left to another copy whose writes move with the keys taken now, each with the last
    /// write that stays.
    pub(super) fn left_ids_that_move(&self, db: &Database) -> Result<Vec<(DeviceId, u64)>> {
        let judged = self.judge_left_ids(db)?.into_iter();
        Ok(judged
            .filter_map(|(id, to)| match to {
                LeftUnsent::Move(after) => Some((id, after)),
                _ => None,
            })
            .collect())
    }

    /// What becomes of the writes under each id left to another copy whose keys this device
    /// removed. Those of one id move with one change of keys: put together under one new id, those
    /// of several would count as having seen each other, and close open conflicts. The others are
    /// left out here, and judged again after it.
    fn judge_left_ids(&self, db: &Database) -> Result<Vec<(DeviceId, LeftUnsent)>> {
        let sync = self.sync_id.and_then(|id| self.machine.database(&id));
        let Some(sync) = sync else {
            return Ok(Vec::new());
        };
        let left = sync.left_to_decide(&self.state.left_ids, &self.state.own_removals);
        let mut judged = Vec::new();
        for left in left {
            let to = match db.judge_left(&left.device_id, &left.added)? {
                LeftUnsent::Move(_) if !left.may_move => LeftUnsent::Stay,
                to => to,
            };
            judged.push((left.device_id, to));
        }
        let mut moves = false;
        judged.retain(|(_, to)| {
            !matches!(to, LeftUnsent::Move(_)) || !std::mem::replace(&mut moves, true)
        });
        Ok(judged)
    }
}
