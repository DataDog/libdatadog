// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! This module defines a associative map datastructure for spans data (meta, metrics, etc.) backed
//! by a vector. Spans are mostly allocated and constructed, and more rarely read or mutated.
//! [VecMap] is thus optimized for insertion (which is just `Vec::push`), without any hashing
//! involved. Fetching and removing a value is, on the other hand, linear time in the size of the
//! map. However, since meta and metrics are expected to be typically small (20ish elements or
//! less), linear scan is usually still competitive with hashmap's `get`.

use crate::stack_alloc::StackBump;
use hashbrown::{HashMap, hash_map};
use libdd_trace_model::{AttributeValue, TraceText, ValueMap, ValueMapMut, ValueTypes};
use serde::ser::{Serialize, Serializer};
use std::borrow::Borrow;
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};

use allocator_api2::vec::Vec as AllocVec;

/// A Vec-backed map that provides HashMap-like lookup by key.
///
/// # Duplicates
///
/// Duplicates are tolerated: [VecMap::insert] always appends, and [VecMap::get]/[VecMap::get_mut]
/// return the *last* matching entry so that later writes shadow earlier ones. This optimizes for
/// fast insertion and construction (that might happen on the client's application hot path),
/// avoiding a linear scan on each insert, or a potential full re-hashing with a hashmap.
/// Additionally, while overriding a metric or a meta definitively happens, it's assumed to be rare
/// enough so such that the size penalty of duplication is expected to be reasonable.
///
/// **Important**: note that only [VecMap::get] and [VecMap::get_mut] are duplicate-aware, so to
/// speak. [VecMap::len], [VecMap::iter], and others just delegates to the underlying `Vec`, and
/// won't deduplicate.
///
/// Explicit deduplication is currently being done on-demand by [VecMap::dedup]. An internal flag is
/// used to avoid undue deduplication (see [VecMap::dedup]). `VecMap` is automatically deduped
/// before serialization.
///
/// In the future, we could trigger deduplication on other events, for example at insertion if the
/// size is bigger than a threshold (and we haven't deduped for `x` operations).
///
/// # Hasher
///
/// The `S` type parameter selects the [`BuildHasher`] used by the internal deduplication tables
/// ([VecMap::dedup], [VecMap::as_deduped_map], and the `PartialEq` implementation). It defaults to
/// `hashbrown`'s `DefaultHashBuilder`. Use a deterministic hasher when
/// reproducible timing matters, typically in benchmarks.
///
/// Like [std::collections::HashMap], [VecMap::new] and [VecMap::with_capacity] are only available
/// for the default hasher. Build a custom-hasher map with `Default::default()` or a type
/// annotation.
///
/// The tables used by the `PartialEq` implementation always use the default builder, since equality
/// semantics don't depend on the hasher.
///
/// # Ordering
///
/// As this is a map, iteration order is not defined nor guaranteed. In practice, iteration follows
/// insertion order, but [Self::dedup] will reverse the underlying vector.
#[derive(Clone, Debug)]
pub struct VecMap<K, V, S = hashbrown::DefaultHashBuilder> {
    data: Vec<(K, V)>,
    /// Deduped is a flag that is set after entry deduplication. It is dirtied (set to `false`)
    /// when any modification that could create duplicates is performed (`deduped == false`
    /// doesn't imply there are actual duplicates, just than there might be). This is useful to
    /// avoid performing deduplication several times in a row, for example in the export
    /// pipeline.
    deduped: bool,
    /// Tie the hasher type parameter to the map without storing a hasher instance: the hasher is
    /// instantiated on demand (`S::default()`) when a deduplication table is built. `fn() -> S`
    /// keeps the map zero-cost for `S`, and doesn't affect `Send`/`Sync`/`Drop`.
    _hasher: PhantomData<fn() -> S>,
}

impl<K, V, S> Default for VecMap<K, V, S> {
    fn default() -> Self {
        Self {
            data: Default::default(),
            deduped: true,
            _hasher: PhantomData,
        }
    }
}

