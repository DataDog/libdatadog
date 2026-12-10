// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// These tables need a process lock, which exists only on Unix; the
// thread-only table's tests are in `thread_tests`.
#![cfg(unix)]

use super::*;
use rust_alloc::ffi::CString;
use rust_alloc::format;
use rust_alloc::string::String;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

extern crate std;

/// The process lock's directory: the OS temp directory.
fn lock_dir() -> CString {
    let dir = std::env::temp_dir();
    CString::new(dir.into_os_string().as_encoded_bytes()).unwrap()
}

/// The strings every new string table holds after `""`.
fn reserved() -> impl Iterator<Item = &'static str> {
    (0..).map_while(<str as Record>::reserved)
}

/// The index the first string a test interns gets.
fn first_free_index() -> u32 {
    1 + u32::try_from(reserved().count()).unwrap()
}

/// The arena bytes the reserved strings use.
fn reserved_arena_bytes() -> usize {
    reserved().map(|s| (2 + s.len()).next_multiple_of(2)).sum()
}

fn strings(regions: u8, arena_bytes: usize) -> MapSharedStringTable {
    let config = Config {
        regions,
        arena_bytes,
    };
    MapSharedStringTable::new(config, &lock_dir()).unwrap()
}

fn functions(regions: u8) -> MapSharedFunctionTable {
    let config = Config {
        regions,
        arena_bytes: 0,
    };
    MapSharedFunctionTable::new(config, &lock_dir()).unwrap()
}

/// Indices per 16 KiB block: 14 × (16,384 / bytes per group). Strings and
/// functions both have 4-byte buckets, so 80 bytes per group.
const STRINGS_PER_BLOCK: usize = 14 * (BLOCK_BYTES / 80);
const FUNCTIONS_PER_BLOCK: usize = 14 * (BLOCK_BYTES / 80);

#[test]
fn strings_intern_dedup_and_resolve() {
    let table = strings(2, 1 << 16);
    let first = first_free_index();
    assert_eq!(table.len(), usize_from(first));
    assert_eq!(table.capacity(), 2 * STRINGS_PER_BLOCK);
    assert_eq!(table.intern(""), Ok(StringIndex::ZERO));
    for (index, name) in (1..).zip(reserved()) {
        assert_eq!(table.intern(name), Ok(Index::new(index)));
    }
    let a = table.intern("service").unwrap();
    let b = table.intern("env").unwrap();
    assert_eq!((a.index(), b.index()), (first, first + 1));
    assert_eq!(table.intern("service"), Ok(a));
    assert_eq!(table.resolve(StringIndex::ZERO), Some(""));
    assert_eq!(table.resolve(a), Some("service"));
    assert_eq!(table.resolve(b), Some("env"));
    assert_eq!(table.resolve(Index::new(first + 2)), None);
    assert_eq!(table.len(), usize_from(first) + 2);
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
    let sealed = table
        .local()
        .header()
        .publication
        .sealed
        .load(Ordering::Relaxed);
    assert_eq!(usize_from(sealed), usize::from(regions));
    // Every region is sealed, so these are found without a lock.
    for (i, key) in keys.iter().enumerate() {
        let index = table.intern(key).unwrap();
        assert_eq!(usize_from(index.index()), first + i);
        assert_eq!(table.resolve(index), Some(key.as_str()));
    }
    assert_eq!(table.intern("one more"), Err(Error::Full));
    assert_eq!(table.len(), capacity);
}

#[test]
fn arena_errors_leave_the_table_unchanged() {
    let table = strings(1, 16 + reserved_arena_bytes());
    // "" uses 2 bytes; "abcdefg" uses 2 + 7 rounded up to 10.
    let index = table.intern("abcdefg").unwrap();
    assert_eq!(table.intern("abcde"), Err(Error::Full));
    assert_eq!(
        table.len(),
        usize::try_from(first_free_index()).unwrap() + 1
    );
    // A record that still fits: 2 + 1 rounded up = 4 bytes, ending at 16.
    let small = table.intern("x").unwrap();
    assert_eq!(table.resolve(index), Some("abcdefg"));
    assert_eq!(table.resolve(small), Some("x"));
    assert_eq!(table.intern("y"), Err(Error::Full));

    // The longest record, 2 + 65,535 bytes rounded up, needs a larger arena.
    let table = strings(1, 1 << 17);
    let long = "x".repeat(usize::from(u16::MAX) + 1);
    assert_eq!(table.intern(&long), Err(Error::InvalidInput));
    let longest = &long[1..];
    let index = table.intern(longest).unwrap();
    assert_eq!(table.resolve(index), Some(longest));
}

