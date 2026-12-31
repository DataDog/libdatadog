// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::{collections::VecDeque, hash::Hash};

use crate::data::{Dependency, DependencyKey};

mod queuehashmap {
    use hashbrown::{DefaultHashBuilder, hash_table::HashTable};
    use std::{
        collections::VecDeque,
        hash::{BuildHasher, Hash},
    };

    #[derive(Debug)]
    pub struct QueueHashMap<K, V> {
        table: HashTable<usize>,
        hash_builder: DefaultHashBuilder,
        items: VecDeque<(K, V)>,
        popped: usize,
    }

    impl<K, V> QueueHashMap<K, V>
    where
        K: PartialEq + Eq + Hash,
    {
        pub fn iter(&self) -> impl Iterator<Item = &(K, V)> {
            self.items.iter()
        }

        pub fn iter_idx(&self) -> impl Iterator<Item = usize> {
            self.popped..(self.popped + self.items.len())
        }

        pub fn len(&self) -> usize {
            self.items.len()
        }

        pub fn is_empty(&self) -> bool {
            self.items.is_empty()
        }

        /// Clear the map, reusing existing allocations
        pub fn clear(&mut self) {
            self.table.clear();
            self.items.clear();
            self.popped = 0;
        }

        // Remove the oldest item in the queue and return it
        pub fn pop_front(&mut self) -> Option<(K, V)> {
            let (k, v) = self.items.pop_front()?;
            let hash = make_hash(&self.hash_builder, &k);
            if let Ok(entry) = self.table.find_entry(hash, |&other| other == self.popped) {
                entry.remove();
            }
            debug_assert!(self.items.len() == self.table.len());
            self.popped += 1;
            Some((k, v))
        }

        pub fn get(&self, k: &K) -> Option<&V> {
            let hash = make_hash(&self.hash_builder, k);
            let idx = self
                .table
                .find(hash, |other| &self.items[other - self.popped].0 == k)?;
            Some(&self.items[*idx - self.popped].1)
        }

        pub fn get_mut(&mut self, k: &K) -> Option<&mut V> {
            let hash = make_hash(&self.hash_builder, k);
            let idx = *self
                .table
                .find(hash, |other| &self.items[other - self.popped].0 == k)?;
            Some(&mut self.items[idx - self.popped].1)
        }

        /// Item at the absolute index `idx`, or `None` if it was popped or never inserted.
        pub fn get_idx(&self, idx: usize) -> Option<&(K, V)> {
            self.items.get(idx.checked_sub(self.popped)?)
        }

        pub fn get_mut_or_insert(&mut self, key: K, default: V) -> (&mut V, bool) {
            let hash = make_hash(&self.hash_builder, &key);
            if let Some(idx) = self
                .table
                .find(hash, |other| self.items[other - self.popped].0 == key)
            {
                return (&mut self.items[*idx - self.popped].1, false);
            }
            self.insert_nocheck(hash, key, default);

            #[allow(clippy::unwrap_used)]
            (&mut self.items.back_mut().unwrap().1, true)
        }

        // Insert a new item at the back if the queue if it doesn't yet exist.
        //
        // If the key already exists, replace the previous value
        pub fn insert(&mut self, key: K, value: V) -> (usize, bool) {
            let hash = make_hash(&self.hash_builder, &key);
            if let Some(idx) = self
                .table
                .find(hash, |other| self.items[other - self.popped].0 == key)
            {
                self.items[*idx - self.popped].1 = value;
                (*idx, false)
            } else {
                (self.insert_nocheck(hash, key, value), true)
            }
        }

        /// # Safety
        ///
        /// This function inserts a new item in the store unconditionally
        /// If the item already exists, it's drop implementation will not be called, and memory
        /// might leak
        ///
        /// The hash needs to be precomputed too
        fn insert_nocheck(&mut self, hash: u64, key: K, value: V) -> usize {
            let item_index = self.items.len() + self.popped;

            // Separate set and items since set is mutably borrowed, while items is immutable
            let Self {
                table,
                items,
                popped,
                hash_builder,
                ..
            } = self;
            table.insert_unique(hash, item_index, |i| {
                make_hash(hash_builder, &items[i - *popped].0)
            });
            self.items.push_back((key, value));
            item_index
        }
    }