/// Upholds the [ValueMap] contract of yielding each key once: reads skip shadowed duplicates (see
/// [VecMap::iter_unique]), and mutable traversals first drop them (see [VecMap::dedup]).
impl<T: ValueTypes, S> ValueMap<T> for VecMap<T::Text, AttributeValue<T>, S> {
    fn get(&self, key: &str) -> Option<&AttributeValue<T>> {
        VecMap::get(self, key)
    }

    fn contains_key(&self, key: &str) -> bool {
        VecMap::contains_key(self, key)
    }

    fn len(&self) -> usize {
        self.len_unique()
    }

    fn iter<'a>(&'a self) -> impl Iterator<Item = (&'a str, &'a AttributeValue<T>)>
    where
        T: 'a,
    {
        self.iter_unique().map(|(k, v)| (k.as_str(), v))
    }
}

impl<T: ValueTypes, S: BuildHasher + Default> ValueMapMut<T>
    for VecMap<T::Text, AttributeValue<T>, S>
{
    fn get_mut(&mut self, key: &str) -> Option<&mut AttributeValue<T>> {
        VecMap::get_mut(self, key)
    }

    fn insert(&mut self, key: T::Text, value: AttributeValue<T>) -> Option<AttributeValue<T>> {
        self.insert_or_replace(key, value)
    }

    fn remove(&mut self, key: &str) -> Option<AttributeValue<T>> {
        VecMap::remove(self, key)
    }

    fn retain(&mut self, mut f: impl FnMut(&str, &mut AttributeValue<T>) -> bool) {
        self.retain_mut(|k, v| f(k.as_str(), v));
    }

    fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (&'a str, &'a mut AttributeValue<T>)>
    where
        T: 'a,
    {
        self.dedup();
        // Keys are only borrowed immutably, so this can't introduce duplicates: iterate `data`
        // directly rather than through `VecMap::iter_mut`, which dirties the `deduped` flag.
        self.data.iter_mut().map(|(k, v)| (k.as_str(), v))
    }
}

/// Compares two maps for equality, ignoring insertion order and duplicate entries (the last value
/// for a given key wins on both sides). Note that this allocates two intermediate `HashMap`s.
/// Compares two maps for equality, ignoring insertion order and duplicate entries (the last value
/// for a given key wins on both sides). Note that this allocates two intermediate `HashMap`s. As
/// in `hashbrown`'s own `PartialEq`, this doesn't require anything from the hasher type parameter
/// `S`: the transient tables always use `hashbrown`'s default builder, since equality semantics
/// don't depend on it.
impl<K: Eq + Hash, V: PartialEq, S> PartialEq for VecMap<K, V, S> {
    fn eq(&self, other: &Self) -> bool {
        let lhs: HashMap<&K, &V> = self.data.iter().map(|(k, v)| (k, v)).collect();
        let rhs: HashMap<&K, &V> = other.data.iter().map(|(k, v)| (k, v)).collect();
        lhs == rhs
    }
}

impl<K: Eq + Hash, V: Eq, S> Eq for VecMap<K, V, S> {}

impl<K, V, S> VecMap<K, V, S> {
    /// Dirty the `dedup` flag after a mutation that could introduce duplicates.
    fn dirty(&mut self) {
        self.deduped = false;
    }

    #[inline]
    pub fn insert(&mut self, key: K, value: V) {
        self.data.push((key, value));
        self.dirty();
    }

    #[inline]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: ?Sized + PartialEq,
    {
        self.data
            .iter()
            .rev()
            .find(|(k, _)| k.borrow() == key)
            .map(|(_, v)| v)
    }

    #[inline]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: ?Sized + PartialEq,
    {
        self.data
            .iter_mut()
            .rev()
            .find(|(k, _)| (*k).borrow() == key)
            .map(|(_, v)| v)
    }

    #[inline]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: ?Sized + PartialEq,
    {
        self.data.iter().any(|(k, _)| k.borrow() == key)
    }

    /// Remove all entries matching this key from the map. This method uses [Vec::retain], and is
    /// thus potentially costly (like any removal in a vector-like datastructure).
    // Note: we might implement a tombstone or option-based deletion later, if removal is a bit too
    // costly.
    #[inline]
    pub fn remove_slow<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: ?Sized + PartialEq,
    {
        self.data.retain(|(k, _)| k.borrow() != key);
    }

