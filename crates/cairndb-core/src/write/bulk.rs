//! Upserts and bulk writes (`spec/data-model.md` section 11).
//!
//! A bulk write makes one write per record, all in one transaction, and gives a result per
//! record. A record that fails a check (`exists`, `notFound`, `invalidValue`, `required`, …)
//! is left out and its error is its result; the others are stored together. A failure of the
//! storage itself fails the whole call, and nothing is stored.

use std::collections::BTreeMap;

use crate::database::Database;
use crate::encoding::typed::check_key;
use crate::error::{Error, ErrorKind, Result, err};
use crate::value::Value;
use crate::write::Transaction;

/// Whether an error is about one record, so a bulk write can leave the record out and go on.
fn about_the_record(error: &Error) -> bool {
    !matches!(
        error.kind(),
        ErrorKind::Storage | ErrorKind::StorageFull | ErrorKind::DatabaseLocked
    )
}

impl Transaction<'_> {
    /// Inserts `record`, or, if a live record has its key, changes the fields `record` gives,
    /// as [`Transaction::update`] does: fields it leaves out keep their values. Returns the
    /// key.
    ///
    /// # Errors
    ///
    /// - `invalidValue` if `record` has no key, or as [`Transaction::insert`] and
    ///   [`Transaction::update`]: an existing record cannot be given a counter or a set, which
    ///   change only by additions;
    /// - `required`, `counterOverflow` as an insert or update.
    pub fn upsert(&mut self, collection: &str, record: &BTreeMap<String, Value>) -> Result<String> {
        let result = self.upsert_unguarded(collection, record);
        self.guard(result)
    }

    /// Inserts each record, as [`Transaction::insert`]. Returns one result per record, in
    /// order: its key, or the error that left it out.
    ///
    /// # Errors
    ///
    /// `storage` or `storageFull` if the storage fails; the transaction is then rolled back.
    pub fn bulk_insert(
        &mut self,
        collection: &str,
        records: &[BTreeMap<String, Value>],
    ) -> Result<Vec<Result<String>>> {
        records
            .iter()
            .map(|record| self.each(|tx| tx.insert_unguarded(collection, record)))
            .collect()
    }

    /// Upserts each record, as [`Transaction::upsert`]. Returns one result per record.
    ///
    /// # Errors
    ///
    /// As [`Transaction::bulk_insert`].
    pub fn bulk_upsert(
        &mut self,
        collection: &str,
        records: &[BTreeMap<String, Value>],
    ) -> Result<Vec<Result<String>>> {
        records
            .iter()
            .map(|record| self.each(|tx| tx.upsert_unguarded(collection, record)))
            .collect()
    }

    /// Deletes the record of each key, as [`Transaction::delete`]. Returns one result per key.
    ///
    /// # Errors
    ///
    /// As [`Transaction::bulk_insert`].
    pub fn bulk_delete<K: AsRef<str>>(
        &mut self,
        collection: &str,
        keys: &[K],
    ) -> Result<Vec<Result<()>>> {
        keys.iter()
            .map(|key| self.each(|tx| tx.delete_unguarded(collection, key.as_ref())))
            .collect()
    }

    /// Runs one record's write: its own error is its result; a storage failure, or a failure
    /// after the write reached the log, fails the transaction.
    fn each<T>(&mut self, write: impl FnOnce(&mut Self) -> Result<T>) -> Result<Result<T>> {
        let before = self.write_count();
        match write(self) {
            Ok(value) => Ok(Ok(value)),
            Err(error) if about_the_record(&error) && self.write_count() == before => {
                Ok(Err(error))
            }
            Err(error) => self.guard(Err(error)),
        }
    }

    fn upsert_unguarded(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
    ) -> Result<String> {
        let view = self.db.view(collection)?;
        let primary_key = view.def.primary_key.clone();
        let key = match record.get(&primary_key) {
            Some(Value::String(key)) => key.clone(),
            None | Some(Value::Null) => {
                return err(
                    ErrorKind::InvalidValue,
                    format!("an upsert gives the record's key, `{primary_key}`"),
                );
            }
            Some(_) => return err(ErrorKind::InvalidValue, "the primary key must be a string"),
        };
        check_key(&key)?;
        if !self.exists(&view, &key)? {
            return self.insert_unguarded(collection, record);
        }
        let mut values = record.clone();
        values.remove(&primary_key);
        if !values.is_empty() {
            self.update_unguarded(collection, &key, &values)?;
        }
        Ok(key)
    }
}

impl Database {
    /// Upserts a record in its own transaction and returns its key.
    ///
    /// # Errors
    ///
    /// As [`Transaction::upsert`].
    pub fn upsert(&mut self, collection: &str, record: &BTreeMap<String, Value>) -> Result<String> {
        self.write(|tx| tx.upsert(collection, record))
    }

    /// Inserts records in one transaction, with a result per record (see
    /// [`Transaction::bulk_insert`]).
    ///
    /// # Errors
    ///
    /// `storage` or `storageFull` if the storage fails; then nothing is stored.
    pub fn bulk_insert(
        &mut self,
        collection: &str,
        records: &[BTreeMap<String, Value>],
    ) -> Result<Vec<Result<String>>> {
        self.write(|tx| tx.bulk_insert(collection, records))
    }

    /// Upserts records in one transaction, with a result per record.
    ///
    /// # Errors
    ///
    /// As [`Database::bulk_insert`].
    pub fn bulk_upsert(
        &mut self,
        collection: &str,
        records: &[BTreeMap<String, Value>],
    ) -> Result<Vec<Result<String>>> {
        self.write(|tx| tx.bulk_upsert(collection, records))
    }

    /// Deletes records in one transaction, with a result per key.
    ///
    /// # Errors
    ///
    /// As [`Database::bulk_insert`].
    pub fn bulk_delete<K: AsRef<str>>(
        &mut self,
        collection: &str,
        keys: &[K],
    ) -> Result<Vec<Result<()>>> {
        self.write(|tx| tx.bulk_delete(collection, keys))
    }
}