#[test]
fn functions_intern_inline_records() {
    let strings = strings(1, 1 << 12);
    let functions = functions(1);
    assert_eq!(functions.capacity(), FUNCTIONS_PER_BLOCK);
    assert_eq!(
        functions.intern(Function::default()),
        Ok(FunctionIndex::ZERO)
    );
    let main = Function {
        name: strings.intern("main").unwrap(),
        system_name: strings.intern("_main").unwrap(),
        filename: strings.intern("main.c").unwrap(),
    };
    let other = Function {
        name: strings.intern("other").unwrap(),
        ..main
    };
    let index = functions.intern(main).unwrap();
    assert_eq!(index.index(), 1);
    assert_eq!(functions.intern(other).map(Index::index), Ok(2));
    assert_eq!(functions.intern(main), Ok(index));
    let resolved = functions.resolve(index).unwrap();
    assert_eq!(resolved, main);
    assert_eq!(strings.resolve(resolved.filename), Some("main.c"));

    // Fill the region: inline records need no arena.
    for line in 100.. {
        let function = Function {
            name: StringIndex::new(line),
            ..main
        };
        if let Err(error) = functions.intern(function) {
            assert_eq!(error, Error::Full);
            break;
        }
    }
    assert_eq!(functions.len(), FUNCTIONS_PER_BLOCK);
    assert_eq!(functions.resolve(index), Some(main));
}

#[test]
fn config_errors() {
    let dir = lock_dir();
    let invalid = [
        Config {
            regions: 0,
            arena_bytes: 2,
        },
        Config {
            regions: 33,
            arena_bytes: 2,
        },
        Config {
            regions: 1,
            arena_bytes: 1,
        },
        Config {
            regions: 1,
            arena_bytes: MAX_ARENA_BYTES + 1,
        },
        // More indices than a u32 can name.
        Config {
            regions: 32,
            arena_bytes: 2,
        },
    ];
    for config in invalid {
        assert_eq!(
            MapSharedStringTable::new(config, &dir).unwrap_err(),
            Error::InvalidInput,
            "{config:?}"
        );
    }
    let with_arena = Config {
        regions: 1,
        arena_bytes: 2,
    };
    assert_eq!(
        MapSharedFunctionTable::new(with_arena, &dir).unwrap_err(),
        Error::InvalidInput
    );
}

#[cfg(all(unix, not(miri)))]
#[test]
fn lock_directory_errors() {
    let config = Config {
        regions: 1,
        arena_bytes: 2,
    };
    let missing = c"/nonexistent-ddprof-lock-dir";
    assert_eq!(
        MapSharedStringTable::new(config, missing).unwrap_err(),
        Error::NotFound
    );
    let long = CString::new("/".repeat(1000)).unwrap();
    assert_eq!(
        MapSharedStringTable::new(config, &long).unwrap_err(),
        Error::InvalidInput
    );
}

/// A directory this process cannot write to is a permission error, not a
/// generic lock failure. (Root can write anywhere, so the check is skipped.)
#[cfg(all(unix, not(miri)))]
#[test]
fn an_unwritable_lock_directory_is_permission_denied() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = std::env::temp_dir().join(format!("ddprof-readonly-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let path = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    let config = Config {
        regions: 1,
        arena_bytes: 2,
    };
    assert_eq!(
        MapSharedStringTable::new(config, &path).unwrap_err(),
        Error::PermissionDenied
    );
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}

#[test]
fn handles_are_counted_per_process() {
    let table = strings(1, 1 << 12);
    let index = table.intern("kept").unwrap();
    let second = table.try_clone().unwrap();
    assert_eq!(table.local().handles.load(Ordering::Relaxed), 2);
    // Dropping one handle keeps the table mapped for the other; Miri would
    // report a use after unmap otherwise.
    drop(table);
    assert_eq!(second.resolve(index), Some("kept"));
    assert_eq!(
        second.intern("more").map(Index::index),
        Ok(first_free_index() + 1)
    );

    // A raw handle owns its count until it is taken back.
    let raw = second.try_clone().unwrap().into_raw();
    assert_eq!(second.local().handles.load(Ordering::Relaxed), 2);
    // SAFETY: `raw` came from `into_raw` on a `MapSharedStringTable`, once.
    let back = unsafe { MapSharedStringTable::from_raw(raw) };
    assert_eq!(back.resolve(index), Some("kept"));
    drop(back);
    assert_eq!(second.local().handles.load(Ordering::Relaxed), 1);
}

