// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! This module introduces an `AtomicMultiset`, which is intended to allow lock free operation
//! including inside a crash signal handler.
//! This is useful to allow clients to register metadata about program execution, and then the
//! handler can emit that information into the crash-report.
//! If this is useful for other cases, we can consider moving it to libdd-types.

use super::crash_writer::CrashWriter;
use alloc::boxed::Box;
use alloc::string::String;
use core::fmt::Debug;
use core::num::NonZeroU128;
use core::ptr::null_mut;
use core::sync::atomic::Ordering::SeqCst;
use portable_atomic::AtomicUsize;

/// Simple pseudo-random index generator. Uses a global xorshift32 state
/// seeded from the stack address (which provides decent entropy
/// without requiring `std` or OS calls). Good enough for randomized probing.
/// The state is global (not per-thread) so concurrent callers can perturb each
/// other, but that only improves randomness for probing.
/// https://en.wikipedia.org/wiki/Xorshift
fn random_index(len: usize) -> usize {
    static STATE: portable_atomic::AtomicU32 = portable_atomic::AtomicU32::new(0);
    let mut s = STATE.load(core::sync::atomic::Ordering::Relaxed);
    if s == 0 {
        // Seed from the stack address — cheap, unique per call site
        s = (&s as *const _ as u32) | 1;
    }
    // xorshift32
    s ^= s << 13;
    s ^= s >> 17;
    s ^= s << 5;
    STATE.store(s, core::sync::atomic::Ordering::Relaxed);
    (s as usize) % len
}

