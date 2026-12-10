// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Tests of [`ThreadTable`]. It needs no lock directory and runs on every
//! platform.

use super::*;
use rust_alloc::format;
use rust_alloc::string::String;
use rust_alloc::vec::Vec;

extern crate std;

/// The strings every new string table holds after `""`.
fn reserved() -> impl Iterator<Item = &'static str> {
    (0..).map_while(<str as Record>::reserved)
}

/// The index the first string a test interns gets.
fn first_free_index() -> u32 {
    1 + u32::try_from(reserved().count()).unwrap()
}

fn strings(regions: u8, arena_bytes: usize) -> ThreadStringTable {
    ThreadStringTable::new(Config {
        regions,
        arena_bytes,
    })
    .unwrap()
}

fn functions(regions: u8) -> ThreadFunctionTable {
    ThreadFunctionTable::new(Config {
        regions,
        arena_bytes: 0,
    })
    .unwrap()
}

/// Indices per 16 KiB block: 14 × (16,384 / bytes per group): a 4-byte bucket, so
/// 80 bytes per group.
const STRINGS_PER_BLOCK: usize = 14 * (BLOCK_BYTES / 80);

#[test]
fn strings_intern_dedup_and_resolve() {
    let table = strings(2, 1 << 16);
    let first = first_free_index();
    assert_eq!(table.len(), usize_from(first));
    assert_eq!(table.capacity(), 2 * STRINGS_PER_BLOCK);
    assert_eq!(table.intern(""), Ok(StringIndex::ZERO));
    let a = table.intern("service").unwrap();
    let b = table.intern("env").unwrap();
    assert_eq!((a.index(), b.index()), (first, first + 1));
    assert_eq!(table.intern("service"), Ok(a));
    assert_eq!(table.resolve(StringIndex::ZERO), Some(""));
    assert_eq!(table.resolve(a), Some("service"));
    assert_eq!(table.resolve(b), Some("env"));
    assert_eq!(table.resolve(Index::new(first + 2)), None);
}

#[test]
fn strings_fill_every_region_then_report_full() {
    // Blocks 1 + 1 + 2; one region under Miri, which is slow.
    let regions = if cfg!(miri) { 1 } else { 3 };
    let table = strings(regions, 1 << 20);
    let capacity = table.capacity();
    let first = usize_from(first_free_index());
    let keys: Vec<String> = (first..capacity).map(|i| format!("s{i}")).collect();
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(
            table.intern(key).map(|index| usize_from(index.index())),
            Ok(first + i)
        );
    }
    assert_eq!(table.len(), capacity);
    assert_eq!(table.intern("one too many"), Err(Error::Full));
    // Everything, in every region, still resolves and dedups.
    for (i, key) in keys.iter().enumerate() {
        let index = Index::new(u32::try_from(first + i).unwrap());
        assert_eq!(table.resolve(index), Some(key.as_str()));
        assert_eq!(table.intern(key), Ok(index));
    }
}

#[test]
fn functions_intern_inline_records() {
    let table = functions(1);
    assert_eq!(table.intern(Function::ZERO), Ok(Index::ZERO));
    let f = Function {
        name: Index::new(1),
        system_name: Index::new(2),
        filename: Index::new(3),
    };
    let index = table.intern(f).unwrap();
    assert_eq!(table.intern(f), Ok(index));
    assert_eq!(table.resolve(index), Some(f));
    let g = Function {
        name: Index::new(4),
        ..f
    };
    assert_ne!(table.intern(g).unwrap(), index);
}