#[test]
fn too_many_handles_is_an_error() {
    let table = strings(1, 1 << 12);
    let handles = &table.local().handles;
    handles.store(MAX_HANDLES, Ordering::Relaxed);
    assert_eq!(table.try_clone().unwrap_err(), Error::Full);
    assert_eq!(handles.load(Ordering::Relaxed), MAX_HANDLES);
    handles.store(1, Ordering::Relaxed);
}

#[test]
fn destroy_ignores_the_count() {
    let table = strings(1, 1 << 12);
    let other = table.try_clone().unwrap();
    // `other` must never be used or dropped again.
    core::mem::forget(other);
    // SAFETY: the only other handle is forgotten.
    unsafe { table.destroy() };
}

#[test]
fn an_unguarded_fork_lock_is_held_until_finished() {
    let table = strings(1, 1 << 12);
    table.prepare_fork_unguarded();
    assert_eq!(table.intern("x"), Err(Error::Busy));
    table.finish_fork();
    assert_eq!(table.intern("x").map(Index::index), Ok(first_free_index()));
}

/// Preparing a table twice, as through a profile's handle and a clone of it,
/// takes the lock once instead of waiting on itself; the first finish releases
/// it, and later ones do nothing.
#[test]
fn preparing_twice_does_not_deadlock() {
    let table = strings(1, 1 << 12);
    let clone = table.try_clone().unwrap();
    table.prepare_fork_unguarded();
    clone.prepare_fork_unguarded();
    assert_eq!(table.intern("x"), Err(Error::Busy));
    clone.finish_fork();
    assert_eq!(table.intern("x").map(Index::index), Ok(first_free_index()));
    table.finish_fork();
    // A finish without a prepare does nothing: the lock is not released under
    // another writer.
    let guard = table.prepare_fork();
    table.finish_fork();
    assert_eq!(table.intern("y"), Err(Error::Busy));
    guard.finish();
    assert!(table.intern("y").is_ok());
}

#[test]
fn a_held_thread_lock_reports_busy() {
    let table = strings(1, 1 << 12);
    let index = table.intern("known").unwrap();
    let guard = table.prepare_fork();
    assert_eq!(table.intern("new"), Err(Error::Busy));
    guard.finish();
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
                    // Each thread walks the keys from a different start.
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
    let first = first_free_index();
    assert_eq!(table.len(), usize_from(first) + count);
    let mut seen: Vec<u32> = results[0].iter().map(|index| index.index()).collect();
    seen.sort_unstable();
    assert!(
        seen.iter()
            .copied()
            .eq(first..first + u32::try_from(count).unwrap())
    );
}

/// Makes the next writer recover, as if the last one died mid-write.
fn mark_dirty<R: Record + ?Sized>(table: &MapSharedTable<R>) {
    table.local().header().dirty.0.store(1, Ordering::Release);
}

#[test]
fn recovery_rebuilds_lost_buckets_and_the_arena_cursor() {
    let table = strings(2, 1 << 12);
    let keys = ["a", "bb", "ccc", "dddd"];
    let indices: Vec<StringIndex> = keys.iter().map(|k| table.intern(k).unwrap()).collect();

    // A writer died after publishing but before writing buckets and the
    // cursor: here, every bucket of the current region is lost.
    // SAFETY: no other thread uses the table.
    let bytes = unsafe { table.local().region_mut(0) };
    HashTable::<[u32; 2]>::new(bytes).unwrap();
    table
        .local()
        .header()
        .arena_used
        .0
        .store(0, Ordering::Relaxed);
    mark_dirty(&table);

    // Without the rebuilt buckets this would add a duplicate.
    assert_eq!(table.intern("ccc"), Ok(indices[2]));
    assert_eq!(table.local().header().dirty.0.load(Ordering::Relaxed), 0);
    // Without the restored cursor this would overwrite "" and "a".
    let new = table.intern("eeeee").unwrap();
    assert_eq!(new.index(), first_free_index() + 4);
    for (key, index) in keys.iter().zip(&indices) {
        assert_eq!(table.resolve(*index), Some(*key));
    }
    assert_eq!(table.resolve(StringIndex::ZERO), Some(""));
    assert_eq!(table.resolve(new), Some("eeeee"));
}

