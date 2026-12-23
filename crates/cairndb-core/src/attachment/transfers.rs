//! What sync's transfers of attachment content keep in memory while the database is open
//! (`spec/sync.md` section 7.10): the downloads that reads asked for, and the content a
//! download found missing from the remote store, and whether the store can be reached. Neither is kept in the file: a read after the
//! database opens again asks again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Weak;

/// The downloads reads asked for, and the content found missing.
#[derive(Debug, Default)]
pub(crate) struct Transfers {
    /// The streams to download, by address and length: two attachments may name one address
    /// with two lengths.
    pub wanted: BTreeSet<([u8; 32], u64)>,
    /// The downloads asked for and not over: what a read that waits need not ask for again.
    pub asked: BTreeSet<([u8; 32], u64)>,
    /// The downloads asked for that this device could not store, with the error, until the
    /// stream is asked for again.
    pub failed: BTreeMap<([u8; 32], u64), crate::Error>,
    /// The streams, by address and length, a download found the remote store does not hold,
    /// holds at another size, or holds wrong.
    pub missing: BTreeSet<([u8; 32], u64)>,
    /// While sync can download, the host that can: it runs, has a session with the relay, and
    /// its last download did not fail to reach the relay. A host dropped without saying so
    /// can download no more. A read of content not held while none can fails with `offline`.
    pub reachable: Option<Weak<()>>,
    /// The addresses of attachments a read found tampered since the database opened, each
    /// once, not yet taken by sync to tell the app.
    pub tampered: Vec<[u8; 32]>,
    /// The content this device holds whole whose bytes are not what its address says
    /// ([`Database::content_check`](crate::Database)), and the row its good bytes are downloaded
    /// into, once that began: the bytes held stay until those are whole.
    pub damaged: BTreeMap<[u8; 32], Option<i64>>,
    /// Whether a write named content the device does not hold since sync last asked.
    pub named: bool,
}
