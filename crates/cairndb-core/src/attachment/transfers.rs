//! What sync's transfers of attachment content keep in memory while the database is open
//! (`spec/sync.md` section 7.10): the downloads that reads asked for, and the content a
//! download found missing from the remote store, and whether the store can be reached. Neither is kept in the file: a read after the
//! database opens again asks again.

use std::collections::{BTreeMap, BTreeSet};

/// The downloads reads asked for, and the content found missing.
#[derive(Debug, Default)]
pub(crate) struct Transfers {
    /// The streams to download, by address, with their lengths.
    pub wanted: BTreeMap<[u8; 32], u64>,
    /// The streams, by address and length, a download found the remote store does not hold,
    /// holds at another size, or holds wrong.
    pub missing: BTreeSet<([u8; 32], u64)>,
    /// Whether sync can download now: its host runs, has a session with the relay, and its
    /// last download did not fail to reach the relay. A read of content not held while it
    /// cannot fails with `offline`.
    pub reachable: bool,
}