#[test]
fn recovery_seals_a_full_region() {
    let table = functions(2);
    let first = Function {
        name: StringIndex::new(1),
        ..Function::default()
    };
    let first_index = table.intern(first).unwrap();
    for line in 2..u32::try_from(FUNCTIONS_PER_BLOCK).unwrap() {
        table
            .intern(Function {
                name: StringIndex::new(line),
                ..Function::default()
            })
            .unwrap();
    }
    let publication = &table.local().header().publication;
    assert_eq!(publication.sealed.load(Ordering::Relaxed), 1);

    // A writer died after filling region 0 but before sealing it.
    publication.sealed.store(0, Ordering::Release);
    mark_dirty(&table);

    let next = Function {
        filename: StringIndex::new(7),
        ..Function::default()
    };
    let next_index = table.intern(next).unwrap();
    assert_eq!(usize_from(next_index.index()), FUNCTIONS_PER_BLOCK);
    assert_eq!(publication.sealed.load(Ordering::Relaxed), 1);
    assert_eq!(table.intern(first), Ok(first_index));
}

#[test]
fn recovery_refuses_inconsistent_counts() {
    let table = strings(1, 1 << 12);
    let a = table.intern("a").unwrap();
    let publication = &table.local().header().publication;
    publication.count.store(u32::MAX, Ordering::Release);
    mark_dirty(&table);
    assert_eq!(table.intern("b"), Err(Error::InvalidData));
    // The mark stays set, and readers still see published indices.
    assert_eq!(table.local().header().dirty.0.load(Ordering::Relaxed), 1);
    publication.count.store(a.index() + 1, Ordering::Release);
    assert_eq!(table.resolve(a), Some("a"));
}

#[cfg(all(unix, not(miri)))]
mod fork {
    use super::*;

    /// Forks; the child runs `child` and exits with its result, without
    /// unwinding or running the test harness.
    fn in_child(table: &MapSharedStringTable, child: impl FnOnce() -> i32) -> i32 {
        let guard = table.prepare_fork();
        // SAFETY: the child only uses the table, which does not allocate,
        // and then exits immediately.
        let pid = unsafe { libc::fork() };
        guard.finish();
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let code = child();
            // SAFETY: ends the child without running the parent's cleanup.
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        // SAFETY: waits for the child just forked.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status), "child crashed: {status}");
        libc::WEXITSTATUS(status)
    }

    #[test]
    fn children_share_ids_with_the_parent() {
        let table = strings(1, 1 << 12);
        let before = table.intern("before fork").unwrap();
        let code = in_child(&table, || {
            let ok = table.intern("before fork") == Ok(before);
            match table.intern("from child") {
                Ok(index) if ok => i32::try_from(index.index()).unwrap_or(-1),
                _ => -1,
            }
        });
        let index = Index::new(u32::try_from(code).unwrap());
        assert_eq!(table.resolve(index), Some("from child"));
        assert_eq!(table.intern("from child"), Ok(index));
        assert_eq!(
            table.intern("from parent").map(Index::index),
            Ok(index.index() + 1)
        );
    }

    #[test]
    fn a_writer_that_dies_holding_the_locks_is_recovered() {
        let table = strings(1, 1 << 12);
        let index = table.intern("published").unwrap();
        in_child(&table, || {
            // Take both locks and die holding them, mid-write.
            match table.local().writer() {
                Ok(writer) => {
                    core::mem::forget(writer);
                    0
                }
                Err(_) => 1,
            }
        });
        // The kernel released the child's process lock; its mark remains.
        assert_eq!(table.local().header().dirty.0.load(Ordering::Relaxed), 1);
        assert_eq!(table.intern("published"), Ok(index));
        assert_eq!(table.local().header().dirty.0.load(Ordering::Relaxed), 0);
        assert_eq!(
            table.intern("after").map(Index::index),
            Ok(index.index() + 1)
        );
    }
}

#[test]
fn strings_with_reserved_write_their_indices() {
    let config = Config {
        regions: 1,
        arena_bytes: 1 << 12,
    };
    let reserved = ["<python function>", "<unknown file>", "<python function>"];
    let mut indices = [StringIndex::ZERO; 3];
    let table =
        MapSharedStringTable::with_reserved(config, &lock_dir(), &reserved, &mut indices).unwrap();
    for (index, value) in indices.iter().zip(reserved) {
        assert_eq!(table.resolve(*index), Some(value));
        assert_eq!(table.intern(value), Ok(*index), "already present");
    }
    assert_eq!(indices[0], indices[2], "a repeat gets the existing index");
    assert_ne!(indices[0], StringIndex::ZERO);

    // Owned strings work too.
    let owned: Vec<String> = reserved.iter().map(|s| String::from(*s)).collect();
    let mut owned_indices = [StringIndex::ZERO; 3];
    MapSharedStringTable::with_reserved(config, &lock_dir(), &owned, &mut owned_indices).unwrap();
    assert_eq!(
        owned_indices, indices,
        "indices are the same in every table"
    );
}

