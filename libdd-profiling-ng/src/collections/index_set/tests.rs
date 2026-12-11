// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::collections::alloc::Global;
use core::alloc::Layout;
use core::cell::Cell;
use core::hash::Hasher;
use core::ptr::NonNull;
use rust_alloc::format;
use rust_alloc::rc::Rc;
use rust_alloc::string::String;
use rust_alloc::vec::Vec;

/// Forwards to Global, with a configurable allocation budget.
#[derive(Default)]
struct Tracking {
    budget: Cell<Option<usize>>,
    allocations: Cell<usize>,
    live: Cell<usize>,
}

impl Tracking {
    fn allow(&self) -> Result<(), AllocError> {
        if let Some(remaining) = self.budget.get() {
            if remaining == 0 {
                return Err(AllocError);
            }
            self.budget.set(Some(remaining - 1));
        }
        Ok(())
    }
}

// SAFETY: all blocks are allocated and freed by Global; counters do not touch them.
unsafe impl Allocator for Tracking {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allow()?;
        let block = Global.allocate(layout)?;
        self.allocations.set(self.allocations.get() + 1);
        self.live.set(self.live.get() + 1);
        Ok(block)
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allow()?;
        let block = Global.allocate_zeroed(layout)?;
        self.allocations.set(self.allocations.get() + 1);
        self.live.set(self.live.get() + 1);
        Ok(block)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.live.set(self.live.get() - 1);
        // SAFETY: the caller supplies a live block allocated by Global.
        unsafe { Global.deallocate(ptr, layout) };
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.allow()?;
        // SAFETY: the caller supplies a live block and valid layouts.
        let block = unsafe { Global.grow(ptr, old, new)? };
        self.allocations.set(self.allocations.get() + 1);
        Ok(block)
    }
}

#[test]
fn indexes_follow_first_insertion_through_growth() {
    let mut set = IndexSet::<String, Global>::new_in(Global);
    assert!(set.is_empty());
    assert_eq!(set.get_index(0), None);
    let count = if cfg!(miri) { 100 } else { 2000 };
    for i in 0..count {
        assert_eq!(set.try_insert(format!("key-{i}")), Ok((i, true)));
    }
    for i in 0..count {
        let key = format!("key-{i}");
        assert_eq!(set.try_insert(key.clone()), Ok((i, false)));
        assert_eq!(set.get_index_of(key.as_str()), Some(i));
        assert!(set.contains(key.as_str()));
        assert_eq!(set.get_index(i), Some(&key));
    }
    assert_eq!(set.len(), count);
    assert!(!set.is_empty());
    assert_eq!(set.get_index(count), None);
    assert_eq!(set.get_index_of("missing"), None);
    assert!(!set.contains("missing"));
    assert!(
        set.iter()
            .enumerate()
            .all(|(i, key)| *key == format!("key-{i}"))
    );
}

