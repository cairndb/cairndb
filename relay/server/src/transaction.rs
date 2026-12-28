//! The relay's transactions of its store: each device's message, and what the relay does outside
//! one, such as a blob's part or a request about an account, is kept whole or not at all.

use cairndb_sync::protocol::ErrorCode;

use crate::access::Access;
use crate::relay::Relay;
use crate::store::{RelayStore, Writes};

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// Runs `work` in a transaction of the store, whose writes are kept if it returns true with
    /// its result.
    ///
    /// # Errors
    ///
    /// The store's error: nothing is kept, and `work` may not have run.
    pub(crate) fn transaction<T>(
        &mut self,
        writes: Writes,
        work: impl FnOnce(&mut Self) -> (T, bool),
    ) -> Result<T, ErrorCode> {
        let mut work = Some(work);
        let mut result = None;
        S::transaction(self, |relay| &mut relay.store, writes, &mut |relay| {
            let Some(work) = work.take() else {
                return false;
            };
            let (value, keep) = work(relay);
            result = Some(value);
            keep
        })
        .map_err(failed)?;
        result.ok_or(ErrorCode::Internal)
    }

    /// Runs `work` in a transaction of the store, whose writes are kept if it succeeds.
    pub(crate) fn atomically<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T, ErrorCode>,
    ) -> Result<T, ErrorCode> {
        self.transaction(Writes::Anything, |relay| {
            let result = work(relay);
            let keep = result.is_ok();
            (result, keep)
        })?
    }
}

/// A store error, answered `internal`.
pub(crate) fn failed<E: std::fmt::Debug>(_: E) -> ErrorCode {
    ErrorCode::Internal
}
