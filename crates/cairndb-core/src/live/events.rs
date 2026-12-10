//! What a live query delivers: its results, updates and errors, and the handle that ends it.

use super::changes::LiveChange;
use crate::error::Error;
use crate::value::Record;

/// A subscription to a live query, to end it with [`Database::unsubscribe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LiveQuery(pub(super) u64);

/// The whole result of a live query.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum LiveResult {
    /// The records of a `find`, in order, or of a `findOne` (none or one).
    Records(Vec<Record>),
    /// The number of a `count`.
    Count(u64),
}

/// A result delivered to a subscriber.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveUpdate {
    /// The whole result.
    pub result: LiveResult,
    /// For `find` and `findOne`, the changes since the previous result delivered: exactly the
    /// difference between the two (see [`LiveChange`]). For the first result every record is
    /// added. Empty for `count`.
    pub changes: Vec<LiveChange>,
}

/// What a subscriber receives.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum LiveEvent {
    /// A new result.
    Update(LiveUpdate),
    /// Running the live query again failed, and nothing more is delivered: the subscription
    /// has ended. It carries the error a fresh run gives: `invalidQuery` after a schema change
    /// that makes the query invalid, `noIndex` if `requireIndex` was turned on and no index is
    /// usable, or `storage`.
    Ended(Error),
}
