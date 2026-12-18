// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use core::str;
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{self, AtomicUsize};

use super::*;
use once_cell::sync::OnceCell;
use pretty_assertions::assert_eq;
use proptest::test_runner;
use test_case::test_case;

static HELLO_BYTES: OnceCell<Bytes> = OnceCell::new();

fn hello() -> Bytes {
    let bytes = HELLO_BYTES.get_or_init(|| Bytes::copy_from_slice(b"hello"));
    bytes.clone()
}

fn hello_slice(range: impl RangeBounds<usize>) -> Bytes {
    hello().slice(range)
}

#[test]
fn test_from_underlying_vec() {
    let b = Bytes::from_underlying(vec![1, 2, 3]);
    let b1 = b.clone();
    for i in b1.as_slice() {
        black_box(i);
    }
    for i in b.as_slice() {
        black_box(i);
    }
    drop(b);
    drop(b1);
}

#[test]
fn test_make_refcounted() {
    let data = vec![1, 2, 3];
    let refcounted = make_refcounted(data);
    let refcounted_clone = refcounted.clone();

    drop(refcounted);
    drop(refcounted_clone);
}

#[allow(clippy::reversed_empty_ranges)]
#[test_case(0..0, ""; "0 to 0 is empty")]
#[test_case(.., "hello"; "full range is hello")]
#[test_case(1..3, "el"; "1 to 3 is el")]
#[test_case(1..=3, "ell"; "1 to 3 inclusive is ell")]
#[test_case(..3, "hel"; "start to 3 is hel")]
#[test_case(3.., "lo"; "3 to end is lo")]
#[test_case(0..5, "hello"; "0 to 5 is hello")]
#[test_case(0.., "hello"; "0 to end is hello")]
#[test_case(0..=5, "unused" => panics "range end must not be greater than length: 6 > 5"; "0 to 5 inclusive")]
#[test_case(4..3, "unused" => panics "range start must not be greater than end: 4 > 3"; "4 to 3")]
#[test_case(3..=usize::MAX, "unused" => panics "range end overflow"; "3 to usize::MAX inclusive")]
fn test_bytes_slice_range(range: impl RangeBounds<usize>, expected: &str) {
    assert_eq!(
        str::from_utf8(hello().slice(range).as_ref()).unwrap(),
        expected
    );
}

#[test_case(hello(), b"", ""; "any empty slice is empty")]
#[test_case(hello(), &hello_slice(..), "hello"; "full range is hello")]
#[test_case(hello(), &hello_slice(2..4), "ll"; "2 to 4 is ll")]
#[test_case(hello(), &hello_slice(0..=3), "hell"; "0 to 3 inclusive is hell")]
#[test_case(hello(), &Bytes::copy_from_slice(b"hello"), "unused" => panics "out of bounds"; "some other slice")]
#[test_case(hello_slice(1..), &hello_slice(..4), "unused" => panics "out of bounds"; "partial overlap start")]
#[test_case(hello_slice(..4), &hello_slice(1..), "unused" => panics "out of bounds"; "partial overlap end")]
fn test_bytes_slice_ref(bytes: Bytes, subset: &[u8], expected: &str) {
    assert_eq!(
        str::from_utf8(bytes.slice_ref(subset).expect("out of bounds").as_ref()).unwrap(),
        expected
    );
}

// Since we want a deterministic rng for the tests, we need to use a custom test runner instead of
// the !proptest macro.
fn test_runner() -> test_runner::TestRunner {
    test_runner::TestRunner::new_with_rng(
        test_runner::Config {
            failure_persistence: None,
            ..Default::default()
        },
        test_runner::TestRng::deterministic_rng(test_runner::RngAlgorithm::ChaCha),
    )
}

#[test]
fn test_bytes_clone_is_shallow() {
    test_runner()
        .run(&".*", |s| {
            let b1: Bytes = Bytes::from(s.clone());
            let b2: Bytes = b1.clone();
            // We know the bytes come from a String, so we can compare str values for pretty diffs
            assert_eq!(str::from_utf8(&b2), str::from_utf8(&b1));
            assert_eq!(b2, b1);
            // The pointers should be the same as well
            assert_eq!(b2.as_ptr(), b1.as_ptr());
            Ok(())
        })
        .unwrap();
}

#[test]
fn test_bytes_slice_is_shallow() {
    test_runner()
        .run(&(".*", 0..1000usize, 0..100usize), |(s, first, len)| {
            let start = usize::min(first, s.len());
            let len = usize::min(len, s.len() - start);
            let end = start + len;
            let b1: Bytes = Bytes::from(s.clone());

            let b2: Bytes = b1.slice(start..end);
            if b2.is_empty() {
                assert_eq!(b2, Bytes::empty());
            } else {
                // The slice should be a subset of the original
                assert!(b2.len() <= b1.len());
                assert!(b2.as_ptr() >= b1.as_ptr());
                assert!(b2.as_ptr() <= b1.as_ptr().wrapping_add(b1.len()));
            }
            Ok(())
        })
        .unwrap();
}
#[test]
fn test_bytes_slice_ref_is_shallow() {
    test_runner()
        .run(&(".*", 0..1000usize, 0..100usize), |(s, first, len)| {
            let start = usize::min(first, s.len());
            let len = usize::min(len, s.len() - start);
            let end = start + len;
            let b1: Bytes = Bytes::from(s.clone());
            let b2: Bytes = b1.slice(start..end);
            let b3: Bytes = b1.slice_ref(&b2).unwrap();
            if b2.is_empty() {
                assert_eq!(b3, Bytes::empty());
            } else {
                // The slice should be a subset of the original
                assert!(b3.len() <= b1.len());
                assert!(b3.as_ptr() >= b1.as_ptr());
                assert!(b3.as_ptr() <= b1.as_ptr().wrapping_add(b1.len()));
            }
            Ok(())
        })
        .unwrap();
}