    impl<K, V> Default for QueueHashMap<K, V> {
        fn default() -> Self {
            Self {
                table: HashTable::new(),
                hash_builder: DefaultHashBuilder::default(),
                items: VecDeque::new(),
                popped: 0,
            }
        }
    }

    fn make_hash<T: Hash>(h: &DefaultHashBuilder, i: &T) -> u64 {
        h.hash_one(i)
    }
}

pub use queuehashmap::QueueHashMap;

/// Stable key to use as hash for stored items.
pub trait Keyed<K> {
    fn key(&self) -> K;
}

impl<T: Clone> Keyed<T> for T {
    fn key(&self) -> T {
        self.clone()
    }
}

impl Keyed<DependencyKey> for Dependency {
    fn key(&self) -> DependencyKey {
        DependencyKey {
            name: self.name.clone(),
            version: self.version.clone(),
            hash: self.hash.clone(),
        }
    }
}

#[derive(Debug, Default)]
/// Stores telemetry data item, like dependencies and integrations
///
/// * Bounds the length of the collection it uses to prevent memory leaks
/// * Tries to keep a list of items that it has seen (within max number of items)
/// * Tries to keep a list of items that haven't been sent to datadog yet
/// * Deduplicates items, to make sure we don't send the item twice
pub struct Store<T, K = T> {
    // Indices into `items` of the entries not yet sent. Invariant: every index refers to an item
    // still stored in `items`, and appears at most once, so `unflushed.len() <= items.len()`.
    unflushed: VecDeque<usize>,
    items: QueueHashMap<K, T>,
    max_items: usize,
}

impl<T, K> Store<T, K>
where
    T: Keyed<K> + PartialEq,
    K: PartialEq + Eq + Hash + Clone,
{
    pub fn new(max_items: usize) -> Self {
        Self {
            unflushed: VecDeque::new(),
            items: QueueHashMap::default(),
            max_items,
        }
    }

    pub fn insert(&mut self, item: T) {
        let key = item.key();
        if let Some(existing) = self.items.get(&key) {
            if *existing == item {
                // Exact duplicate: already stored, and already sent or queued.
                return;
            }
            // The entry was refreshed rather than duplicated (e.g. SCA attaching CVE reachability
            // metadata to a dependency that was already reported). Re-queue it to actually deliver.
            let (idx, _) = self.items.insert(key, item);
            if !self.unflushed.contains(&idx) {
                self.unflushed.push_back(idx);
            }
            return;
        }
        if self.items.len() >= self.max_items {
            let oldest = self.items.iter_idx().next();
            if let Some(evicted) = oldest {
                self.items.pop_front();
                // The evicted item is gone, so it can't be sent anymore: drop it from the
                // pending queue too. It's the oldest stored index, so it's at the front unless
                // it was already flushed or re-queued by a refresh; only then is this a scan.
                if let Some(pos) = self.unflushed.iter().position(|&i| i == evicted) {
                    self.unflushed.remove(pos);
                }
            }
        }
        let (idx, _) = self.items.insert(key, item);
        // Unreachable while the invariant holds (pending entries are a subset of stored ones),
        // kept as a cheap guard on the bound.
        if self.unflushed.len() >= self.max_items {
            self.unflushed.pop_front();
        }
        self.unflushed.push_back(idx);
    }

    // Reinsert all already flushed items in the flush queue
    pub fn unflush_stored(&mut self) {
        self.unflushed.clear();
        for i in self.items.iter_idx() {
            self.unflushed.push_back(i);
        }
    }

    // Remove the first `count` items in the queue
    pub fn removed_flushed(&mut self, count: usize) {
        for _ in 0..count {
            self.unflushed.pop_front();
        }
    }

    pub fn flush_not_empty(&self) -> bool {
        !self.unflushed.is_empty()
    }

    pub fn unflushed(&self) -> impl Iterator<Item = &T> {
        self.unflushed
            .iter()
            .flat_map(|i| Some(&self.items.get_idx(*i)?.1))
    }

    pub fn len_unflushed(&self) -> usize {
        self.unflushed.len()
    }

    pub fn len_stored(&self) -> usize {
        self.items.len()
    }

    /// Discard pending unflushed items and clear stored dedupe history.
    pub fn clear(&mut self) {
        self.unflushed.clear();
        self.items.clear();
    }
}