#[test]
fn reserved_errors_leave_zero_indices() {
    let config = Config {
        regions: 1,
        arena_bytes: 1 << 12,
    };
    let mut indices = [Index::new(7); 2];
    assert_eq!(
        MapSharedStringTable::with_reserved(config, &lock_dir(), &["only one"], &mut indices).err(),
        Some(Error::InvalidInput),
        "lengths differ"
    );
    assert_eq!(indices, [StringIndex::ZERO; 2]);

    let long = "x".repeat(usize::from(u16::MAX) + 1);
    let mut indices = [Index::new(7); 2];
    assert_eq!(
        MapSharedStringTable::with_reserved(config, &lock_dir(), &["fits", &long], &mut indices)
            .err(),
        Some(Error::InvalidInput),
        "too long"
    );
    assert_eq!(indices, [StringIndex::ZERO; 2]);
}

#[test]
fn functions_with_reserved_write_their_indices() {
    let config = Config {
        regions: 1,
        arena_bytes: 0,
    };
    let python = Function {
        name: Index::new(1),
        system_name: Index::new(1),
        filename: Index::new(2),
    };
    let native = Function {
        filename: Index::new(3),
        ..python
    };
    let mut indices = [FunctionIndex::ZERO; 2];
    let table =
        MapSharedFunctionTable::with_reserved(config, &lock_dir(), &[python, native], &mut indices)
            .unwrap();
    assert_eq!(table.resolve(indices[0]), Some(python));
    assert_eq!(table.resolve(indices[1]), Some(native));
    assert_ne!(indices[0], indices[1]);
}

/// A slice interned at once gets the indices the keys would get one at a
/// time, duplicates included, and the default `Intern` method agrees.
#[test]
fn intern_slice_matches_interning_one_at_a_time() {
    let table = strings(2, 1 << 16);
    let one = table.intern("one").unwrap();
    let keys = ["two", "one", "three", "two", ""];
    let mut out = [Index::ZERO; 5];
    table.intern_slice(&keys, &mut out).unwrap();
    for (key, index) in keys.iter().zip(out) {
        assert_eq!(table.intern(key), Ok(index), "{key}");
    }
    assert_eq!(out[1], one);
    assert_eq!(out[0], out[3]);
    assert_eq!(out[4], Index::ZERO);
    // Through the trait, as a profile sees a table.
    let mut through_trait = [Index::ZERO; 5];
    Intern::intern_slice(&&table, &keys, &mut through_trait).unwrap();
    assert_eq!(through_trait, out);
    // The slices must match in length.
    assert_eq!(
        table.intern_slice(&keys, &mut [Index::ZERO; 4]),
        Err(Error::InvalidInput)
    );
}

/// Keys in sealed regions need no lock, so a held lock fails only a slice
/// with a key that is not there yet; a full table reports `Full`.
#[test]
fn intern_slice_takes_the_lock_only_for_new_keys() {
    let table = strings(1, 1 << 20);
    let first = usize_from(first_free_index());
    let keys: Vec<String> = (first..table.capacity()).map(|i| format!("s{i}")).collect();
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut out = vec![Index::ZERO; refs.len()];
    table.intern_slice(&refs, &mut out).unwrap();
    // The one region is now full and sealed.
    let guard = table.prepare_fork();
    let mut again = vec![Index::ZERO; refs.len()];
    assert_eq!(
        table.intern_slice(&refs, &mut again),
        Ok(()),
        "sealed: no lock"
    );
    assert_eq!(again, out);
    assert_eq!(
        table.intern_slice(&["s1", "new"], &mut [Index::ZERO; 2]),
        Err(Error::Full)
    );
    guard.finish();

    let open = strings(2, 1 << 16);
    open.intern("present").unwrap();
    let guard = open.prepare_fork();
    // In the current region, even a present key needs the lock.
    assert_eq!(
        open.intern_slice(&["present", "new"], &mut [Index::ZERO; 2]),
        Err(Error::Busy)
    );
    guard.finish();
    let mut out = [Index::ZERO; 2];
    open.intern_slice(&["present", "new"], &mut out).unwrap();
    assert_eq!(open.resolve(out[1]), Some("new"));
}