#[test]
#[cfg_attr(miri, ignore)]
fn test_bytes_drop_frees_underlying() {
    let underlying = CountingU8::new(vec![1, 2, 3, 4, 5].into());
    let counter = underlying.counter();
    assert_eq!(get_counter(&counter), 0);
    let b1 = Bytes::from(underlying);
    assert_eq!(get_counter(&counter), 0);
    let b2 = b1.slice(2..);
    assert_eq!(get_counter(&counter), 0);
    drop(b1);
    assert_eq!(get_counter(&counter), 0);
    drop(b2);
    assert_eq!(get_counter(&counter), 1);
}

#[cfg(feature = "serde")]
#[test]
fn test_serialization() {
    static DATA: [u8; 4] = [1, 2, 3, 4];

    // Check that Bytes are serialized as a byte array.
    let payload = rmp_serde::to_vec(&Bytes::from_static(&DATA)).unwrap();

    // Bin family byte descriptor + 1 byte len + data
    assert_eq!(payload.len(), 6);
    // 0xc4 (length is upto (2^8) -1 bytes
    assert_eq!(payload[0], 0xc4);
    // Byte encoding length
    assert_eq!(payload[1], 4);
    // data
    assert_eq!(&payload[2..], &DATA);
}

struct CountingU8 {
    inner: Box<[u8]>,
    count: Arc<AtomicUsize>,
}

impl CountingU8 {
    fn new(inner: Box<[u8]>) -> Self {
        Self {
            inner,
            count: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn counter(&self) -> Arc<AtomicUsize> {
        self.count.clone()
    }
}

impl Drop for CountingU8 {
    fn drop(&mut self) {
        self.count.fetch_add(1, atomic::Ordering::Relaxed);
    }
}

impl AsRef<[u8]> for CountingU8 {
    fn as_ref(&self) -> &[u8] {
        self.inner.as_ref()
    }
}

impl UnderlyingBytes for CountingU8 {}

fn get_counter(counter: &Arc<AtomicUsize>) -> usize {
    counter.load(atomic::Ordering::Relaxed)
}

/// Env var that switches [`clone_aborts_on_refcount_overflow`] into its child-process role.
const REFCOUNT_OVERFLOW_CHILD_ENV: &str = "LIBDD_TINYBYTES_REFCOUNT_OVERFLOW_CHILD";
/// Printed by the child once a clone at the largest allowed count has succeeded.
const REFCOUNT_AT_LIMIT_MARKER: &str = "refcount-at-limit-clone-ok";

/// Cloning a `Bytes` whose reference count already exceeds `isize::MAX` must abort the process
/// instead of letting the counter wrap (which would free the buffer while it is still borrowed).
///
/// Reaching the limit with real clones would take 2^63 iterations, so the child process writes
/// the counter directly and the parent asserts that the child was aborted.
#[test]
#[cfg_attr(miri, ignore)] // miri cannot spawn processes
fn clone_aborts_on_refcount_overflow() {
    if std::env::var_os(REFCOUNT_OVERFLOW_CHILD_ENV).is_some() {
        let b = Bytes::from_underlying(vec![1u8, 2, 3]);
        let cell = b.bytes.as_ref().expect("from_underlying is refcounted");
        // SAFETY: `from_underlying` stores a `CustomArc<Vec<u8>>` behind the cell's data
        // pointer, and it stays alive while `b` is alive.
        let rc = unsafe { &cell.data.cast::<CustomArc<Vec<u8>>>().as_ref().rc };

        // The largest count that may still be incremented: this clone must succeed.
        rc.store(isize::MAX.unsigned_abs(), atomic::Ordering::Relaxed);
        std::mem::forget(b.clone());
        eprintln!("{REFCOUNT_AT_LIMIT_MARKER}");

        // The count is now isize::MAX + 1: this clone must abort.
        std::mem::forget(b.clone());

        // Only reached if the guard is missing. Reset the count so the
        // buffer is freed normally when `b` drops.
        rc.store(1, atomic::Ordering::Relaxed);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().expect("current test exe"))
        .args([
            "--exact",
            "test::clone_aborts_on_refcount_overflow",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(REFCOUNT_OVERFLOW_CHILD_ENV, "1")
        .output()
        .expect("spawn child test process");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains(REFCOUNT_AT_LIMIT_MARKER),
        "clone at the refcount limit should succeed; child status: {:?}, stderr:\n{stderr}",
        output.status,
    );
    assert!(
        !output.status.success(),
        "clone past the refcount limit should abort; child status: {:?}, stderr:\n{stderr}",
        output.status,
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        const SIGABRT: i32 = 6;
        assert_eq!(
            output.status.signal(),
            Some(SIGABRT),
            "child should be killed by SIGABRT; stderr:\n{stderr}",
        );
    }
}