#[derive(Debug, thiserror::Error)]
pub enum AtomicSetError {
    #[error("No space available to store value")]
    NoSpace,
    #[error("Index {0} out of range")]
    IndexOutOfRange(usize),
    #[error("Expected an element at index {0}")]
    NoElementAtIndex(usize),
    #[error("Zero is not allowed as a value")]
    ZeroNotAllowed,
    #[error("Write formatting error")]
    FmtError(#[from] core::fmt::Error),
}

pub(crate) type AtomicSpanSet<const LEN: usize> = AtomicMultiset<AtomicSpan, LEN>;
pub(crate) type AtomicStringMultiset<const LEN: usize> = AtomicMultiset<AtomicString, LEN>;

pub trait Atomic {
    type Item: Ord + PartialEq + Debug + Clone;
    const NONE: Self;
    /// Returns whether there was a value before
    fn clear(&self) -> bool {
        self.take().is_some()
    }
    /// Returns whether there was anything to emit.
    fn consume_and_emit(
        &self,
        w: &mut impl CrashWriter,
        leak: bool,
        first: bool,
    ) -> Result<bool, AtomicSetError>;
    /// SAFETY: This is only safe to use in a single threaded context
    #[cfg(test)]
    unsafe fn load(&self) -> Option<Self::Item>;
    /// Swaps the value with the old, returning the old
    fn swap(&self, new: Option<Self::Item>) -> Option<Self::Item>;
    /// Takes the value, leaving EMPTY_INNER in its place.
    fn take(&self) -> Option<Self::Item> {
        self.swap(None)
    }
    /// Returns `None` if the insert succeeded.
    /// Returns `Some(val)` if the insert failed.
    fn try_insert(&self, val: Self::Item) -> Option<Self::Item>;
}

/// An atomic multiset, suitable for use in signal handler contexts.
pub struct AtomicMultiset<T, const LEN: usize> {
    used: AtomicUsize,
    set: [T; LEN],
}

impl<T, const LEN: usize> AtomicMultiset<T, LEN>
where
    T: Atomic,
    <T as Atomic>::Item: core::cmp::PartialEq + Debug + Ord,
{
    /// Atomicity: The individual operations of the clear are atomic, but the overall operation
    /// is not atomic.
    /// This should only be used in a context where no other threads are modifying the set.
    /// Performance: This operation is constant time.
    pub fn clear(&self) -> Result<(), AtomicSetError> {
        if !self.is_empty() {
            for v in self.set.iter() {
                if v.clear() {
                    self.used.sub(1, SeqCst)
                }
            }
        }
        Ok(())
    }

    /// Removes an element from the array at element idx.
    /// Returns:
    ///     Ok if the operation succeeds.
    ///     Err if the idx was out of bounds, or had no element to remove.
    /// Atomicity: This operation is atomic and lock-free.
    ///     Updates to values and `len()` are not transactional, but are eventually consistent in
    ///     that `len` will be correctly updated once this operation completes.
    ///     Until then, the invariant that `len`` >= actual number of elements in the array is
    ///     maintained
    /// Performance: This operation is constant time.
    pub fn remove(&self, idx: usize) -> Result<(), AtomicSetError> {
        if idx >= self.set.len() {
            return Err(AtomicSetError::IndexOutOfRange(idx));
        }
        if self.set[idx].clear() {
            self.used.sub(1, SeqCst)
        } else {
            return Err(AtomicSetError::NoElementAtIndex(idx));
        }
        Ok(())
    }

    pub const fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            set: [T::NONE; LEN],
        }
    }

    /// Inserts an element into the array.
    /// Returns:
    ///     Ok(idx) if the operation succeeds.  `Idx` can later be used as an argument to `remove`.
    ///     Err if insert failed
    /// Atomicity: This operation is atomic and lock-free.
    ///     Updates to values and `len()` are not transactional, but are eventually consistent in
    ///     that `len` will be correctly updated once this operation completes.
    ///     Until then, the invariant that `len`` >= actual number of elements in the array is
    ///     maintained.
    /// Performance:
    ///     As long as the invariant is maintained that the array is <= 1/2 full, this is amortized
    ///     constant time.
    pub fn insert(&self, mut value: T::Item) -> Result<usize, AtomicSetError> {
        let used = self.used.fetch_add(1, SeqCst);
        if used >= self.set.len() / 2 {
            // We only fill to half full to get good amortized behaviour
            self.used.fetch_sub(1, SeqCst);
            return Err(AtomicSetError::NoSpace);
        }

        // Start at a random position.
        // Since the array is only at most half full, and since we start scanning at random
        // indicies, every slot should independently have <.5 probability of being occupied.
        // Long scans become exponentially unlikely, giving amortized constant time insertion.
        // Try 10 random locations, this should succeed 0.999 of the time.
        for _ in 0..10 {
            let idx: usize = random_index(self.set.len());
            if let Some(v) = self.set[idx].try_insert(value) {
                value = v;
            } else {
                return Ok(idx);
            }
        }

        // In the case where it doesn't succeed, do a linear probe to guarantee it lands somewhere.
        // Since we enforce that the array is only half full, this is guarantee to succeed.
        // We leave this to second to avoid the chains that can build up with linear probing.
        let shift: usize = random_index(self.set.len());
        for i in 0..self.set.len() {
            let idx = (i + shift) % self.set.len();

            if let Some(v) = self.set[idx].try_insert(value) {
                value = v;
            } else {
                return Ok(idx);
            }
        }
        Err(AtomicSetError::NoSpace)
    }

    /// Best effort check if the array is definitely empty.
    /// Returns:
    ///     If the array is definitely empty. Note that this may spuriously fail (see atomicity).
    /// Atomicity: This operation is atomic and lock-free.
    ///     Updates to values and `len()` are not transactional, but are eventually consistent in
    ///     that `len` will be correctly updated once this operations complete.
    ///     Until then, the invariant that `len`` >= actual number of elements in the array is
    ///     maintained.
    /// Performance: Constant time
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Best effort length of the array.
    /// Returns:
    ///     A number that is at least as large as the number of elements in the set.
    /// Atomicity: This operation is atomic and lock-free.
    ///     Updates to values and `len()` are not transactional, but are eventually consistent in
    ///     that `len` will be correctly updated once this operations complete.
    ///     Until then, the invariant that `len`` >= actual number of elements in the array is
    ///     maintained.
    /// Performance: Constant time
    pub fn len(&self) -> usize {
        self.used.load(SeqCst)
    }

    /// Emits the set to the given writer. This is useful to allow the crashtracker collector to
    /// transmit the set to the receiver.  As suggested in the name, this function consumes the
    /// elements of the set.
    /// The `leak` argument is useful inside a signal handler where calls to the allocator are
    /// prohibited.
    /// Returns:
    ///     If an error occurred during the operation.
    /// Atomicity:
    ///     This operation is atomic and lock-free.
    ///     It is not transactional: if elements are added during this operation, they may or may
    ///     not make into the emitted output.
    /// Performance: This does a linear scan over the entire array, and then emits any found items.
    /// It is therefore O(set.capacity()) + O(set.len()).
    pub fn consume_and_emit(
        &self,
        w: &mut impl CrashWriter,
        leak: bool,
    ) -> Result<(), AtomicSetError> {
        write!(w, "[")?;

        if self.used.load(SeqCst) > 0 {
            let mut first = true;
            for it in self.set.iter() {
                if it.consume_and_emit(w, leak, first)? {
                    first = false;
                }
            }
        }
        writeln!(w, "]")?;
        Ok(())
    }

    #[cfg(test)]
    /// This is unsafe when used in a concurrent context
    /// Putting it under cfg(test) to avoid its use in production.
    pub fn values(&self) -> Result<Vec<T::Item>, AtomicSetError> {
        let mut rval = Vec::with_capacity(self.used.load(SeqCst));
        if self.used.load(SeqCst) > 0 {
            for it in self.set.iter() {
                // SAFETY: only use this in test code, where we are guaranteed to be single threaded
                if let Some(v) = unsafe { it.load() } {
                    rval.push(v);
                }
            }
        }
        rval.sort();
        Ok(rval)
    }
}

