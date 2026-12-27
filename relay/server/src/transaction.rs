//! What the relay does outside a device's message, such as a blob's part or a request about an
//! account, in one transaction of the store.

use cairndb_sync::protocol::ErrorCode;

use crate::access::Access;
use crate::relay::Relay;
use crate::store::RelayStore;

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// Runs `f` in a transaction of the store.
    pub(crate) fn atomically<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, ErrorCode>,
    ) -> Result<T, ErrorCode> {
        self.store.begin().map_err(failed)?;
        let result = f(self);
        let result = match result {
            Ok(value) => self.store.commit().map(|()| value).map_err(failed),
            Err(code) => Err(code),
        };
        if result.is_err() {
            self.store.rollback();
        }
        result
    }
}

/// A store error, answered `internal`.
pub(crate) fn failed<E: std::fmt::Debug>(_: E) -> ErrorCode {
    ErrorCode::Internal
}