#[test]
fn duplicates_keep_the_original_key_and_drop_the_new_one() {
    struct Key {
        id: u32,
        payload: u32,
        drops: Rc<Cell<usize>>,
    }
    impl PartialEq for Key {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for Key {}
    impl Hash for Key {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.id.hash(state);
        }
    }
    impl Drop for Key {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    let original_drops = Rc::new(Cell::new(0));
    let duplicate_drops = Rc::new(Cell::new(0));
    let mut set = IndexSet::<Key, Global>::new_in(Global);
    assert_eq!(
        set.try_insert(Key {
            id: 1,
            payload: 10,
            drops: original_drops.clone()
        }),
        Ok((0, true))
    );
    assert_eq!(
        set.try_insert(Key {
            id: 1,
            payload: 20,
            drops: duplicate_drops.clone()
        }),
        Ok((0, false))
    );
    assert_eq!(set.len(), 1);
    assert_eq!(set.get_index(0).unwrap().payload, 10);
    assert_eq!(original_drops.get(), 0);
    assert_eq!(duplicate_drops.get(), 1);
    drop(set);
    assert_eq!(original_drops.get(), 1);
    assert_eq!(duplicate_drops.get(), 1);
}

#[test]
fn iterators_are_ordered_double_ended_and_fused() {
    let mut set = IndexSet::<&str, Global>::default();
    for key in ["a", "b", "c"] {
        set.try_insert(key).unwrap();
    }
    let mut iter = set.iter();
    assert_eq!(iter.size_hint(), (3, Some(3)));
    assert_eq!(iter.next(), Some(&"a"));
    assert_eq!(iter.next_back(), Some(&"c"));
    assert_eq!(iter.len(), 1);
    assert_eq!(iter.next_back(), Some(&"b"));
    assert_eq!(iter.next(), None);
    assert_eq!(iter.next_back(), None);
    assert_eq!(iter.next(), None);
    assert_eq!(
        (&set).into_iter().copied().collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    assert_eq!(format!("{set:?}"), "{\"a\", \"b\", \"c\"}");
}

#[test]
fn capacity_and_reserve_avoid_allocations() {
    let alloc = Tracking::default();
    let mut set = IndexSet::<u32, _>::new_in(&alloc);
    assert_eq!(set.capacity(), 0);
    assert_eq!(alloc.allocations.get(), 0);
    set.try_reserve(100).unwrap();
    assert!(set.capacity() >= 100);
    let allocations = alloc.allocations.get();
    for i in 0..100 {
        assert_eq!(set.try_insert(i), Ok((usize::try_from(i).unwrap(), true)));
    }
    assert_eq!(alloc.allocations.get(), allocations);
    assert_eq!(set.try_reserve(usize::MAX), Err(AllocError));
    assert_eq!(set.len(), 100);
    drop(set);
    assert_eq!(alloc.live.get(), 0);

    let set = IndexSet::<u32, _>::try_with_capacity_in(100, &alloc).unwrap();
    assert!(set.is_empty());
    assert!(set.capacity() >= 100);
    drop(set);
    assert_eq!(alloc.live.get(), 0);
}

#[test]
fn allocation_failures_preserve_keys_and_duplicates_need_no_allocation() {
    for budget in 0..3 {
        let alloc = Tracking::default();
        alloc.budget.set(Some(budget));
        let mut set = IndexSet::<u32, _>::new_in(&alloc);
        let mut next = 0_u32;
        loop {
            match set.try_insert(next) {
                Ok((index, true)) => assert_eq!(index, usize::try_from(next).unwrap()),
                Err(AllocError) => break,
                other => panic!("unexpected insert result: {other:?}"),
            }
            next += 1;
        }
        assert_eq!(set.len(), usize::try_from(next).unwrap());
        assert!(!set.contains(&next));
        assert!(set.iter().copied().eq(0..next));
        assert_eq!(set.try_reserve(10_000), Err(AllocError));
        assert!(set.iter().copied().eq(0..next));
        for key in 0..next {
            assert_eq!(set.get_index_of(&key), Some(usize::try_from(key).unwrap()));
            assert_eq!(
                set.try_insert(key),
                Ok((usize::try_from(key).unwrap(), false))
            );
        }
        alloc.budget.set(None);
        assert_eq!(
            set.try_insert(next),
            Ok((usize::try_from(next).unwrap(), true))
        );
        drop(set);
        assert_eq!(alloc.live.get(), 0);
    }
}

#[test]
fn failed_capacity_construction_releases_partial_allocations() {
    for budget in 0..2 {
        let alloc = Tracking::default();
        alloc.budget.set(Some(budget));
        assert!(IndexSet::<u32, _>::try_with_capacity_in(100, &alloc).is_err());
        assert_eq!(alloc.live.get(), 0);
    }
}

#[test]
fn equivalent_lookup_accepts_a_borrowed_composite_key() {
    #[derive(Hash)]
    struct Pair<'a>(&'a str, &'a str);

    impl Equivalent<(String, String)> for Pair<'_> {
        fn equivalent(&self, key: &(String, String)) -> bool {
            self.0 == key.0 && self.1 == key.1
        }
    }

    let mut set = IndexSet::<(String, String), Global>::new_in(Global);
    assert_eq!(
        set.try_insert((String::from("service"), String::from("web"))),
        Ok((0, true))
    );
    assert_eq!(
        set.try_insert((String::from("env"), String::from("prod"))),
        Ok((1, true))
    );
    assert_eq!(set.get_index_of(&Pair("env", "prod")), Some(1));
    assert!(set.contains(&Pair("service", "web")));
    assert!(!set.contains(&Pair("env", "web")));
}

#[test]
fn seeded_hasher_supports_lookup_and_insertion_order() {
    let mut set = IndexSet::with_hasher_in(DefaultHashBuilder::with_seed(0xdead_beef), Global);
    for i in 0..300_u32 {
        assert_eq!(set.try_insert(i), Ok((usize::try_from(i).unwrap(), true)));
    }
    assert!((0..300).all(|i| set.get_index_of(&i) == usize::try_from(i).ok()));
    assert!(set.iter().copied().eq(0..300));
}