/// No table can be configured with enough regions to reach 2^28 indices, for either
/// kind of storage, however the regions are counted.
fn plans_stay_below_28_bits<S: Storage>(arena_bytes: usize) {
    let page = 4096;
    let most = regions::max_regions::<S::Bucket>();
    let regions = |n: usize| Config {
        regions: u8::try_from(n).unwrap(),
        arena_bytes,
    };
    for n in 1..=most {
        let plan = Plan::new::<S>(regions(n), page).unwrap();
        assert!(usize_from(plan.max_indices) <= MAX_INDICES, "{n} regions");
        // The last region ends exactly at the index count, below 2^INDEX_BITS.
        let last = plan.regions[n - 1];
        assert_eq!(last.end_index(), plan.max_indices);
        assert!(plan.max_indices < 1 << INDEX_BITS);
    }
    // One more region is refused.
    assert!(matches!(
        Plan::new::<S>(regions(most + 1), page),
        Err(Error::InvalidInput)
    ));
}

#[test]
fn region_plans_never_pass_28_bits() {
    plans_stay_below_28_bits::<Arena>(1 << 12);
    plans_stay_below_28_bits::<Inline<Function>>(0);
}

#[cfg_attr(
    miri,
    ignore = "every config fails validation before any memory is reserved"
)]
#[test]
fn config_errors() {
    let config = |regions, arena_bytes| Config {
        regions,
        arena_bytes,
    };
    assert_eq!(
        ThreadStringTable::new(config(0, 1 << 12)).unwrap_err(),
        Error::InvalidInput
    );
    assert_eq!(
        ThreadStringTable::new(config(1, 0)).unwrap_err(),
        Error::InvalidInput
    );
    assert_eq!(
        ThreadStringTable::new(config(u8::MAX, 1 << 12)).unwrap_err(),
        Error::InvalidInput
    );
    // Function tables have no arena.
    assert_eq!(
        ThreadFunctionTable::new(config(1, 1)).unwrap_err(),
        Error::InvalidInput
    );
}

#[test]
fn handles_are_counted_per_process() {
    let table = strings(1, 1 << 12);
    let index = table.intern("kept").unwrap();
    let second = table.try_clone().unwrap();
    assert_eq!(table.local().handles.load(Ordering::Relaxed), 2);
    // Dropping one handle keeps the table mapped for the other.
    drop(table);
    assert_eq!(second.resolve(index), Some("kept"));

    let raw = second.try_clone().unwrap().into_raw();
    assert_eq!(second.local().handles.load(Ordering::Relaxed), 2);
    // SAFETY: `raw` came from `into_raw` on a `ThreadStringTable`, once.
    let back = unsafe { ThreadStringTable::from_raw(raw) };
    assert_eq!(back.resolve(index), Some("kept"));
    drop(back);
    assert_eq!(second.local().handles.load(Ordering::Relaxed), 1);
}

#[test]
fn a_held_thread_lock_reports_busy() {
    let table = strings(1, 1 << 12);
    let index = table.intern("known").unwrap();
    let guard = table.local().thread_lock.try_lock().unwrap();
    // A hit in a sealed region needs no lock; a new key needs the writer lock.
    assert_eq!(table.intern("new"), Err(Error::Busy));
    drop(guard);
    assert_eq!(
        table.intern("new").map(Index::index),
        Ok(first_free_index() + 1)
    );
    assert_eq!(table.intern("known"), Ok(index));
}

