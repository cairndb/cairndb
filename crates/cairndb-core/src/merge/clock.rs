//! Clock readings (`spec/merge-rules.md` section 3.2): the next reading of this device's own
//! clock, following a received reading, and the checks a received reading must pass.
//!
//! A reading is a *wall*, milliseconds since 1970, and a count. A device takes its wall from
//! the platform's time, capped at [`WALL_CEILING`]. A received reading above the ceiling is
//! taken only if it is at most one past the largest wall the transaction follows, which every
//! device holding the transaction knows, so every device decides the same.

use std::cmp::Ordering;
use std::collections::HashMap;

use rusqlite::{Connection, params};

use crate::error::{Error, ErrorKind, Result, err};
use crate::platform::DeviceId;

/// Clock counts stay below this; received readings at or above it are refused.
pub(crate) const MAX_CLOCK_COUNT: i64 = 1 << 32;
/// The largest *wall* a device takes from its own clock, and the largest a received reading may
/// have unless it follows readings this device holds. It is far beyond any real time, and far
/// below the largest wall, so that a device can always follow any reading it accepted.
pub(crate) const WALL_CEILING: i64 = 1 << 62;

/// The next reading of this device's clock after `clock`, at the platform's time `now`. The
/// time counts up to [`WALL_CEILING`]. When the count is used up, the reading moves on a
/// millisecond.
///
/// # Errors
///
/// `storage` when the reading cannot move on: its *wall* is the largest there is. A device
/// that keeps to the ceiling on receipt never gets there.
pub(crate) fn tick(clock: (i64, i64), now: i64) -> Result<(i64, i64)> {
    let now = now.min(WALL_CEILING);
    if now > clock.0 {
        Ok((now, 0))
    } else if clock.1 + 1 < MAX_CLOCK_COUNT {
        Ok((clock.0, clock.1 + 1))
    } else {
        match clock.0.checked_add(1) {
            Some(wall) => Ok((wall, 0)),
            None => err(
                ErrorKind::Storage,
                "the clock cannot move past its last reading (a received reading took it \
                 to the end of its range)",
            ),
        }
    }
}

/// This device's clock after taking in a received reading: the larger of the two.
pub(crate) fn follow(clock: (i64, i64), (wall, count): (i64, i64)) -> (i64, i64) {
    match wall.cmp(&clock.0) {
        Ordering::Greater => (wall, count),
        Ordering::Equal => (wall, clock.1.max(count)),
        Ordering::Less => clock,
    }
}

/// Checks a received reading. `earlier` is the largest wall of the transaction's earlier
/// writes; `causal` gives the largest wall the transaction follows, and is called only for a
/// reading beyond the ceiling, which an honest device's writes never are.
///
/// # Errors
///
/// `invalidValue` if the reading is out of range, or beyond the ceiling and more than one past
/// the readings it follows.
pub(crate) fn check_received(
    (wall, count): (i64, i64),
    earlier: i64,
    causal: impl FnOnce() -> Result<i64>,
) -> Result<()> {
    // A reading is milliseconds since 1970 and a count below 2^32, so a received reading
    // cannot push this device's clock out of range.
    if wall < 0 || !(0..MAX_CLOCK_COUNT).contains(&count) {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            "a clock reading out of range",
        ));
    }
    if wall > WALL_CEILING && wall > causal()?.max(earlier).saturating_add(1) {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            "a clock reading beyond the ceiling more than one past the readings it follows",
        ));
    }
    Ok(())
}

/// The walls at or above the clock ceiling of the writes this device holds, by device, as
/// the running largest up to each write number: read once per device in an `apply` call,
/// and only for a reading beyond the ceiling, so that its check costs a lookup, not a scan
/// of the log, per entry.
///
/// Walls below the ceiling are left out: a reading beyond the ceiling is refused unless what
/// it follows is at least the ceiling, so below it the largest wall decides nothing. So the
/// cache holds only the few writes a clock at its end made, not a device's whole log.
#[derive(Default)]
pub(crate) struct WallCache(HashMap<DeviceId, Vec<(i64, i64)>>);

impl WallCache {
    /// The largest wall of the writes a received transaction follows: those its `saw` names,
    /// and its sender's writes before `first`. A transaction is taken in only once all of them
    /// are held (`spec/storage.md` section 5.5), so every device computes the same.
    pub fn causal_wall(
        &mut self,
        conn: &Connection,
        sender: DeviceId,
        first: i64,
        saw: &[(DeviceId, i64)],
    ) -> Result<i64> {
        let mut wall = self.largest(conn, sender, first - 1)?;
        for (device, number) in saw {
            wall = wall.max(self.largest(conn, *device, *number)?);
        }
        Ok(wall)
    }

    /// The largest wall at or above the ceiling of `device`'s writes numbered up to `up_to`,
    /// or 0 if there is none.
    fn largest(&mut self, conn: &Connection, device: DeviceId, up_to: i64) -> Result<i64> {
        let running = match self.0.entry(device) {
            std::collections::hash_map::Entry::Occupied(found) => found.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let mut statement = conn.prepare_cached(
                    "SELECT w.number, w.wall FROM cairn_writes w
                     JOIN cairn_devices d ON d.dev = w.dev
                     WHERE d.id = ?1 AND w.wall >= ?2 ORDER BY w.number",
                )?;
                let mut running = Vec::new();
                let mut largest = 0;
                let rows = statement.query_map(params![device.to_vec(), WALL_CEILING], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
                for row in rows {
                    let (number, wall): (i64, i64) = row?;
                    largest = largest.max(wall);
                    running.push((number, largest));
                }
                slot.insert(running)
            }
        };
        let at = running.partition_point(|(number, _)| *number <= up_to);
        Ok(if at == 0 { 0 } else { running[at - 1].1 })
    }

    /// Adds the walls of a transaction just taken in, in write order from `first`, for a
    /// device already read.
    pub fn taken_in(&mut self, sender: DeviceId, first: i64, walls: impl Iterator<Item = i64>) {
        if let Some(running) = self.0.get_mut(&sender) {
            let mut largest = running.last().map_or(0, |(_, wall)| *wall);
            for (number, wall) in (first..).zip(walls) {
                if wall >= WALL_CEILING {
                    largest = largest.max(wall);
                    running.push((number, largest));
                }
            }
        }
    }
}