impl<T, K> Extend<T> for Store<T, K>
where
    T: Keyed<K> + PartialEq,
    K: PartialEq + Eq + Hash + Clone,
{
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        for i in iter {
            self.insert(i)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn test_smoke_insert() {
        let mut store = Store::new(10);
        store.insert("hello");
        store.insert("world");
        store.insert("world");

        assert_eq!(store.unflushed.len(), 2);
        assert_eq!(store.items.len(), 2);
        assert_eq!(store.unflushed().collect::<Vec<_>>(), &[&"hello", &"world"]);

        store.removed_flushed(1);
        assert_eq!(store.items.len(), 2);
        assert_eq!(store.unflushed().collect::<Vec<_>>(), &[&"world"]);

        store.removed_flushed(1);
        assert_eq!(store.items.len(), 2);
        assert!(store.unflushed().next().is_none());

        store.insert("hello");
        assert!(store.unflushed().next().is_none());
    }

    /// A keyed item whose value can change while its key stays the same, mirroring a Dependency
    /// that gets SCA reachability metadata attached after it was first reported.
    #[derive(Debug, PartialEq, Clone)]
    struct Keyish(&'static str, u32);

    impl Keyed<&'static str> for Keyish {
        fn key(&self) -> &'static str {
            self.0
        }
    }

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn test_updated_item_is_requeued_for_flush() {
        let mut store: Store<Keyish, &'static str> = Store::new(10);
        store.insert(Keyish("requests", 0));
        store.removed_flushed(1);
        assert!(store.unflushed().next().is_none(), "initial send drains");

        // Same key, unchanged value: deduplicated, nothing to re-send.
        store.insert(Keyish("requests", 0));
        assert!(
            store.unflushed().next().is_none(),
            "identical re-insert must not re-queue"
        );

        // Same key, updated value: must be re-queued so the update is actually delivered.
        store.insert(Keyish("requests", 1));
        assert_eq!(
            store.items.len(),
            1,
            "update refreshes in place, no duplicate entry"
        );
        assert_eq!(
            store.unflushed().collect::<Vec<_>>(),
            &[&Keyish("requests", 1)]
        );

        // Updating again while still queued must not enqueue it twice.
        store.insert(Keyish("requests", 2));
        assert_eq!(
            store.unflushed().collect::<Vec<_>>(),
            &[&Keyish("requests", 2)]
        );
    }

    /// Simulates a successful flush the way the worker does it: send what is pending, then drop
    /// exactly that many entries from the pending queue.
    fn flush(store: &mut Store<Keyish, &'static str>) -> Vec<Keyish> {
        let sent: Vec<_> = store.unflushed().cloned().collect();
        store.removed_flushed(sent.len());
        sent
    }

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn refreshed_item_evicted_before_flush_leaves_no_stale_pending_entry() {
        let mut store: Store<Keyish, &'static str> = Store::new(2);
        store.insert(Keyish("a", 0));
        store.insert(Keyish("b", 0));
        assert_eq!(flush(&mut store), [Keyish("a", 0), Keyish("b", 0)]);

        // Refresh "a" so it is re-queued, then evict it with a new item before the next flush.
        store.insert(Keyish("a", 1));
        store.insert(Keyish("c", 0));
        assert_eq!(store.len_stored(), 2);

        let pending: Vec<_> = store.unflushed().cloned().collect();
        assert_eq!(
            pending.len(),
            store.len_unflushed(),
            "len_unflushed must match the items unflushed() yields"
        );
        assert_eq!(
            pending,
            [Keyish("c", 0)],
            "evicted item is no longer pending"
        );

        assert_eq!(flush(&mut store), [Keyish("c", 0)]);
        assert_eq!(
            store.len_unflushed(),
            0,
            "a flush cycle leaves nothing pending"
        );
        assert!(!store.flush_not_empty());
        assert!(
            flush(&mut store).is_empty(),
            "a delivered item must not be sent again"
        );
    }

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn pending_queue_never_exceeds_max_items_with_refreshes() {
        const MAX: usize = 2;
        const NAMES: [&str; 64] = [
            "n00", "n01", "n02", "n03", "n04", "n05", "n06", "n07", "n08", "n09", "n10", "n11",
            "n12", "n13", "n14", "n15", "n16", "n17", "n18", "n19", "n20", "n21", "n22", "n23",
            "n24", "n25", "n26", "n27", "n28", "n29", "n30", "n31", "n32", "n33", "n34", "n35",
            "n36", "n37", "n38", "n39", "n40", "n41", "n42", "n43", "n44", "n45", "n46", "n47",
            "n48", "n49", "n50", "n51", "n52", "n53", "n54", "n55", "n56", "n57", "n58", "n59",
            "n60", "n61", "n62", "n63",
        ];
        let mut store: Store<Keyish, &'static str> = Store::new(MAX);
        let check = |store: &Store<Keyish, &'static str>, step: &str| {
            assert!(
                store.len_unflushed() <= MAX,
                "{step}: {} pending entries exceed max_items {MAX}",
                store.len_unflushed()
            );
            assert!(store.len_stored() <= MAX, "{step}: store exceeds max_items");
        };

        store.insert(Keyish("a", 0));
        store.insert(Keyish("b", 0));
        flush(&mut store);
        // Refresh then evict "a", then refresh "b" (which was flushed and is not pending).
        store.insert(Keyish("a", 1));
        check(&store, "refresh a");
        store.insert(Keyish("c", 0));
        check(&store, "insert c");
        store.insert(Keyish("b", 1));
        check(&store, "refresh b");

        for (i, name) in NAMES.iter().enumerate() {
            store.insert(Keyish(name, 0));
            check(&store, &format!("insert {name}"));
            // Keep refreshing whatever is stored so the refresh path stays exercised.
            if i % 3 == 0 {
                store.insert(Keyish(name, 1));
                check(&store, &format!("refresh {name}"));
            }
        }

        let pending = flush(&mut store);
        assert!(pending.len() <= MAX);
        assert_eq!(
            store.len_unflushed(),
            0,
            "a flush cycle leaves nothing pending"
        );
    }

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn test_insert_spill() {
        let mut store = Store::new(5);
        for i in 2..15 {
            store.insert(i);
        }
        assert_eq!(store.unflushed.len(), 5);
        assert_eq!(store.items.len(), 5);

        assert_eq!(
            store.unflushed().collect::<Vec<_>>(),
            &[&10, &11, &12, &13, &14]
        )
    }

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn test_insert_spill_no_unflush() {
        let mut store = Store::new(5);
        for i in 2..7 {
            store.insert(i);
        }
        assert_eq!(store.unflushed.len(), 5);

        assert_eq!(store.unflushed().collect::<Vec<_>>(), &[&2, &3, &4, &5, &6]);
        store.removed_flushed(4);

        for i in 7..10 {
            store.insert(i);
        }

        assert_eq!(store.unflushed.len(), 4);
        assert_eq!(store.unflushed().collect::<Vec<_>>(), &[&6, &7, &8, &9]);
    }

    #[cfg_attr(miri, ignore = "pure store/flush logic; no unsafe in path")]
    #[test]
    fn test_unflush_stored() {
        let mut store = Store::new(5);
        for i in 2..7 {
            store.insert(i);
        }
        assert_eq!(store.unflushed.len(), 5);

        assert_eq!(store.unflushed().collect::<Vec<_>>(), &[&2, &3, &4, &5, &6]);
        store.unflush_stored();
        assert_eq!(store.unflushed().collect::<Vec<_>>(), &[&2, &3, &4, &5, &6]);
    }
}
