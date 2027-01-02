//! Fixed-capacity least-recently-used cache shared by in-memory caches.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

struct Entry<V> {
    value: V,
    used_at: u64,
}

/// Fixed-capacity map that evicts the least recently used entry when full.
pub(crate) struct LruCache<K, V> {
    entries: HashMap<K, Entry<V>>,
    capacity: usize,
    clock: u64,
}

impl<K, V> LruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            clock: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the value and marks it as the most recently used.
    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.get_mut(key).map(|value| &*value)
    }

    /// Mutable counterpart of [`Self::get`].
    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let used_at = self.next_used_at();
        let entry = self.entries.get_mut(key)?;
        entry.used_at = used_at;
        Some(&mut entry.value)
    }

    /// Inserts or replaces `key` and returns the entry evicted for capacity.
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        let used_at = self.next_used_at();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.value = value;
            entry.used_at = used_at;
            return None;
        }
        let evicted = if self.entries.len() >= self.capacity {
            self.evict_least_recently_used()
        } else {
            None
        };
        self.entries.insert(key, Entry { value, used_at });
        evicted
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.remove(key).map(|entry| entry.value)
    }

    pub(crate) fn evict_least_recently_used(&mut self) -> Option<(K, V)> {
        let key = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used_at)
            .map(|(key, _)| key.clone())?;
        let entry = self.entries.remove(&key)?;
        Some((key, entry.value))
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(key, entry)| (key, &entry.value))
    }

    fn next_used_at(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}
