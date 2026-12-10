//! What committed transactions touched, and which live queries that can affect.
//!
//! A live query is run again only if the transactions touched its collection in a way that can
//! change its result. Running it again and comparing decides whether there is an update; this
//! check only skips runs that cannot give one, so it errs towards running.

use std::collections::{BTreeMap, BTreeSet};

use crate::schema::chain::{CollectionId, FieldId};

/// The records written to, by collection and key, and the fields each write changed.
#[derive(Debug, Default)]
pub(crate) struct Touched {
    /// Every live query may be affected: a schema move or a custom rule computed records again.
    everything: bool,
    records: BTreeMap<CollectionId, BTreeMap<String, Fields>>,
}

/// What changed in one record.
#[derive(Debug)]
enum Fields {
    /// Anything, its existence included: an insert, a delete, a received write.
    Whole,
    /// Only these fields' values, and so their conflicts.
    Some(BTreeSet<FieldId>),
}

impl Touched {
    /// Every live query may be affected.
    pub fn everything() -> Self {
        Self {
            everything: true,
            records: BTreeMap::new(),
        }
    }

    /// Whether nothing was touched.
    pub fn is_empty(&self) -> bool {
        !self.everything && self.records.is_empty()
    }

    /// A write that may have changed anything in the record.
    pub fn whole(&mut self, collection: CollectionId, key: &str) {
        self.records
            .entry(collection)
            .or_default()
            .insert(key.to_owned(), Fields::Whole);
    }

    /// A write that changed only `fields` of an existing record.
    pub fn fields(
        &mut self,
        collection: CollectionId,
        key: &str,
        fields: impl IntoIterator<Item = FieldId>,
    ) {
        let entry = self
            .records
            .entry(collection)
            .or_default()
            .entry(key.to_owned())
            .or_insert_with(|| Fields::Some(BTreeSet::new()));
        if let Fields::Some(set) = entry {
            set.extend(fields);
        }
    }

    /// Whether the result of a live query on `collection` can have changed.
    ///
    /// - `reads`: the fields the query reads (`where`, `sort`, `select`), or `None` if it reads
    ///   them all: a `find` with no `select`, or a query with `hasConflicts`.
    /// - `returned`: whether the result holds records, which carry their conflicts on every
    ///   field; then a write to a record in `previous` can change the result whatever it wrote.
    pub fn affects(
        &self,
        collection: CollectionId,
        reads: Option<&BTreeSet<FieldId>>,
        previous: &BTreeSet<String>,
    ) -> bool {
        if self.everything {
            return true;
        }
        let Some(records) = self.records.get(&collection) else {
            return false;
        };
        let Some(reads) = reads else {
            return true;
        };
        records.iter().any(|(key, fields)| match fields {
            Fields::Whole => true,
            Fields::Some(set) => previous.contains(key) || !set.is_disjoint(reads),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::Touched;

    #[test]
    fn decides_by_collection_fields_and_previous_keys() {
        let mut touched = Touched::default();
        assert!(touched.is_empty());
        touched.fields(1, "a", [5]);
        let reads = BTreeSet::from([6]);
        let none = BTreeSet::new();
        assert!(!touched.affects(2, None, &none));
        assert!(touched.affects(1, None, &none));
        assert!(!touched.affects(1, Some(&reads), &none));
        assert!(touched.affects(1, Some(&BTreeSet::from([5])), &none));
        assert!(touched.affects(1, Some(&reads), &BTreeSet::from(["a".to_owned()])));
        touched.whole(1, "b");
        assert!(touched.affects(1, Some(&reads), &none));
        assert!(Touched::everything().affects(9, Some(&reads), &none));
    }

    #[test]
    fn a_whole_write_stays_whole() {
        let mut touched = Touched::default();
        touched.whole(1, "a");
        touched.fields(1, "a", [5]);
        assert!(touched.affects(1, Some(&BTreeSet::from([6])), &BTreeSet::new()));
    }
}