    /// Remove all entries matching this key from the map, returning the value [VecMap::get] would
    /// have returned. Like [VecMap::remove_slow], this is linear in the size of the map.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: ?Sized + PartialEq,
    {
        // The last match is the shadowing entry, the one `get` returns.
        let index = self.data.iter().rposition(|(k, _)| k.borrow() == key)?;
        let (_, removed) = self.data.remove(index);
        // Shadowed duplicates can only sit before `index`. Check even when `deduped` is set:
        // [Self::mark_deduped] may have been called on a source that repeats keys.
        if self.data[..index].iter().any(|(k, _)| k.borrow() == key) {
            // Drop them in a single pass.
            self.data.retain(|(k, _)| k.borrow() != key);
        }
        Some(removed)
    }

    /// Iterate over the element, including duplicate entries.
    #[inline]
    pub fn iter(&self) -> slice::Iter<'_, (K, V)> {
        self.data.iter()
    }

    /// Iterate mutably over the elements, including duplicate entries.
    #[inline]
    pub fn iter_mut(&mut self) -> slice::IterMut<'_, (K, V)> {
        self.dirty();
        self.data.iter_mut()
    }

    /// Return the length of the underlying vector, thus including duplicate entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.data.capacity()
    }

    /// Reserve space for at least `additional` more entries. Like [Vec::reserve].
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.data.reserve(additional);
    }

    /// Return `true` if the map hasn't been extended since the last call to [Self::dedup],
    /// guaranteeing that the underlying vector doesn't have any duplicate key.
    ///
    /// If `is_deduped` returns `false`, the map may have duplicate keys.
    #[inline]
    pub fn is_deduped(&self) -> bool {
        self.deduped
    }

    /// Assert, without scanning, that this map holds no duplicate keys, setting the `deduped` flag.
    ///
    /// For builders whose source is expected to have unique keys, to skip the [Self::dedup] pass.
    /// A later mutation re-dirties the flag. [Self::get], [Self::get_mut], [Self::contains_key]
    /// and [Self::remove] stay correct even if the source did repeat a key (last entry wins, and
    /// `remove` drops every entry for the key); the msgpack decoders rely on this, since a msgpack
    /// map on the wire may repeat a key.
    ///
    /// **Caution**: if the source can actually contain duplicate keys, everything else that trusts
    /// the flag will see the duplicates: the deduped views ([Self::iter_unique],
    /// [Self::len_unique], [Self::as_deduped_map]), [Self::dedup] and [Self::retain_mut] (which
    /// skip their dedup pass), and the encoders. Prefer [Self::dedup] if that matters.
    #[inline]
    pub fn mark_deduped(&mut self) {
        self.deduped = true;
    }

    #[inline]
    pub fn clear(&mut self) {
        self.data.clear()
    }

    #[inline]
    pub fn drain<R: std::ops::RangeBounds<usize>>(
        &mut self,
        range: R,
    ) -> std::vec::Drain<'_, (K, V)> {
        self.data.drain(range)
    }
}

// `new` and `with_capacity` are implemented for the default hasher only, like in
// [std::collections::HashMap], for type-inference and ergonomics reasons.
impl<K, V> VecMap<K, V, hashbrown::DefaultHashBuilder> {
    #[must_use]
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        VecMap {
            data: Vec::with_capacity(capacity),
            deduped: false,
            _hasher: PhantomData,
        }
    }
}

impl<K: PartialEq, V, S> VecMap<K, V, S> {
    /// Returns true if the entry at `index` is shadowed by a later entry with the same key.
    fn is_shadowed(&self, index: usize) -> bool {
        !self.deduped
            && self.data[index + 1..]
                .iter()
                .any(|(k, _)| *k == self.data[index].0)
    }

