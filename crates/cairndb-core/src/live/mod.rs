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

mod changes;
mod touched;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::mpsc::{Receiver, Sender, channel};

pub use changes::LiveChange;
pub(crate) use touched::Touched;

use crate::chain::{CollectionId, FieldId};
use crate::database::Database;
use crate::error::{Error, Result};
use crate::query::{Query, Read, ReadOutput};
use crate::value::Record;

/// A subscription to a live query, to end it with [`Database::unsubscribe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LiveQuery(u64);

/// The whole result of a live query.
#[derive(Clone, Debug, PartialEq)]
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
pub enum LiveEvent {
    /// A new result.
    Update(LiveUpdate),
    /// Running the live query again failed, and nothing more is delivered: the subscription
    /// has ended. It carries the error a fresh run gives: `invalidQuery` after a schema change
    /// that makes the query invalid, `noIndex` if `requireIndex` was turned on and no index is
    /// usable, or `storage`.
    Ended(Error),
}

/// Where a subscription's events go.
enum Sink {
    Callback(Box<dyn FnMut(LiveEvent) + Send>),
    Channel(Sender<LiveEvent>),
}

impl Sink {
    /// Delivers `event`; returns whether the subscriber still listens.
    fn send(&mut self, event: LiveEvent) -> bool {
        match self {
            // A callback that panics ends its own subscription only; the others go on, and the
            // transaction, already committed, still succeeds.
            Self::Callback(callback) => {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event))).is_ok()
            }
            Self::Channel(sender) => sender.send(event).is_ok(),
        }
    }
}

/// One live query and the last result delivered for it.
struct Subscription {
    collection: String,
    query: Query,
    read: Read,
    collection_id: CollectionId,
    /// The fields the query reads, or `None` for all of them.
    reads: Option<BTreeSet<FieldId>>,
    last: LiveResult,
    /// The keys of the records in `last`.
    last_keys: BTreeSet<String>,
    sink: Sink,
}

/// The live queries of a database.
#[derive(Default)]
pub(crate) struct Live {
    next: u64,
    subscriptions: BTreeMap<LiveQuery, Subscription>,
    /// What received transactions touched, until [`Database::apply`] tells the live queries.
    pub(crate) pending: Touched,
}

impl fmt::Debug for Live {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Live")
            .field("subscriptions", &self.subscriptions.len())
            .finish_non_exhaustive()
    }
}

fn result_of(output: ReadOutput) -> LiveResult {
    match output {
        ReadOutput::Records(records) => LiveResult::Records(records),
        ReadOutput::Count(n) => LiveResult::Count(n),
    }
}

fn keys_of(result: &LiveResult) -> BTreeSet<String> {
    match result {
        LiveResult::Records(records) => records.iter().map(|r| r.key.clone()).collect(),
        LiveResult::Count(_) => BTreeSet::new(),
    }
}

/// The changes from `old` to `new`: none for counts.
fn changes_of(old: &LiveResult, new: &LiveResult) -> Vec<LiveChange> {
    match (old, new) {
        (LiveResult::Records(old), LiveResult::Records(new)) => changes::between(old, new),
        _ => Vec::new(),
    }
}

impl Database {
    /// Subscribes to a live `read` of `collection`. `callback` receives the first result before
    /// this returns, then a new result after each committed transaction that changes it, until
    /// [`Database::unsubscribe`] or an [`LiveEvent::Ended`].
    ///
    /// The callback runs on the thread that commits, after the commit; it cannot use the
    /// database. Keep it short, or pass the result on. A callback that panics ends its
    /// subscription.
    ///
    /// # Errors
    ///
    /// The errors of running the query once ([`Database::find`], [`Database::count`]): an
    /// invalid query is refused here, and no callback is made.
    pub fn subscribe<F>(
        &mut self,
        collection: &str,
        query: &Query,
        read: Read,
        callback: F,
    ) -> Result<LiveQuery>
    where
        F: FnMut(LiveEvent) + Send + 'static,
    {
        self.subscribe_to(collection, query, read, Sink::Callback(Box::new(callback)))
    }

