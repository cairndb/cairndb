//! Live queries (`spec/query.md` section 11): a `find`, `findOne` or `count` that keeps its
//! result up to date.
//!
//! The app subscribes with a callback ([`Database::subscribe`]) or a channel
//! ([`Database::subscribe_channel`]) and gets the first result at once. After each committed
//! transaction, local ([`Database::write`]) or received ([`Database::apply`]), the database
//! runs again every live query the transaction can affect, and delivers the new result if it
//! differs from the one delivered before. So updates come in commit order, never repeat the
//! previous result, and the last one always equals a fresh run of the query.
//!
//! Which queries a transaction can affect is decided by the collection, the records and the
//! fields it wrote ([`touched`]). One call of [`Database::apply`] gives at most one update per
//! live query, however many entries it takes in.
//!
//! - [`events`]: what a live query delivers.
//! - [`subscribe`]: subscribing, and running live queries again.
//! - [`touched`]: what committed transactions touched, and the live queries it can affect.
//! - [`changes`]: the changes between two results.

mod changes;
mod events;
mod subscribe;
mod touched;

pub use changes::LiveChange;
pub use events::{LiveEvent, LiveQuery, LiveResult, LiveUpdate};
pub(crate) use subscribe::Live;
pub(crate) use touched::Touched;