    /// Iterate over the entries, skipping the ones shadowed by a later entry with the same key, so
    /// that every key is yielded once with the value [VecMap::get] returns. Free when the map is
    /// already deduped; quadratic in the size of the map otherwise, but never allocates.
    pub fn iter_unique(&self) -> impl Iterator<Item = (&K, &V)> {
        self.data
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.is_shadowed(*i))
            .map(|(_, (k, v))| (k, v))
    }

    /// The number of distinct keys. See [VecMap::iter_unique] for the cost.
    pub fn len_unique(&self) -> usize {
        if self.deduped {
            self.data.len()
        } else {
            (0..self.data.len())
                .filter(|i| !self.is_shadowed(*i))
                .count()
        }
    }

    /// Set the value for `key`, overwriting the existing entry rather than appending a
    /// duplicate, and returning the value it replaced. Unlike [VecMap::insert], this keeps a
    /// deduped map deduped.
    pub fn insert_or_replace(&mut self, key: K, value: V) -> Option<V> {
        if let Some((_, existing)) = self.data.iter_mut().rev().find(|(k, _)| *k == key) {
            return Some(std::mem::replace(existing, value));
        }
        self.data.push((key, value));
        None
    }
}

/// Size of the inline [StackBump] buffer used by [VecMap::dedup].
const DEDUP_STACK_BYTES: usize = 1024;

impl<K: Eq + Hash, V, S: BuildHasher + Default> VecMap<K, V, S> {
    /// Retains only the entries for which `f` returns `true`, allowing values to be mutated.
    /// Shadowed entries are dropped first (see [VecMap::dedup]), so `f` sees each key once with
    /// the value [VecMap::get] returns, and dropping that value can't expose a shadowed one. Keys
    /// are borrowed immutably, so the map stays deduped.
    pub fn retain_mut(&mut self, mut f: impl FnMut(&K, &mut V) -> bool) {
        self.dedup();
        self.data.retain_mut(|(k, v)| f(k, v));
    }

    /// Returns a deduped map, that either borrows from `self` without performing any work if the
    /// map is already deduped, or dedup the entries in a new separate vec otherwise. As opposed to
    /// [Self::dedup], `as_deduped_map` takes an immutable reference to `self` but might allocate.
    /// Prefer [Self::dedup] when applicable.
    pub fn as_deduped_map(&self) -> DedupedVecMap<'_, K, V, S> {
        if self.deduped {
            DedupedVecMap::Borrowed(self)
        } else {
            let map: HashMap<&K, &V, S> = self.data.iter().map(|(k, v)| (k, v)).collect();
            DedupedVecMap::Owned(map)
        }
    }

    /// This is a convenience wrapper around [Self::as_deduped_map] used in the msgpack encoder,
    /// where we expect the map to be deduped, but call `as_deduped_map` as a defensive measure. If
    /// the latter had to deduplicate and allocate a new vec, we log a warning (at most once).
    pub fn defensive_dedup(&self) -> DedupedVecMap<'_, K, V, S> {
        if !self.is_deduped() {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "VecMap not deduped before encoding. Performing defensive on-the-fly dedup"
                );
            }
        }

        self.as_deduped_map()
    }

    /// Remove entries with a duplicate key, only keeping the last one. After this, a flag is set
    /// internally, such that as long as the map isn't extended or mutably iterated, the next
    /// [Self::dedup] doesn't perform the work again.
    pub fn dedup(&mut self) {
        if self.deduped {
            return;
        }

        // Since we're going to shuffle elements around, it's not easy to keep references to keys in
        // the deduping set while deleting some of them, since deletion in a vec shifts all other
        // elements after it, invalidating references. When we finally call `retain`, we must not
        // hold any reference to vecmap elements anymore.
        //
        // The following approaches are possible:
        //
        // - clone the keys in the hashset. Alas, we don't want a `Clone` bound on `SpanText` (which
        //   is the type of keys in practice), as some representations can be expensive to clone,
        //   e.g. requiring to lock the GIL in Python (python-native, reference counted strings)
        //
        // - a two-pass approach. In a first pass we store seen key references in a HashSet and
        //   build a bitmap of indices to keep. Once built, we can release the set and call
        //   `Vec::retain` without borrowing issues. It's safe but requires an additional pass over
        //   the vecmap and an auxiliary `Vec<bool>`, in addition to the hashset.
        // - an unsafe, one-pass approach: if we re-implement a custom `retain`, we can store key
        //   references in an auxiliary HashSet that are guaranteed to remain valid as we move
        //   elements: we first move an element to keep at their final location, and only then
        //   insert a pointer to the key in the `seen` hashmap, which will remain valid.
        //
        // We choose the two-pass approach, which is simpler, safe and reasonably fast. If needed in
        // the future, the unsafe one-pass approach can be implemented.
        let stack = StackBump::<DEDUP_STACK_BYTES>::new();
        let keep: AllocVec<bool, _> = {
            let mut seen = hashbrown::HashSet::<&K, S, _>::with_capacity_and_hasher_in(
                self.data.len(),
                S::default(),
                &stack,
            );
            let mut keep = AllocVec::with_capacity_in(self.data.len(), &stack);

            for (k, _) in self.data.iter().rev() {
                keep.push(seen.insert(k));
            }
            keep
        };

        let data_len = self.data.len();
        let mut i = 0;
        self.data.retain(|_| {
            // keep is a bitmap of elements in reverse order
            let keep = keep.get(data_len - 1 - i).copied().unwrap_or(false);
            i += 1;
            keep
        });

        self.deduped = true;
    }
}

