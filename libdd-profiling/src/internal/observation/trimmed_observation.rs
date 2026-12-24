// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! This file contains the internal structures used by `ObservationMap` and
//! `TimestampedObservationMap`. See the comment on mod.rs for more explanation.

use std::mem;

/// This represents the length of a TrimmedObservation.  This is private to
/// this module, which means that only the `*Map` types can create and use
/// these.  This helps to ensure that the lengths given when we rehydrate a
/// slice are the same as when we trimmed it.
#[repr(transparent)]
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct ObservationLength(usize);

impl ObservationLength {
    pub fn eq(&self, other: usize) -> bool {
        self.0 == other
    }

    pub fn assert_eq(&self, other: usize) {
        assert_eq!(self.0, other, "Expected observation lengths to be the same");
    }

    pub const fn new(obs_len: usize) -> Self {
        Self(obs_len)
    }

    pub const fn len(&self) -> usize {
        self.0
    }
}

/// This represents a `Vec<i64>` associated with a sample
/// Since these vectors are all of the same length, there is no need to store
/// `len` and `capacity` fields over and over again for each sample.
/// Instead, just keep the pointer, and recreate the slice as needed.
///
/// # Safety
/// This panics if you attempt to create an Observation with a data vector
/// of the wrong length.
#[repr(transparent)]
pub(super) struct TrimmedObservation {
    data: *mut i64,
}

/// # Safety
/// Since [TrimmedObservation] is essentially Box<[i64]> that's been shrunk
/// down in size with no other semantic changes, and that type is [Send], then
/// so is [TrimmedObservation].
unsafe impl Send for TrimmedObservation {}

impl TrimmedObservation {
    /// Safety: the ObservationLength must have come from the same profile as the Observation
    pub unsafe fn as_mut_slice(&mut self, len: ObservationLength) -> &mut [i64] {
        unsafe { std::slice::from_raw_parts_mut(self.data, len.0) }
    }

    /// Consumes self, ensuring that the memory behind it is dropped.
    /// It is an error to drop a TrimmedObservation without consuming it first.
    /// Safety: the ObservationLength must have come from the same profile as the Observation
    pub unsafe fn consume(self, len: ObservationLength) {
        unsafe {
            drop(self.into_boxed_slice(len));
        }
    }

    /// Converts a `Vec<i64>` representing sample observations
    /// into a more memory efficient `Observation`
    /// # Safety
    /// This panics if you attempt to create an Observation with a data vector
    /// of the wrong length.
    pub fn new(v: &[i64], len: ObservationLength) -> Self {
        len.assert_eq(v.len());

        // First, convert the slice into a boxed slice so we can persist it.
        let b: Box<[i64]> = Box::from(v);
        // Get the fat pointer representing the slice out of the box.
        // At this point, we now own the memory
        // https://doc.rust-lang.org/std/boxed/struct.Box.html#method.into_raw
        let p = Box::into_raw(b);
        // Get the pointer to just the data part of the slice, throwing away
        // the length metadata.
        // At this point, we are now responsible for tracking the length
        // ourselves.
        let data = p as *mut i64;
        Self { data }
    }

    /// Safety: the ObservationLength must have come from the same profile as the Observation
    unsafe fn into_boxed_slice(mut self, len: ObservationLength) -> Box<[i64]> {
        unsafe {
            let s: &mut [i64] = std::slice::from_raw_parts_mut(
                mem::replace(&mut self.data, std::ptr::null_mut()),
                len.0,
            );
            Box::from_raw(s)
        }
    }

    /// Safety: the ObservationLength must have come from the same profile as the Observation
    #[cfg(test)]
    pub(super) unsafe fn into_vec(mut self, len: ObservationLength) -> Vec<i64> {
        unsafe {
            // We built this from a vec.  Put it back together again.
            Vec::from_raw_parts(
                mem::replace(&mut self.data, std::ptr::null_mut()),
                len.0,
                len.0,
            )
        }
    }
}

