//! How a database is laid out in SQLite (`spec/storage.md`).
//!
//! - [`layout`]: the tables of storage format 2, and the names and columns of record tables and
//!   their indexes. Its items are used through this module, as `storage::table`.
//! - [`format`]: upgrading a file in an older storage format on opening.
//! - [`derived`]: a record's derived rows, computed from the change log, and the check that the
//!   tables hold what the log gives.
//!
//! A property test checks the local edit shortcut against the full computation, and
//! `full_storage` tests every write path on a full storage.

pub(crate) mod derived;
pub(crate) mod format;
#[cfg(test)]
mod full_storage;
mod layout;
#[cfg(test)]
mod local_edit_properties;

pub(crate) use layout::{
    CREATE_ATTACHMENT_ADDRESS_INDEXES, CREATE_ATTACHMENT_TABLES, CREATE_SYNC_TABLES, CREATE_TABLES,
    CREATE_WRITES_DELETES_INDEX, DROP_WRITES_TXN_INDEX, FORMAT, column, column_declaration,
    create_index, create_record_table, index_name, kind, of_transaction, op, table,
};