impl<K, V, S> From<Vec<(K, V)>> for VecMap<K, V, S> {
    fn from(data: Vec<(K, V)>) -> Self {
        Self {
            data,
            deduped: false,
            _hasher: PhantomData,
        }
    }
}

impl<K, V, S> From<VecMap<K, V, S>> for Vec<(K, V)> {
    fn from(value: VecMap<K, V, S>) -> Self {
        value.data
    }
}

impl<K, V, S> FromIterator<(K, V)> for VecMap<K, V, S> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self {
            data: iter.into_iter().collect(),
            deduped: false,
            _hasher: PhantomData,
        }
    }
}

impl<K, V, S> IntoIterator for VecMap<K, V, S> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.data.into_iter()
    }
}

impl<'a, K, V, S> IntoIterator for &'a VecMap<K, V, S> {
    type Item = &'a (K, V);
    type IntoIter = slice::Iter<'a, (K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.data.iter()
    }
}

impl<'a, K, V, S> IntoIterator for &'a mut VecMap<K, V, S> {
    type Item = &'a mut (K, V);
    type IntoIter = slice::IterMut<'a, (K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        // Since we iterate on keys as well, they can modified, and introduce duplicates.
        self.dirty();
        self.data.iter_mut()
    }
}

impl<K, V, S> Extend<(K, V)> for VecMap<K, V, S> {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        self.dirty();
        self.data.extend(iter);
    }
}

impl<K: Serialize + Eq + Hash, V: Serialize, S: BuildHasher + Default> Serialize
    for VecMap<K, V, S>
{
    fn serialize<Se: Serializer>(&self, serializer: Se) -> Result<Se::Ok, Se::Error> {
        use serde::ser::SerializeMap;

        let deduped = self.as_deduped_map();
        let mut map_ser = serializer.serialize_map(Some(deduped.len()))?;

        for (k, v) in deduped.iter() {
            map_ser.serialize_entry(k, v)?;
        }

        map_ser.end()
    }
}

pub enum DedupedVecMap<'a, K, V, S = hashbrown::DefaultHashBuilder> {
    Borrowed(&'a VecMap<K, V, S>),
    Owned(HashMap<&'a K, &'a V, S>),
}

impl<'a, K, V, S> DedupedVecMap<'a, K, V, S> {
    #[inline]
    pub fn iter(&self) -> DedupedVecMapIter<'_, 'a, K, V> {
        match self {
            DedupedVecMap::Borrowed(vec_map) => DedupedVecMapIter::Borrowed(vec_map.iter()),
            DedupedVecMap::Owned(map) => DedupedVecMapIter::Owned(map.iter()),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            DedupedVecMap::Borrowed(vec_map) => vec_map.len(),
            DedupedVecMap::Owned(map) => map.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        match self {
            DedupedVecMap::Borrowed(vec_map) => vec_map.is_empty(),
            DedupedVecMap::Owned(map) => map.is_empty(),
        }
    }
}

pub enum DedupedVecMapIter<'b, 'a: 'b, K, V> {
    Borrowed(slice::Iter<'a, (K, V)>),
    Owned(hash_map::Iter<'b, &'a K, &'a V>),
}

impl<'b, 'a: 'b, K, V> Iterator for DedupedVecMapIter<'b, 'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            DedupedVecMapIter::Borrowed(iter) => iter.next().map(|(k, v)| (k, v)),
            DedupedVecMapIter::Owned(iter) => iter.next().map(|(&k, &v)| (k, v)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            DedupedVecMapIter::Borrowed(iter) => iter.size_hint(),
            DedupedVecMapIter::Owned(iter) => iter.size_hint(),
        }
    }
}