    /// As [`Database::subscribe`], with the events sent to a channel. The first result is in
    /// the channel when this returns. Dropping the receiver ends the subscription at the next
    /// update.
    ///
    /// # Errors
    ///
    /// As [`Database::subscribe`].
    pub fn subscribe_channel(
        &mut self,
        collection: &str,
        query: &Query,
        read: Read,
    ) -> Result<(LiveQuery, Receiver<LiveEvent>)> {
        let (sender, receiver) = channel();
        let live = self.subscribe_to(collection, query, read, Sink::Channel(sender))?;
        Ok((live, receiver))
    }

    /// Ends a subscription. Returns whether it was still running.
    pub fn unsubscribe(&mut self, live: LiveQuery) -> bool {
        self.live.subscriptions.remove(&live).is_some()
    }

    fn subscribe_to(
        &mut self,
        collection: &str,
        query: &Query,
        read: Read,
        mut sink: Sink,
    ) -> Result<LiveQuery> {
        let first = result_of(self.run_read(collection, query, read, true)?);
        let (collection_id, reads) = self.reads(collection, query, read)?;
        let changes = changes_of(&LiveResult::Records(Vec::new()), &first);
        let id = LiveQuery(self.live.next);
        self.live.next += 1;
        if !sink.send(LiveEvent::Update(LiveUpdate {
            result: first.clone(),
            changes,
        })) {
            return Ok(id);
        }
        self.live.subscriptions.insert(
            id,
            Subscription {
                collection: collection.to_owned(),
                query: query.clone(),
                read,
                collection_id,
                reads,
                last_keys: keys_of(&first),
                last: first,
                sink,
            },
        );
        Ok(id)
    }

    /// The collection's id and the fields a query reads: `None` when its result depends on
    /// every field (a `find` or `findOne` with no `select` returns them all; `hasConflicts`
    /// depends on the conflicts of every field). A path counts with the fields inside it and
    /// the objects around it.
    fn reads(
        &self,
        collection: &str,
        query: &Query,
        read: Read,
    ) -> Result<(CollectionId, Option<BTreeSet<FieldId>>)> {
        let view = self.view(collection)?;
        if query.has_conflicts.is_some() || (read != Read::Count && query.select.is_none()) {
            return Ok((view.id, None));
        }
        let paths = query.paths();
        let related = |field: &str, path: &str| {
            field == path
                || field
                    .strip_prefix(path)
                    .is_some_and(|rest| rest.starts_with('.'))
                || path
                    .strip_prefix(field)
                    .is_some_and(|rest| rest.starts_with('.'))
        };
        let reads = view
            .ids
            .iter()
            .filter(|(field, _)| paths.iter().any(|path| related(field, path)))
            .map(|(_, &id)| id)
            .collect();
        Ok((view.id, Some(reads)))
    }

    /// Tells the live queries what committed transactions touched: each one that can be
    /// affected runs again, and its subscriber gets the new result if it changed.
    pub(crate) fn notify_live(&mut self, touched: &Touched) {
        if touched.is_empty() || self.live.subscriptions.is_empty() {
            return;
        }
        let mut subscriptions = std::mem::take(&mut self.live.subscriptions);
        subscriptions.retain(|_, subscription| self.refresh_live(subscription, touched));
        self.live.subscriptions = subscriptions;
    }

    /// Runs one live query again if `touched` can affect it, and delivers a changed result.
    /// Returns whether the subscription goes on.
    fn refresh_live(&self, sub: &mut Subscription, touched: &Touched) -> bool {
        if !touched.affects(sub.collection_id, sub.reads.as_ref(), &sub.last_keys) {
            return true;
        }
        let rerun = self
            .run_read(&sub.collection, &sub.query, sub.read, false)
            .and_then(|output| {
                // A schema move can change the collection's ids and fields.
                let (id, reads) = self.reads(&sub.collection, &sub.query, sub.read)?;
                Ok((result_of(output), id, reads))
            });
        let (result, id, reads) = match rerun {
            Ok(rerun) => rerun,
            Err(error) => {
                sub.sink.send(LiveEvent::Ended(error));
                return false;
            }
        };
        sub.collection_id = id;
        sub.reads = reads;
        if result == sub.last {
            return true;
        }
        let changes = changes_of(&sub.last, &result);
        sub.last_keys = keys_of(&result);
        sub.last = result.clone();
        sub.sink
            .send(LiveEvent::Update(LiveUpdate { result, changes }))
    }
}
