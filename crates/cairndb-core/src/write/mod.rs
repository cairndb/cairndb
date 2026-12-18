//! Writes by the app (`spec/storage.md` section 9.1): checking each write, numbering it, adding
//! it to the change log, and computing the records it touched again, all in one SQLite
//! transaction.
//!
//! Each write goes into the log as soon as it is checked, and the record it touched is computed
//! again from the log ([`crate::storage::derived`]), or for a plain edit updated in place with
//! the same result ([`crate::storage::derived::local_edit`]). So the derived tables always equal
//! what the log gives, and each later write of the transaction is checked against the state the
//! earlier ones left.
//!
//! - [`transaction`]: running a transaction, and committing it.
//! - [`ops`]: the writes a transaction makes, and the one-write shortcuts.
//! - [`append`]: adding a checked write to the change log.
//! - [`flatten`]: a record's nested objects as field paths.
//! - [`keys`]: new record keys, the app's or `UUIDv7`s.
//! - [`bulk`]: upserts and bulk writes.
//! - [`replace`]: an import's replacing of an existing record.

mod append;
mod bulk;
mod flatten;
mod keys;
mod ops;
mod replace;
mod transaction;

pub(crate) use append::{AttachmentChange, Change};
pub use keys::KeyGenerator;
pub(crate) use keys::uuid_v7;
pub use transaction::Transaction;