pub(crate) struct AtomicString {
    inner: portable_atomic::AtomicPtr<String>,
}

impl AtomicString {
    fn ptr_from_inner(v: Option<String>) -> *mut String {
        v.map(|s| Box::into_raw(Box::new(s))).unwrap_or(null_mut())
    }

    // Safety: This should only be called on pointers that came from `ptr_from_inner`.
    unsafe fn inner_from_ptr(v: *mut String) -> Option<String> {
        unsafe {
            if v.is_null() {
                None
            } else {
                Some(*Box::from_raw(v))
            }
        }
    }
}

impl Atomic for AtomicString {
    type Item = String;
    // In this case, we actually WANT multiple copies of the interior mutable struct
    #[allow(clippy::declare_interior_mutable_const)]
    const NONE: Self = Self {
        inner: portable_atomic::AtomicPtr::new(null_mut()),
    };

    /// Returns whether there was anything to emit.
    fn consume_and_emit(
        &self,
        w: &mut impl CrashWriter,
        leak: bool,
        first: bool,
    ) -> Result<bool, AtomicSetError> {
        if let Some(s) = self.take() {
            if !first {
                write!(w, ", ")?;
            }
            write!(w, "\"{s}\"")?;

            if leak {
                String::leak(s);
            }

            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// SAFETY: This is only safe to use in a single threaded context
    #[cfg(test)]
    unsafe fn load(&self) -> Option<Self::Item> {
        unsafe {
            let v = self.inner.load(SeqCst);
            if v.is_null() {
                None
            } else {
                // Safety: the pointer is non-null, and was created from a box by the insert
                // functions. We need to clone here since the set owns the original.
                Some((*v).clone())
            }
        }
    }

    fn swap(&self, new: Option<Self::Item>) -> Option<Self::Item> {
        let old = self.inner.swap(Self::ptr_from_inner(new), SeqCst);
        // Safety: This pointer came from `ptr_from_inner` since that's the only way to set a value
        unsafe { Self::inner_from_ptr(old) }
    }

    /// Returns whether the insert succeeded.
    fn try_insert(&self, val: Self::Item) -> Option<Self::Item> {
        let ptr = Self::ptr_from_inner(Some(val));
        if self
            .inner
            .compare_exchange(null_mut(), ptr, SeqCst, SeqCst)
            .is_err()
        {
            // Safety: This pointer came from `ptr_from_inner`
            // The insert failed, so we own the only copy of it.
            unsafe { Self::inner_from_ptr(ptr) }
        } else {
            None
        }
    }
}

pub(crate) struct AtomicSpan {
    inner: portable_atomic::AtomicU128,
}

impl Atomic for AtomicSpan {
    type Item = NonZeroU128;
    // In this case, we actually WANT multiple copies of the interior mutable struct
    #[allow(clippy::declare_interior_mutable_const)]
    const NONE: Self = Self {
        inner: portable_atomic::AtomicU128::new(0),
    };

    /// Returns whether there was anything to emit.
    fn consume_and_emit(
        &self,
        w: &mut impl CrashWriter,
        _leak: bool,
        first: bool,
    ) -> Result<bool, AtomicSetError> {
        if let Some(v) = self.take() {
            if !first {
                write!(w, ", ")?;
            }
            write!(w, "{{\"id\": \"{v}\"}}")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// SAFETY: This is only safe to use in a single threaded context
    #[cfg(test)]
    unsafe fn load(&self) -> Option<Self::Item> {
        NonZeroU128::new(self.inner.load(SeqCst))
    }

    fn swap(&self, new: Option<Self::Item>) -> Option<Self::Item> {
        let new = new.map(|x| x.get()).unwrap_or_default();
        NonZeroU128::new(self.inner.swap(new, SeqCst))
    }

    /// Returns whether the insert succeeded.
    fn try_insert(&self, val: Self::Item) -> Option<Self::Item> {
        if self
            .inner
            .compare_exchange(0, val.get(), SeqCst, SeqCst)
            .is_err()
        {
            Some(val)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_span_new() {
        let s: AtomicSpanSet<16> = AtomicSpanSet::new();
        assert_eq!(s.len(), 0);
        assert_eq!(&s.values().unwrap(), &[]);
    }

    #[test]
    fn test_string_new() {
        let s: AtomicStringMultiset<16> = AtomicStringMultiset::new();
        assert_eq!(s.len(), 0);
        assert!(s.values().unwrap().is_empty());
    }

    #[test]
    fn test_string_ops() {
        let mut expected = alloc::collections::BTreeMap::<String, usize>::new();
        let s = AtomicStringMultiset::<8>::new();
        compare(&s, &expected);
        insert_and_compare(&s, &mut expected, "a".to_string());
        insert_and_compare(&s, &mut expected, "b".to_string());
        insert_and_compare(&s, &mut expected, "".to_string());
        insert_and_compare(&s, &mut expected, "c".to_string());
        insert(&s, &mut expected, "e".to_string()).expect_err("Should stop when half full");

        s.remove(200)
            .expect_err("Shouldn't let us go outside the range");

        remove_and_compare(&s, &mut expected, "a".to_string());
        insert_and_compare(&s, &mut expected, "d".to_string());
        remove_and_compare(&s, &mut expected, "c".to_string());

        s.clear().unwrap();
        expected.clear();
        compare(&s, &expected);
        insert_and_compare(&s, &mut expected, "z".to_string());
        // Prevent memory leaks
        s.clear().unwrap();
    }

    #[test]
    fn test_span_ops() {
        let mut expected = alloc::collections::BTreeMap::<NonZeroU128, usize>::new();
        let s: AtomicSpanSet<8> = AtomicSpanSet::<8>::new();
        compare(&s, &expected);
        insert_and_compare(&s, &mut expected, nz(42));
        insert_and_compare(&s, &mut expected, nz(21));
        insert_and_compare(&s, &mut expected, nz(19));
        insert_and_compare(&s, &mut expected, nz(3));
        insert(&s, &mut expected, nz(8)).expect_err("Should stop when half full");

        s.remove(200)
            .expect_err("Shouldn't let us go outside the range");

        remove_and_compare(&s, &mut expected, nz(42));
        insert_and_compare(&s, &mut expected, nz(12));
        remove_and_compare(&s, &mut expected, nz(19));

        s.clear().unwrap();
        expected.clear();
        compare(&s, &expected);
        insert_and_compare(&s, &mut expected, nz(12));
    }

    fn nz(v: u128) -> NonZeroU128 {
        NonZeroU128::new(v).unwrap()
    }

    #[test]
    fn test_span_emit() {
        let s: AtomicSpanSet<8> = AtomicSpanSet::new();
        s.insert(nz(42)).unwrap();
        s.insert(nz(21)).unwrap();
        let mut buf = String::new();
        s.consume_and_emit(&mut buf, false).unwrap();
        assert!(
            buf == "[{\"id\": \"42\"}, {\"id\": \"21\"}]\n"
                || buf == "[{\"id\": \"21\"}, {\"id\": \"42\"}]\n"
        );
    }

    fn bs(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn test_string_emit() {
        let s: AtomicStringMultiset<8> = AtomicStringMultiset::new();
        s.insert(bs("hello")).unwrap();
        s.insert(bs("world")).unwrap();
        let mut buf = String::new();
        s.consume_and_emit(&mut buf, false).unwrap();
        assert!(
            buf == "[\"hello\", \"world\"]\n" || buf == "[\"world\", \"hello\"]\n",
            "actual was {buf}"
        );
    }

    fn remove_and_compare<T: Atomic>(
        s: &AtomicMultiset<T, 8>,
        expected: &mut alloc::collections::BTreeMap<T::Item, usize>,
        v: T::Item,
    ) {
        remove(s, expected, v).unwrap();
        compare(s, expected);
    }

    fn remove<T: Atomic>(
        s: &AtomicMultiset<T, 8>,
        expected: &mut alloc::collections::BTreeMap<T::Item, usize>,
        v: T::Item,
    ) -> Result<(), AtomicSetError> {
        let idx = expected.get(&v).unwrap();
        s.remove(*idx)?;
        expected.remove(&v);
        Ok(())
    }

    fn compare<T: Atomic>(
        s: &AtomicMultiset<T, 8>,
        expected: &alloc::collections::BTreeMap<T::Item, usize>,
    ) {
        let actual = s.values().unwrap();
        let golden: Vec<_> = expected.keys().cloned().collect();
        assert_eq!(actual, golden);
        assert_eq!(expected.len(), s.len());
    }

    fn insert<T: Atomic>(
        s: &AtomicMultiset<T, 8>,
        expected: &mut alloc::collections::BTreeMap<T::Item, usize>,
        v: T::Item,
    ) -> Result<(), AtomicSetError> {
        expected.insert(v.clone(), s.insert(v)?);
        Ok(())
    }

    fn insert_and_compare<T: Atomic>(
        s: &AtomicMultiset<T, 8>,
        expected: &mut alloc::collections::BTreeMap<T::Item, usize>,
        v: T::Item,
    ) {
        insert(s, expected, v).unwrap();
        compare(s, expected);
    }

    // -----------------------------------------------------------------------
    // random_index tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_random_index_in_bounds() {
        // Every result must be < len
        for len in [1, 2, 8, 100, 2048] {
            for _ in 0..1000 {
                let idx = random_index(len);
                assert!(idx < len, "random_index({len}) returned {idx}");
            }
        }
    }

    #[test]
    fn test_random_index_not_constant() {
        // Over many calls, we should see more than one distinct value.
        // With len=1024 and 100 samples, a constant generator would produce
        // exactly 1 unique value.
        let mut seen = alloc::collections::BTreeSet::new();
        for _ in 0..100 {
            seen.insert(random_index(1024));
        }
        assert!(
            seen.len() > 10,
            "expected variety, got only {} distinct values: {seen:?}",
            seen.len()
        );
    }

    #[test]
    fn test_random_index_covers_range() {
        // With enough samples into a small range, every bucket should be hit.
        let len = 8;
        let mut hit = [false; 8];
        for _ in 0..10000 {
            hit[random_index(len)] = true;
        }
        for (i, &was_hit) in hit.iter().enumerate() {
            assert!(was_hit, "index {i} was never generated in 10000 tries");
        }
    }

    #[test]
    fn test_random_index_distribution_not_heavily_skewed() {
        // With 80000 samples into 8 buckets, expected ~10000 each.
        // Allow generous tolerance (2x) to avoid flaky tests — we just want
        // to catch catastrophic skew (e.g. always returning 0).
        let len = 8;
        let mut counts = [0u32; 8];
        let n = 80_000;
        for _ in 0..n {
            counts[random_index(len)] += 1;
        }
        let expected = n / len as u32;
        for (i, &count) in counts.iter().enumerate() {
            assert!(
                count > expected / 2 && count < expected * 2,
                "bucket {i} has {count} hits (expected ~{expected}), distribution is broken"
            );
        }
    }

    #[test]
    fn test_random_index_len_one() {
        // Edge case: len=1 should always return 0
        for _ in 0..100 {
            assert_eq!(random_index(1), 0);
        }
    }

    #[test]
    fn test_random_index_successive_calls_differ() {
        // Two consecutive calls should usually produce different values
        // (with len=1024, collision probability is ~1/1024 per pair)
        let mut same_count = 0;
        for _ in 0..100 {
            let a = random_index(1024);
            let b = random_index(1024);
            if a == b {
                same_count += 1;
            }
        }
        assert!(
            same_count < 20,
            "too many consecutive collisions ({same_count}/100), generator may be stuck"
        );
    }
}