impl Drop for TrimmedObservation {
    /// Dropping a TrimmedObservation that still owns data is an error.
    /// By the time this is called, the owner of the `TrimmedObservation` should
    /// have consumed the memory using `consume()`.
    fn drop(&mut self) {
        assert_eq!(
            self.data,
            std::ptr::null_mut(),
            "Dropped TrimmedObservation that still owned data."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolero::TypeGenerator;

    #[test]
    fn as_mut_test() {
        let v = &[1, 2];
        let o = ObservationLength::new(2);
        let mut t = TrimmedObservation::new(v, o);
        unsafe {
            assert_eq!(t.as_mut_slice(o), &vec![1, 2]);
            t.as_mut_slice(o).iter_mut().for_each(|v| *v *= 2);
            assert_eq!(t.as_mut_slice(o), &vec![2, 4]);
            t.consume(o);
        }
    }

    #[test]
    fn drop_after_emptying_test() {
        let v = &[1, 2];
        let o = ObservationLength::new(2);
        let t = TrimmedObservation::new(v, o);
        unsafe {
            t.consume(o);
        }
    }

    #[test]
    #[should_panic]
    // This test has an explicit memory leak, and shows that we panic if that
    // happens
    #[cfg_attr(miri, ignore)]
    fn drop_owned_data_panics_test() {
        let v = &[1, 2];
        let o = ObservationLength::new(2);
        let _t = TrimmedObservation::new(v, o);
    }

    #[test]
    fn into_boxed_slice_test() {
        let v = &[1, 2];
        let o = ObservationLength::new(2);
        let mut t = TrimmedObservation::new(v, o);
        unsafe {
            assert_eq!(t.as_mut_slice(o), &vec![1, 2]);
            let b = t.into_boxed_slice(o);
            assert_eq!(*b, vec![1, 2]);
        }
    }

    #[test]
    fn into_vec_test() {
        let v = &[1, 2];
        let o = ObservationLength::new(2);
        let mut t = TrimmedObservation::new(v, o);
        unsafe {
            assert_eq!(t.as_mut_slice(o), &vec![1, 2]);
            let b = t.into_vec(o);
            assert_eq!(*b, vec![1, 2]);
        }
    }

    // A fuzz test for TrimmedObservation. It creates a `Vec<i64>` with length (0..=64)
    // https://github.com/camshaft/bolero/blob/f401669697ffcbe7f34cbfd09fd57b93d5df734c/lib/bolero-generator/src/alloc/mod.rs#L17
    // and the integers in it are unbounded, then it's used to create a TrimmedObservation.
    #[test]
    fn fuzz_trimmed_observation() {
        bolero::check!().with_type::<Vec<i64>>().for_each(|v| {
            let o = ObservationLength::new(v.len());
            {
                let t = TrimmedObservation::new(v, o);
                unsafe {
                    t.consume(o);
                }
            }
            {
                let t = TrimmedObservation::new(v, o);
                unsafe {
                    assert_eq!(t.into_boxed_slice(o).as_ref(), v.as_slice());
                }
            }
            {
                let t = TrimmedObservation::new(v, o);
                unsafe {
                    assert_eq!(&t.into_vec(o), v);
                }
            }
        })
    }

    #[derive(Debug, TypeGenerator)]
    enum Operation {
        Add(i64),
        Sub(i64),
        Mul(i64),
        Div(i64),
    }

    #[test]
    fn fuzz_mutations() {
        bolero::check!()
            .with_type::<(Vec<i64>, Vec<Operation>)>()
            .for_each(|(v, ops)| {
                let o = ObservationLength::new(v.len());
                let mut t = TrimmedObservation::new(v, o);

                let v = &mut v.clone();
                for op in ops {
                    let slice = unsafe { t.as_mut_slice(o) };

                    slice.iter_mut().zip(v.iter_mut()).for_each(|(a, b)| {
                        let func = match op {
                            Operation::Add(x) => Box::new(|y: i64| y.checked_add(*x))
                                as Box<dyn Fn(_) -> Option<i64>>,
                            Operation::Sub(x) => Box::new(|y: i64| y.checked_sub(*x)),
                            Operation::Mul(x) => Box::new(|y: i64| y.checked_mul(*x)),
                            Operation::Div(x) => Box::new(|y: i64| y.checked_div(*x)),
                        };
                        match (func(*a), func(*b)) {
                            (Some(c), Some(d)) => {
                                *a = c;
                                *b = d;
                                assert_eq!(a, b);
                            }
                            (None, None) => {}
                            _ => {
                                panic!("a: {a}, b: {b}");
                            }
                        }
                    });
                }

                unsafe {
                    t.consume(o);
                }
            })
    }
}

#[cfg(kani)]
mod kani_proofs {
    //! Kani proofs for `TrimmedObservation` and `ObservationLength`, for observations of up to
    //! `MAX_LEN` values, with symbolic values and lengths:
    //! 1. An observation created from any values reads them back through `as_mut_slice`, at the
    //!    address `new` stored, and after any values are written through it, reads back those; then
    //!    `into_vec` and `into_boxed_slice` return exactly the current values (length and capacity
    //!    included) in that same block, and those and `consume` free it exactly once, with the size
    //!    it was allocated with. The emptied observation then drops without panicking.
    //! 2. `new` panics for any length that differs from the number of values.
    //! 3. Dropping an observation that still owns its values panics, even when it has none.
    //! 4. `ObservationLength::eq` is `==` on the length.
    //!
    //! Kani's global allocator fails a proof that frees a block twice, or with a size other than
    //! the one it was allocated with. Run with `--cbmc-args --memory-leak-check`, so that a block
    //! that is never freed fails it too.

    use super::*;
    use crate::kani_helpers::unreachable_unless_panicked;

    /// Most values in an observation; each proof picks a symbolic length up to this. Only the
    /// length arithmetic depends on it: no values means no allocation, and three put a value
    /// between the first and the last.
    const MAX_LEN: usize = 3;
    // `#[kani::unwind(25)]` must exceed the bytes of `MAX_LEN` values: CBMC unrolls the byte
    // comparisons.
    const _: () = if MAX_LEN * size_of::<i64>() >= 25 {
        panic!("raise the unwind bound")
    };

    /// Any values, as `(values, len)`: the observation is `values[..len]`.
    fn any_values() -> ([i64; MAX_LEN], usize) {
        (kani::any(), kani::any_where(|len: &usize| *len <= MAX_LEN))
    }

    /// How `trimmed_observation_round_trips` empties the observation.
    #[derive(kani::Arbitrary)]
    enum Exit {
        Consume,
        IntoBoxedSlice,
        IntoVec,
    }

    /// Any values round-trip through an observation, written or not, by any way out, which frees
    /// the block exactly once; see the module docs.
    #[kani::proof]
    #[kani::unwind(25)]
    fn trimmed_observation_round_trips() {
        let (values, len) = any_values();
        let obs_len = ObservationLength::new(len);
        let mut observation = TrimmedObservation::new(&values[..len], obs_len);
        let data = observation.data;
        // SAFETY (all the calls below): `obs_len` is the length the observation was created with.
        let slice = unsafe { observation.as_mut_slice(obs_len) };
        assert_eq!(slice.as_ptr(), data.cast_const());
        assert!(*slice == values[..len]);
        let written = kani::any();
        let expected = if written {
            let new_values: [i64; MAX_LEN] = kani::any();
            slice.copy_from_slice(&new_values[..len]);
            new_values
        } else {
            values
        };
        assert!(*unsafe { observation.as_mut_slice(obs_len) } == expected[..len]);

        match kani::any() {
            Exit::Consume => {
                unsafe { observation.consume(obs_len) };
                kani::cover!(len > 0, "consume frees the values");
            }
            Exit::IntoBoxedSlice => {
                let boxed = unsafe { observation.into_boxed_slice(obs_len) };
                assert_eq!(boxed.as_ptr(), data.cast_const());
                assert!(*boxed == expected[..len]);
                kani::cover!(
                    written && len > 0,
                    "into_boxed_slice returns written values"
                );
            }
            Exit::IntoVec => {
                let vec = unsafe { observation.into_vec(obs_len) };
                assert_eq!(vec.as_ptr(), data.cast_const());
                assert_eq!(vec.capacity(), len);
                assert!(vec[..] == expected[..len]);
                kani::cover!(written && len > 0, "into_vec returns written values");
            }
        }
        kani::cover!(len == 0, "no values");
        kani::cover!(len == MAX_LEN, "most values");
    }

    /// `new` panics for any length other than the number of values.
    #[kani::proof]
    #[kani::should_panic]
    fn trimmed_observation_new_panics_on_wrong_length() {
        let (values, len) = any_values();
        let wrong_len = kani::any_where(|wrong_len: &usize| *wrong_len != len);
        kani::cover!(wrong_len < len, "fewer than the values");
        kani::cover!(wrong_len > len, "more than the values");
        let observation =
            TrimmedObservation::new(&values[..len], ObservationLength::new(wrong_len));
        // Not dropped: `Drop` would panic, and hide that `new` didn't.
        mem::forget(observation);
        unreachable_unless_panicked();
    }

    /// Dropping an observation that wasn't emptied panics, whether or not it has values.
    #[kani::proof]
    #[kani::should_panic]
    fn trimmed_observation_drop_panics_while_owning() {
        let (values, len) = any_values();
        let observation = TrimmedObservation::new(&values[..len], ObservationLength::new(len));
        kani::cover!(len == 0, "no values");
        kani::cover!(len > 0, "some values");
        drop(observation);
        unreachable_unless_panicked();
    }

    /// `ObservationLength::eq` compares the length, for any lengths.
    #[kani::proof]
    fn observation_length_eq_is_exact() {
        let (len, other): (usize, usize) = (kani::any(), kani::any());
        let equal = ObservationLength::new(len).eq(other);
        assert_eq!(equal, len == other);
        kani::cover!(equal, "equal");
        kani::cover!(!equal, "different");
    }
}
