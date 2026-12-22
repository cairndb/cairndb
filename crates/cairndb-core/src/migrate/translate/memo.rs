//! What the translation of one record's writes remembers, up to a bound ([`Bounded`]).

use std::collections::HashMap;
use std::hash::Hash;

/// Results by what they depend on, up to a bound of bytes.
///
/// Each merge asks again for the state before a write, for every group of versions one step
/// gave, and for the base of every round of a conflict. Working each out again from the log
/// would take the square of a long log. A result is small, so very many fit.
///
/// The entries are in two halves: when the newer one is full, the older one is dropped. One used
/// again moves to the newer half.
pub(super) struct Bounded<K, V> {
    newer: HashMap<K, (V, usize)>,
    older: HashMap<K, (V, usize)>,
    /// The size of `newer`.
    bytes: usize,
}

impl<K, V> Default for Bounded<K, V> {
    fn default() -> Self {
        Self {
            newer: HashMap::new(),
            older: HashMap::new(),
            bytes: 0,
        }
    }
}

impl<K: Eq + Hash, V: Clone> Bounded<K, V> {
    /// The most bytes one half keeps, unless a single entry is larger.
    const HALF: usize = 4 << 20;

    pub fn get(&mut self, key: &K) -> Option<V> {
        if let Some((value, _)) = self.newer.get(key) {
            return Some(value.clone());
        }
        let (key, (value, bytes)) = self.older.remove_entry(key)?;
        self.keep(key, value.clone(), bytes);
        Some(value)
    }

    /// Keeps `value`; `bytes` is about what it and the key hold outside their own size.
    pub fn keep(&mut self, key: K, value: V, bytes: usize) {
        let size = size_of::<(K, V)>() + bytes;
        if self.bytes + size > Self::HALF {
            self.older = std::mem::take(&mut self.newer);
            self.bytes = 0;
        }
        self.bytes += size;
        self.newer.insert(key, (value, bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::Bounded;

    #[test]
    fn results_stay_within_their_bound() {
        type Results = Bounded<i64, Vec<u8>>;
        let mut results = Results::default();
        let value = vec![0; 1 << 20];
        for n in 0..100 {
            results.keep(n, value.clone(), value.len());
            assert!(results.get(&0).is_some(), "one in use stays");
            let kept = results.newer.len() + results.older.len();
            assert!(kept * value.len() <= 2 * Results::HALF, "{kept} values");
        }
        assert!(results.get(&1).is_none());
        assert!(results.get(&99).is_some());
    }
}
