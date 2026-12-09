//! Local-only collections (`spec/data-model.md` section 3.1, `spec/storage.md` section 4.7).
//!
//! Their writes go into the change log like any other, so history, conflicts and live queries
//! work the same, but under a second device id of their own: the database's **local id**. Its
//! transactions are never sent ([`crate::Database::entries_since`] leaves them out), it is never
//! in a version vector or a `saw`, and its write numbers are never recorded outside the file,
//! because no other device can ever hold them.

use rusqlite::{Connection, params};

use crate::error::{Error, ErrorKind, Result};
use crate::platform::{DeviceId, Platform};

/// The local id's row in `cairn_devices`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalDevice {
    /// Its `dev` number.
    pub dev: i64,
    /// The id itself.
    pub id: DeviceId,
    /// Its highest write number.
    pub held: u64,
}

impl LocalDevice {
    /// Reads the local id's row.
    pub fn load(conn: &Connection) -> Result<Self> {
        let (dev, id, held): (i64, Vec<u8>, i64) = conn.query_row(
            "SELECT dev, id, held FROM cairn_devices WHERE local = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let held = u64::try_from(held)
            .map_err(|_| Error::new(ErrorKind::Storage, "a negative write number"))?;
        let id = DeviceId::try_from(id.as_slice())
            .map_err(|_| Error::new(ErrorKind::Storage, "a device id that is not 16 bytes"))?;
        Ok(Self { dev, id, held })
    }
}

/// Adds the local id's row, with 16 new random bytes, inside the caller's SQLite transaction.
pub(crate) fn add_local_device(conn: &Connection, platform: &dyn Platform) -> Result<()> {
    let mut id: DeviceId = [0; 16];
    platform.fill_random(&mut id)?;
    conn.execute(
        "INSERT INTO cairn_devices (id, held, local) VALUES (?1, 0, 1)",
        params![id.to_vec()],
    )?;
    Ok(())
}