impl<'b, 'a: 'b, K, V> ExactSizeIterator for DedupedVecMapIter<'b, 'a, K, V> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::BytesData;
    use libdd_tinybytes::BytesString;

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn remove_returns_shadowing_value_and_drops_duplicates() {
        let mut map: VecMap<&str, i32> = VecMap::new();
        map.insert("a", 1);
        map.insert("b", 2);
        map.insert("a", 3);
        assert_eq!(map.remove("a"), Some(3));
        assert!(!map.contains_key("a"));
        assert_eq!(map.len(), 1);
        assert_eq!(map.remove("a"), None);
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn remove_drops_duplicates_of_a_map_marked_deduped() {
        // A decoder may mark deduped a wire map that repeated a key.
        let mut map: VecMap<&str, i32> = VecMap::new();
        map.insert("a", 1);
        map.insert("b", 2);
        map.insert("a", 3);
        map.mark_deduped();
        assert_eq!(map.remove("a"), Some(3));
        assert_eq!(map.get("a"), None);
        assert_eq!(map.len(), 1);
        // Without duplicates, only the matching entry goes.
        assert_eq!(map.remove("b"), Some(2));
        assert!(map.is_empty());
    }

    fn with_duplicates() -> VecMap<BytesString, AttributeValue<BytesData>> {
        let mut map = VecMap::new();
        map.insert(BytesString::from_static("a"), AttributeValue::Int(1));
        map.insert(BytesString::from_static("b"), AttributeValue::Int(2));
        map.insert(BytesString::from_static("a"), AttributeValue::Int(3));
        map.insert(BytesString::from_static("c"), AttributeValue::Int(4));
        map
    }

    fn entries(map: &VecMap<BytesString, AttributeValue<BytesData>>) -> Vec<(&str, i64)> {
        ValueMap::iter(map)
            .map(|(k, v)| match v {
                AttributeValue::Int(i) => (k, *i),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn value_map_hides_shadowed_duplicates() {
        let map = with_duplicates();
        assert!(!map.is_deduped());
        assert_eq!(entries(&map), vec![("b", 2), ("a", 3), ("c", 4)]);
        assert_eq!(ValueMap::len(&map), 3);
        // The raw view is untouched.
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn value_map_mut_traversals_drop_shadowed_duplicates() {
        let mut map = with_duplicates();
        let mut seen = Vec::new();
        for (k, v) in ValueMapMut::iter_mut(&mut map) {
            seen.push(k.to_owned());
            *v = AttributeValue::Int(0);
        }
        assert_eq!(seen, ["b", "a", "c"]);
        assert!(map.is_deduped());
        assert_eq!(map.len(), 3);

        let mut map = with_duplicates();
        let mut seen = Vec::new();
        ValueMapMut::retain(&mut map, |k, _| {
            seen.push(k.to_owned());
            k != "b"
        });
        assert_eq!(seen, ["b", "a", "c"]);
        assert_eq!(entries(&map), vec![("a", 3), ("c", 4)]);
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn insert_or_replace_keeps_map_deduped() {
        let mut map: VecMap<&str, i32> = VecMap::new();
        assert_eq!(map.insert_or_replace("a", 1), None);
        assert_eq!(map.insert_or_replace("b", 2), None);
        assert_eq!(map.insert_or_replace("a", 3), Some(1));
        assert!(map.is_deduped());
        assert_eq!(
            map.iter().copied().collect::<Vec<_>>(),
            [("a", 3), ("b", 2)]
        );
    }

    #[test]
    fn value_map_mut_insert_overwrites() {
        let mut map: VecMap<BytesString, AttributeValue<BytesData>> = VecMap::new();
        let key = || BytesString::from_static("k");
        assert_eq!(
            ValueMapMut::insert(&mut map, key(), AttributeValue::Int(1)),
            None
        );
        assert_eq!(
            ValueMapMut::insert(&mut map, key(), AttributeValue::Int(2)),
            Some(AttributeValue::Int(1))
        );
        assert_eq!(map.len(), 1);
        assert_eq!(ValueMap::get(&map, "k"), Some(&AttributeValue::Int(2)));
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn get_returns_last_inserted() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("a", 2);
        assert_eq!(m.get("a"), Some(&2));
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn get_mut_returns_last_inserted() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("a", 2);
        *m.get_mut("a").unwrap() = 42;
        assert_eq!(m.get("a"), Some(&42));
        // First entry unchanged
        assert_eq!(m.iter().next().unwrap().1, 1);
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn remove_removes_all_occurrences() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("b", 2);
        m.insert("a", 3);
        m.remove_slow("a");
        assert_eq!(m.get("a"), None);
        assert!(!m.contains_key("a"));
        assert_eq!(m.len(), 1);
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn contains_key_works() {
        let mut m = VecMap::new();
        assert!(!m.contains_key("x"));
        m.insert("x", 10);
        assert!(m.contains_key("x"));
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn from_iterator() {
        let m: VecMap<&str, i32> = vec![("a", 1), ("b", 2)].into_iter().collect();
        assert_eq!(m.len(), 2);
        assert_eq!(m.get("b"), Some(&2));
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn into_iter_consuming() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("b", 2);
        let pairs: Vec<_> = m.into_iter().collect();
        assert_eq!(pairs, vec![("a", 1), ("b", 2)]);
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn is_deduped_true_initially() {
        let m: VecMap<&str, i32> = VecMap::new();
        assert!(m.is_deduped());
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn is_deduped_false_after_from() {
        let m: VecMap<&str, i32> = vec![("a", 1)].into();
        assert!(!m.is_deduped());
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap logic; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn is_deduped_false_after_collect() {
        let m: VecMap<&str, i32> = vec![("a", 1)].into_iter().collect();
        assert!(!m.is_deduped());
    }

    #[test]
    fn dedup_sets_flag() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        assert!(!m.is_deduped());
        m.dedup();
        assert!(m.is_deduped());
    }

    #[test]
    fn dedup_on_empty_map() {
        let mut m: VecMap<String, i32> = VecMap::new();
        m.dedup();
        assert!(m.is_deduped());
        assert!(m.is_empty());
    }

    #[test]
    fn dedup_no_duplicates() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("b", 2);
        m.insert("c", 3);
        m.dedup();
        assert_eq!(m.len(), 3);
        assert_eq!(m.get("a"), Some(&1));
        assert_eq!(m.get("b"), Some(&2));
        assert_eq!(m.get("c"), Some(&3));
    }

    #[test]
    fn dedup_keeps_last_value() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("b", 10);
        m.insert("a", 2);
        m.insert("a", 3);
        m.insert("b", 20);
        m.dedup();
        assert_eq!(m.len(), 2);
        assert_eq!(m.get("a"), Some(&3));
        assert_eq!(m.get("b"), Some(&20));
    }

    #[test]
    fn dedup_is_idempotent() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("a", 2);
        m.dedup();
        assert!(m.is_deduped());
        assert_eq!(m.len(), 1);
        m.dedup();
        assert!(m.is_deduped());
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("a"), Some(&2));
    }

    #[test]
    fn insert_dirties_dedup_flag() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.dedup();
        assert!(m.is_deduped());

        m.insert("b", 2);
        assert!(!m.is_deduped());
    }

    #[test]
    fn extend_dirties_dedup_flag() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.dedup();
        assert!(m.is_deduped());

        m.extend(vec![("b", 2)]);
        assert!(!m.is_deduped());
    }

    #[test]
    fn iter_mut_dirties_dedup_flag() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.dedup();
        assert!(m.is_deduped());

        for (_, v) in m.iter_mut() {
            *v += 1;
        }

        assert!(!m.is_deduped());
    }

    #[test]
    fn deduped_vec_map_borrowed_iter_and_len() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("b", 2);
        m.dedup();

        let d = m.defensive_dedup();
        assert!(matches!(d, DedupedVecMap::Borrowed(_)));
        assert_eq!(d.len(), 2);

        let mut items: Vec<_> = d.iter().collect();
        items.sort_by_key(|(k, _)| **k);
        assert_eq!(items, vec![(&"a", &1), (&"b", &2)]);
    }

    #[test]
    fn deduped_vec_map_copy_iter_and_len() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("a", 2);
        m.insert("b", 3);

        let d = m.defensive_dedup();
        assert!(matches!(d, DedupedVecMap::Owned(_)));
        assert_eq!(d.len(), 2);

        let items: HashMap<&&str, &i32> = d.iter().collect();
        assert_eq!(items[&"a"], &2);
        assert_eq!(items[&"b"], &3);
    }

    #[test]
    fn deduped_vec_map_iter_exact_size() {
        let mut m = VecMap::new();
        m.insert("a", 1);
        m.insert("b", 2);
        m.insert("c", 3);
        m.dedup();

        let d = m.defensive_dedup();
        let mut iter = d.iter();
        assert_eq!(iter.len(), 3);
        iter.next();
        assert_eq!(iter.len(), 2);
    }

    #[cfg_attr(
        miri,
        ignore = "pure String VecMap iter/len; dedup/StackBump allocator not reached, no unsafe in path"
    )]
    #[test]
    fn deduped_vec_map_empty() {
        let m: VecMap<String, i32> = VecMap::new();
        let d = DedupedVecMap::Borrowed(&m);
        assert_eq!(d.len(), 0);
        assert_eq!(d.iter().count(), 0);
    }

    #[test]
    fn dedup_at_stack_threshold_boundary() {
        // `dedup` uses a stack-resident scratch allocator whose buffer fits ~32
        // elements; beyond that, allocations spill to the heap. Exercise the boundary
        // from both sides: every key is inserted twice, so the later value must
        // shadow the earlier one on both paths.
        for n in [32usize, 33, 128] {
            let mut m = VecMap::new();
            for i in 0..n {
                m.insert(i / 2, i);
            }
            m.dedup();

            let distinct_keys = n.div_ceil(2);
            assert_eq!(m.len(), distinct_keys, "unexpected size for n = {n}");
            for k in 0..distinct_keys {
                // The last value inserted for key `k` is `2k + 1`, except for the
                // final key of an odd-sized map, whose shadow never gets inserted.
                let expected = (2 * k + 1).min(n - 1);
                assert_eq!(m.get(&k), Some(&expected), "unexpected value for n = {n}");
            }
        }
    }

    #[test]
    fn dedup_does_not_require_clone() {
        #[derive(Debug, PartialEq, Eq, Hash)]
        struct NonCloneKey(u32);

        let mut m = VecMap::new();
        m.insert(NonCloneKey(1), "a");
        m.insert(NonCloneKey(2), "b");
        m.insert(NonCloneKey(1), "c");
        m.dedup();
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(&NonCloneKey(1)), Some(&"c"));
        assert_eq!(m.get(&NonCloneKey(2)), Some(&"b"));
    }

    #[cfg_attr(
        miri,
        ignore = "pure &str VecMap serde; as_deduped_map path, no unsafe in path"
    )]
    #[test]
    fn serialize_deduplicates_keeping_last() {
        let mut m = VecMap::new();
        m.insert("a", 0);
        m.insert("b", 0);
        m.insert("b", 1);
        m.insert("a", 1);
        m.insert("a", 3);
        m.insert("b", 2);

        let serialized: serde_json::Value = serde_json::to_value(&m).unwrap();
        let obj = serialized.as_object().unwrap();

        assert_eq!(obj.len(), 2);
        assert_eq!(obj.get("a").unwrap(), 3);
        assert_eq!(obj.get("b").unwrap(), 2);
    }
}
