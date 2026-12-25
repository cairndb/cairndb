//! The SQLite layout of storage format 2 (`spec/storage.md` sections 3 to 8): the fixed tables,
//! and the names and columns of record tables and their indexes.

use std::fmt::Write as _;

use crate::schema::chain::{CollectionId, FieldId};
use crate::schema::{FieldDef, FieldType};

/// The storage format this core writes and the newest it reads. Older formats are upgraded on
/// opening ([`crate::storage::format`]).
pub const FORMAT: i64 = 2;

/// The fixed tables, created with a new database.
pub const CREATE_TABLES: &str = "
CREATE TABLE cairn_meta (
  name  TEXT PRIMARY KEY,
  value ANY
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_devices (
  dev  INTEGER PRIMARY KEY,
  id   BLOB NOT NULL UNIQUE,
  held INTEGER NOT NULL,
  refused INTEGER NOT NULL DEFAULT 0,
  local INTEGER NOT NULL DEFAULT 0,
  own  INTEGER NOT NULL DEFAULT 0,
  claimed INTEGER NOT NULL DEFAULT 0,
  pending INTEGER NOT NULL DEFAULT 0,
  capped INTEGER NOT NULL DEFAULT 0,
  brought INTEGER NOT NULL DEFAULT 0,
  dropped INTEGER NOT NULL DEFAULT 0,
  moved INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE cairn_schemas (
  version INTEGER PRIMARY KEY,
  schema  TEXT NOT NULL,
  hash    BLOB NOT NULL
) STRICT;

CREATE TABLE cairn_collections (
  collection INTEGER PRIMARY KEY,
  name       TEXT NOT NULL,
  added      INTEGER NOT NULL,
  removed    INTEGER
) STRICT;

CREATE TABLE cairn_fields (
  collection INTEGER NOT NULL,
  field      INTEGER NOT NULL,
  path       TEXT NOT NULL,
  type       TEXT NOT NULL,
  added      INTEGER NOT NULL,
  removed    INTEGER,
  PRIMARY KEY (collection, field)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_rules (
  rule INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE cairn_transactions (
  txn    INTEGER PRIMARY KEY,
  dev    INTEGER NOT NULL,
  first  INTEGER NOT NULL,
  last   INTEGER NOT NULL,
  saw    BLOB NOT NULL,
  schema INTEGER NOT NULL,
  hash   BLOB NOT NULL,
  digest BLOB NOT NULL,
  UNIQUE (dev, first)
) STRICT;

CREATE TABLE cairn_writes (
  dev        INTEGER NOT NULL,
  number     INTEGER NOT NULL,
  txn        INTEGER NOT NULL,
  wall       INTEGER NOT NULL,
  count      INTEGER NOT NULL,
  kind       INTEGER NOT NULL,
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  onDelete   INTEGER NOT NULL,
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE INDEX cairn_writes_record ON cairn_writes (collection, key);
CREATE INDEX cairn_writes_deletes ON cairn_writes (collection, key) WHERE kind = 3;

CREATE TABLE cairn_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  field  INTEGER NOT NULL,
  op     INTEGER NOT NULL,
  rule   INTEGER,
  value  BLOB NOT NULL,
  PRIMARY KEY (dev, number, field)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_quarantine (
  dev     INTEGER NOT NULL,
  first   INTEGER NOT NULL,
  reason  TEXT NOT NULL,
  version INTEGER NOT NULL,
  body    BLOB NOT NULL,
  PRIMARY KEY (dev, first)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_conflicts (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  field      INTEGER NOT NULL,
  role       INTEGER NOT NULL,
  dev        INTEGER,
  number     INTEGER,
  value      BLOB,
  CHECK ((role IN (1, 2) AND dev IS NOT NULL AND number IS NOT NULL AND value IS NULL)
      OR (role = 3 AND dev IS NULL AND number IS NULL AND value IS NOT NULL)
      OR (role = 4 AND dev IS NOT NULL AND number IS NOT NULL AND value IS NOT NULL))
) STRICT;

CREATE INDEX cairn_conflicts_record ON cairn_conflicts (collection, key, field);

CREATE TABLE cairn_delete_conflicts (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  dev        INTEGER NOT NULL,
  number     INTEGER NOT NULL,
  PRIMARY KEY (collection, key, dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_counters (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  field      INTEGER NOT NULL,
  dev        INTEGER NOT NULL,
  total      BLOB NOT NULL,
  PRIMARY KEY (collection, key, field, dev)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migrated (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  shape  INTEGER NOT NULL,
  kind   INTEGER NOT NULL,
  PRIMARY KEY (dev, number, shape)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migrated_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  shape  INTEGER NOT NULL,
  field  INTEGER NOT NULL,
  rule   INTEGER NOT NULL,
  value  BLOB NOT NULL,
  made   INTEGER NOT NULL,
  step   INTEGER NOT NULL,
  PRIMARY KEY (dev, number, shape, field)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migration_failures (
  dev     INTEGER NOT NULL,
  number  INTEGER NOT NULL,
  shape   INTEGER NOT NULL,
  version INTEGER NOT NULL,
  step    INTEGER NOT NULL,
  PRIMARY KEY (dev, number, shape, version, step)
) STRICT, WITHOUT ROWID;

INSERT INTO cairn_rules (rule, name) VALUES (1, 'keepBoth'), (2, 'lastWins');
";

/// Format 2 files made before the first release have an index of the writes by transaction. A
/// transaction's writes are found by their numbers instead ([`of_transaction`]), so it goes when
/// a database is opened (`spec/storage.md` section 4.6).
pub const DROP_WRITES_TXN_INDEX: &str = "DROP INDEX IF EXISTS cairn_writes_txn;";

/// `$before`, the writes of the transaction with local number `?1`, `$after`: a statement over
/// `cairn_writes` that finds them by its primary key, since a transaction's writes are the
/// numbers `first` to `last` of its device id (`spec/storage.md` section 5).
macro_rules! of_transaction {
    ($before:literal) => {
        crate::storage::of_transaction!($before, "")
    };
    ($before:literal, $after:literal) => {
        concat!(
            $before,
            " FROM cairn_writes
             WHERE dev = (SELECT dev FROM cairn_transactions WHERE txn = ?1)
               AND number BETWEEN (SELECT first FROM cairn_transactions WHERE txn = ?1)
                   AND (SELECT last FROM cairn_transactions WHERE txn = ?1)",
            $after
        )
    };
}
pub(crate) use of_transaction;

/// The index that finds a record's deletes as the app stores them (`spec/storage.md` section 5),
/// so a local edit can tell in one lookup that its record has none (section 9.1). Early format 2
/// files were made without it, so it is created, if missing, whenever a database is opened.
pub const CREATE_WRITES_DELETES_INDEX: &str = "CREATE INDEX IF NOT EXISTS cairn_writes_deletes ON cairn_writes (collection, key) WHERE kind = 3;";

/// The tables of what sync keeps across a restart (`spec/storage.md` section 15.1). Early
/// format 2 files were made without them, so they are created, if missing, whenever a database
/// is opened; they stay empty until sync stores something.
pub const CREATE_SYNC_TABLES: &str = "
CREATE TABLE IF NOT EXISTS cairn_device_list (
  hash   BLOB PRIMARY KEY,
  number INTEGER NOT NULL,
  kind   INTEGER NOT NULL,
  signer BLOB NOT NULL,
  entry  BLOB NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_grants (
  hash    BLOB PRIMARY KEY,
  grant   BLOB NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_batches (
  dev       INTEGER NOT NULL,
  number    INTEGER NOT NULL,
  first     INTEGER NOT NULL,
  last      INTEGER NOT NULL,
  previous  BLOB NOT NULL,
  hash      BLOB NOT NULL,
  quarantined INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_batch_proofs (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  batch  BLOB NOT NULL,
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_sent (
  dev      INTEGER NOT NULL,
  number   INTEGER NOT NULL,
  sealed   BLOB NOT NULL,
  transactions INTEGER NOT NULL,
  stored   INTEGER NOT NULL,
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_reports (
  fingerprint BLOB PRIMARY KEY,
  latest      BLOB NOT NULL,
  settled     BLOB
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_snapshots (
  id     BLOB PRIMARY KEY,
  header BLOB NOT NULL
) STRICT, WITHOUT ROWID;
";

/// The tables of attachments in the log, the records and the device store (`spec/storage.md`
/// section 15.2), in format 2 without a new number: files made before them gain them, empty,
/// whenever they are opened. A core without them never reads a write with attachment changes, since a format 2
/// core that writes them has not been released (section 4.6).
pub const CREATE_ATTACHMENT_TABLES: &str = "
CREATE TABLE IF NOT EXISTS cairn_attachment_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  id     TEXT NOT NULL,
  rule   INTEGER NOT NULL,
  value  BLOB NOT NULL,
  address BLOB,
  PRIMARY KEY (dev, number, id)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_attachments (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  id         TEXT NOT NULL,
  role       INTEGER NOT NULL,
  dev        INTEGER NOT NULL,
  number     INTEGER NOT NULL,
  address    BLOB,
  PRIMARY KEY (collection, key, id, role, dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_contents (
  content INTEGER PRIMARY KEY,
  address BLOB UNIQUE,
  length  INTEGER NOT NULL,
  stored  INTEGER NOT NULL,
  own     INTEGER NOT NULL,
  remote  INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS cairn_content_parts (
  content INTEGER NOT NULL,
  offset  INTEGER NOT NULL,
  bytes   BLOB NOT NULL,
  PRIMARY KEY (content, offset)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_unused (
  address BLOB PRIMARY KEY,
  asked   BLOB
) STRICT, WITHOUT ROWID;
";

/// The indexes of the addresses the attachment tables keep (`spec/storage.md` section 15.2),
/// made once the tables have their `address` columns.
pub const CREATE_ATTACHMENT_ADDRESS_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS cairn_attachment_changes_address
  ON cairn_attachment_changes (address) WHERE address IS NOT NULL;
CREATE INDEX IF NOT EXISTS cairn_attachments_address
  ON cairn_attachments (address) WHERE address IS NOT NULL;
";

/// Write kinds (`spec/storage.md` section 5.2).
pub mod kind {
    /// An insert.
    pub const INSERT: i64 = 1;
    /// An update, counter addition, or set addition or removal.
    pub const UPDATE: i64 = 2;
    /// A delete, or `resolveDelete(false)`.
    pub const DELETE: i64 = 3;
    /// A conflict resolution.
    pub const RESOLVE: i64 = 4;
    /// `resolveDelete(true)`.
    pub const KEEP: i64 = 5;
    /// An insert that a migration made a migration delete (`spec/storage.md` section 13).
    pub const MIGRATION_INSERT_DELETE: i64 = 6;
    /// Any other write that a migration made a migration delete.
    pub const MIGRATION_DELETE: i64 = 7;
    /// A migration keep.
    pub const MIGRATION_KEEP: i64 = 8;

    /// Whether a write of this kind is a delete: a user's or a migration's.
    pub fn is_delete(kind: i64) -> bool {
        matches!(kind, DELETE | MIGRATION_INSERT_DELETE | MIGRATION_DELETE)
    }

    /// Whether a write of this kind starts a new life of its record.
    pub fn is_insert(kind: i64) -> bool {
        matches!(kind, INSERT | MIGRATION_INSERT_DELETE)
    }
}

/// Change operations (`spec/storage.md` section 5.3).
pub mod op {
    /// Set the field's value.
    pub const SET: i64 = 1;
    /// Add to a counter.
    pub const ADD: i64 = 2;
    /// Add a value to a set.
    pub const SET_ADD: i64 = 3;
    /// Remove a value from a set.
    pub const SET_REMOVE: i64 = 4;
}

/// The record table of a collection: `cairn_c` and the collection id.
pub fn table(collection: CollectionId) -> String {
    format!("cairn_c{collection}")
}

/// The column of a field: `f` and the field id.
pub fn column(field: FieldId) -> String {
    format!("f{field}")
}

/// The column declaration of a field with a value (`spec/storage.md` section 6.2), or `None`
/// for the primary key and `object` fields.
pub fn column_declaration(field: FieldId, def: &FieldDef) -> Option<String> {
    if !def.has_value() {
        return None;
    }
    let column = column(field);
    Some(match def.ty {
        FieldType::Number => format!("{column} REAL"),
        FieldType::Integer | FieldType::Boolean | FieldType::Date => format!("{column} INTEGER"),
        FieldType::Bytes => format!("{column} BLOB"),
        FieldType::Counter => {
            format!("{column} BLOB NOT NULL DEFAULT x'80000000000000000000000000000000'")
        }
        FieldType::Array if def.is_set() => format!("{column} TEXT NOT NULL DEFAULT '[]'"),
        FieldType::String | FieldType::Array | FieldType::Text => format!("{column} TEXT"),
        FieldType::Object => return None,
    })
}

/// `CREATE TABLE` for a collection's record table with these fields.
pub fn create_record_table<'a>(
    collection: CollectionId,
    fields: impl IntoIterator<Item = (FieldId, &'a FieldDef)>,
) -> String {
    let mut sql = format!(
        "CREATE TABLE {} (\n  key TEXT PRIMARY KEY,\n  conflict INTEGER NOT NULL DEFAULT 0",
        table(collection)
    );
    for (id, def) in fields {
        if let Some(declaration) = column_declaration(id, def) {
            let _ = write!(sql, ",\n  {declaration}");
        }
    }
    sql.push_str("\n) STRICT, WITHOUT ROWID");
    sql
}

/// The name of a declared index: `cairn_c<collection>_i` and its field ids, each after `_`.
pub fn index_name(collection: CollectionId, fields: &[FieldId]) -> String {
    let mut name = format!("cairn_c{collection}_i");
    for id in fields {
        let _ = write!(name, "_{id}");
    }
    name
}

/// `CREATE INDEX` for a declared index: its columns in order, then `key`.
pub fn create_index(collection: CollectionId, fields: &[FieldId]) -> String {
    let mut columns: Vec<String> = fields.iter().map(|&f| column(f)).collect();
    columns.push("key".to_owned());
    format!(
        "CREATE INDEX {} ON {} ({})",
        index_name(collection, fields),
        table(collection),
        columns.join(", ")
    )
}