#[test]
fn threads_agree_on_indices() {
    use std::thread;

    let threads = 4;
    let count = if cfg!(miri) { 40 } else { 2000 };
    let table = strings(2, 1 << 16);
    let keys: Vec<String> = (0..count).map(|i| format!("key-{i}")).collect();

    let intern = |key: &str| loop {
        match table.intern(key) {
            Err(Error::Busy) => thread::yield_now(),
            other => break other.unwrap(),
        }
    };
    let results: Vec<Vec<StringIndex>> = thread::scope(|scope| {
        #[allow(
            clippy::needless_collect,
            reason = "every thread must start before any is joined"
        )]
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let (keys, intern, table) = (&keys, &intern, &table);
                scope.spawn(move || {
                    let mut indices = Vec::new();
                    indices.resize(count, StringIndex::ZERO);
                    for i in 0..count {
                        let k = (i + t * count / threads) % count;
                        indices[k] = intern(&keys[k]);
                        assert_eq!(table.resolve(indices[k]), Some(keys[k].as_str()));
                    }
                    indices
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    for indices in &results[1..] {
        assert_eq!(indices, &results[0]);
    }
    assert_eq!(table.len(), usize_from(first_free_index()) + count);
}

#[test]
fn strings_with_reserved_write_their_indices() {
    let mut indices = [StringIndex::ZERO; 2];
    let table = ThreadStringTable::with_reserved(
        Config {
            regions: 1,
            arena_bytes: 1 << 12,
        },
        &["<unknown>", "<truncated>"],
        &mut indices,
    )
    .unwrap();
    assert_eq!(table.resolve(indices[0]), Some("<unknown>"));
    assert_eq!(table.resolve(indices[1]), Some("<truncated>"));
    assert_ne!(indices[0], indices[1]);
    // The slices must match in length.
    let mut one = [StringIndex::ZERO; 1];
    assert_eq!(
        ThreadStringTable::with_reserved(
            Config {
                regions: 1,
                arena_bytes: 1 << 12,
            },
            &["a", "b"],
            &mut one,
        )
        .unwrap_err(),
        Error::InvalidInput
    );
}

/// A forked child gets a copy of a thread-only table, not a view of the
/// parent's: that is why the type is not for use across `fork`.
#[cfg(all(unix, not(miri)))]
#[test]
fn a_forked_child_gets_a_copy() {
    let table = strings(1, 1 << 12);
    let before = table.intern("before fork").unwrap();
    // SAFETY: the child only uses the table, which does not allocate, and
    // then exits immediately. No other thread holds its lock.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let ok = table.intern("before fork") == Ok(before) && table.intern("child only").is_ok();
        // SAFETY: ends the child without running the parent's cleanup.
        unsafe { libc::_exit(i32::from(!ok)) };
    }
    let mut status = 0;
    // SAFETY: waits for the child just forked.
    assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    // The child's insert went to its own copy.
    assert_eq!(table.len(), usize_from(first_free_index()) + 1);
    assert_eq!(
        table.intern("child only").map(Index::index),
        Ok(first_free_index() + 1)
    );
}

/// Preparing a thread table for `fork` holds its thread lock, as for the
/// fork-safe kind: new keys wait (`Busy`) until it is finished, and preparing
/// twice takes it once.
#[cfg(unix)]
#[test]
fn preparing_for_fork_holds_the_thread_lock() {
    let table = strings(2, 1 << 12);
    table.prepare_fork_unguarded();
    table.prepare_fork_unguarded();
    assert_eq!(table.intern("x"), Err(Error::Busy));
    table.finish_fork();
    assert_eq!(table.intern("x").map(Index::index), Ok(first_free_index()));
    // A finish without a prepare does nothing.
    let guard = table.prepare_fork();
    table.finish_fork();
    assert_eq!(table.intern("y"), Err(Error::Busy));
    guard.finish();
    assert!(table.intern("y").is_ok());
}

/// The child of a fork taken with the lock held gets the lock held too, and
/// finishing releases it there: the child's copy is usable.
#[cfg(all(unix, not(miri)))]
#[test]
fn a_child_forked_with_the_lock_prepared_can_write() {
    let table = strings(2, 1 << 12);
    let before = table.intern("before fork").unwrap();
    table.prepare_fork_unguarded();
    // SAFETY: the child only uses the table, which does not allocate, and
    // then exits immediately.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let held = table.intern("child only") == Err(Error::Busy);
        table.finish_fork();
        let ok =
            held && table.intern("before fork") == Ok(before) && table.intern("child only").is_ok();
        // SAFETY: ends the child without running the parent's cleanup.
        unsafe { libc::_exit(i32::from(!ok)) };
    }
    table.finish_fork();
    let mut status = 0;
    // SAFETY: waits for the child just forked.
    assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    assert!(table.intern("parent").is_ok());
}
