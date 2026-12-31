// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Profiles: exclusive (`*mut`) access, owning their tables.

use crate::args::{handle, handle_mut, into_handle, slice_arg, str_arg, write_out};
use crate::function_table::ddog_prof_FunctionTable;
use crate::location_table::{ddog_prof_LocationTable, intern_location};
use crate::mapping_table::ddog_prof_MappingTable;
use crate::stack_table::{
    ddog_prof_StackTable, intern_checked, intern_function_lines, location_indices,
};
use crate::status::ddog_prof_Status;
use crate::string_table::ddog_prof_StringTable;
use crate::table::TableOps;
use crate::types::{
    DDOG_PROF_LABEL_NUM, DDOG_PROF_LABEL_STR, ddog_prof_Label, ddog_prof_Line, ddog_prof_Location,
    ddog_prof_LocationIndex, ddog_prof_Sample, ddog_prof_SampleType, ddog_prof_StackIndex,
    ddog_prof_StringIndex,
};
use alloc::boxed::Box;
use core::slice;
use libdd_profiling_ng::error::Error;
use libdd_profiling_ng::profile::{Label, LabelValue, Profile, Sample, SampleType, SampleValue};
use libdd_profiling_ng::tables::{Function, Index, Intern, Location, LocationIndex, Mapping};

/// The tables a profile holds.
type Strings = Box<dyn TableOps<str>>;
type Functions = Box<dyn TableOps<Function>>;
type Mappings = Box<dyn TableOps<Mapping>>;
type Locations = Box<dyn TableOps<Location>>;
type Stacks = Box<dyn TableOps<[LocationIndex]>>;

/// Opaque: a profile. Changes need exclusive access (`*mut`).
pub struct ddog_prof_Profile {
    profile: Profile<Strings, Functions, Mappings, Locations, Stacks>,
}

impl ddog_prof_Profile {
    /// The profile, for the encoders.
    #[cfg(any(feature = "pprof", feature = "otel"))]
    pub(crate) const fn profile(
        &self,
    ) -> &Profile<Strings, Functions, Mappings, Locations, Stacks> {
        &self.profile
    }
}

// A profile must be movable to the thread that serializes and uploads it.
// A table handle only needs to move: whether it can be shared depends on its
// kind, and is the caller's contract.
const _: fn() = || {
    const fn send<T: Send>() {}
    send::<ddog_prof_Profile>();
    send::<ddog_prof_StringTable>();
    send::<ddog_prof_FunctionTable>();
    send::<ddog_prof_MappingTable>();
    send::<ddog_prof_LocationTable>();
    send::<ddog_prof_StackTable>();
};

/// Whether `slot` points at a handle that is not null.
unsafe fn present<T>(slot: *mut *mut T) -> bool {
    // SAFETY: checked non-null and aligned first; the caller's pointer is readable.
    !slot.is_null() && slot.is_aligned() && !unsafe { slot.read() }.is_null()
}

/// Takes ownership of the handle in `slot`, leaving null there.
///
/// # Safety
///
/// `present(slot)` held, and the handle came from this library.
unsafe fn take<T>(slot: *mut *mut T) -> T {
    // SAFETY: the caller's contract.
    unsafe {
        let handle = Box::from_raw(slot.read());
        slot.write(core::ptr::null_mut());
        *handle
    }
}

// ---------------------------------------------------------------------------
// Profiles: exclusive (`*mut`) access.
// ---------------------------------------------------------------------------

/// Creates a profile that **takes ownership** of the five table handles.
///
/// Each of `*strings`, `*functions`, `*mappings`, `*locations` and `*stacks` is
/// set to NULL once the profile has it, whether or not the profile is then
/// created, and the tables are destroyed with the profile. To keep using a
/// shared table, `clone` it first and pass the clone. A local table cannot be
/// cloned, so after this call it is reached only through the profile (for
/// example `ddog_prof_Profile_intern_string`).
///
/// Bad arguments are rejected before anything is consumed.
/// `*out` is set to null on failure.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_new(
    strings: *mut *mut ddog_prof_StringTable,
    functions: *mut *mut ddog_prof_FunctionTable,
    mappings: *mut *mut ddog_prof_MappingTable,
    locations: *mut *mut ddog_prof_LocationTable,
    stacks: *mut *mut ddog_prof_StackTable,
    sample_types: *const ddog_prof_SampleType,
    sample_types_len: usize,
    start_ns: i64,
    out: *mut *mut ddog_prof_Profile,
) -> ddog_prof_Status {
    if !unsafe { write_out(out, core::ptr::null_mut()) } {
        return ddog_prof_Status::InvalidInput;
    }
    // SAFETY: the caller's contract.
    let all_present = unsafe {
        present(strings)
            && present(functions)
            && present(mappings)
            && present(locations)
            && present(stacks)
    };
    if !all_present {
        return ddog_prof_Status::InvalidInput;
    }
    if sample_types_len == 0 {
        return ddog_prof_Status::InvalidInput;
    }
    let types = check!(unsafe { slice_arg(sample_types, sample_types_len) });
    // SAFETY: the layouts are asserted equal, and every bit pattern is a valid
    // core `SampleType`.
    let used = unsafe { slice::from_raw_parts(types.as_ptr().cast::<SampleType>(), types.len()) };

    // From here the handles are consumed.
    // SAFETY: each is present, from this library, and cleared once taken.
    let (strings, functions, mappings, locations, stacks) = unsafe {
        (
            take(strings).table,
            take(functions).table,
            take(mappings).table,
            take(locations).table,
            take(stacks).table,
        )
    };
    let profile = match Profile::try_new(
        strings, functions, mappings, locations, stacks, used, start_ns,
    ) {
        Ok(p) => p,
        Err(e) => return e.into(),
    };
    let Some(handle) = into_handle(ddog_prof_Profile { profile }) else {
        return ddog_prof_Status::OutOfMemory;
    };
    unsafe { out.write(handle) };
    ddog_prof_Status::Ok
}

/// Interns a string into the profile's string table.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_intern_string(
    profile: *mut ddog_prof_Profile,
    ptr: *const u8,
    len: usize,
    out: *mut ddog_prof_StringIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_StringIndex(0));
    let profile = check!(unsafe { handle_mut(profile) });
    let s = check!(unsafe { str_arg(ptr, len) });
    match Intern::<str>::intern(&**profile.profile.strings(), s) {
        Ok(index) => {
            // SAFETY: `out` was checked writable above.
            unsafe { out.write(ddog_prof_StringIndex(index.index())) };
            ddog_prof_Status::Ok
        }
        Err(e) => e.into(),
    }
}

/// Interns a stack, a list of indices into the profile's location table leaf
/// first, into the profile's stack table.
///
/// Fails with `NotFound`, and interns nothing, if an index is not one the
/// location table handed out.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes
// or does fallible arithmetic, and allocation is fallible; the no-panic link
// check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_intern_stack(
    profile: *mut ddog_prof_Profile,
    indices: *const ddog_prof_LocationIndex,
    len: usize,
    out: *mut ddog_prof_StackIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_StackIndex(0));
    let profile = check!(unsafe { handle_mut(profile) });
    let indices = check!(unsafe { location_indices(indices, len) });
    let p = &profile.profile;
    // SAFETY: the caller's contract.
    unsafe { intern_checked(&**p.stacks(), &**p.locations(), indices, out) }
}

/// Interns a location into the profile's location table.
///
/// Fails with `NotFound`, and interns nothing, if its function or mapping is
/// not one the profile's tables handed out.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_intern_location(
    profile: *mut ddog_prof_Profile,
    location: *const ddog_prof_Location,
    out: *mut ddog_prof_LocationIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_LocationIndex(0));
    let profile = check!(unsafe { handle_mut(profile) });
    let location = check!(unsafe { handle(location) });
    // SAFETY: the caller's contract.
    let p = &profile.profile;
    // SAFETY: `out` was checked writable above.
    unsafe {
        intern_location(
            &**p.locations(),
            &**p.functions(),
            &**p.mappings(),
            location,
            out,
        )
    }
}

/// Interns a stack given as `(function, line)` pairs, leaf first, into the
/// profile's tables.
///
/// Each pair becomes a location with no mapping and no address, and the stack
/// of those is interned. Equal stacks get the same index however they were
/// passed. Fails with `NotFound`, and interns nothing, if a function is not
/// one the profile's function table handed out. On other errors, including
/// `Busy`, some or all locations may remain interned, but no stack index is
/// returned.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_intern_function_lines(
    profile: *mut ddog_prof_Profile,
    pairs: *const ddog_prof_Line,
    len: usize,
    out: *mut ddog_prof_StackIndex,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_StackIndex(0));
    let profile = check!(unsafe { handle_mut(profile) });
    let pairs = check!(unsafe { slice_arg(pairs, len) });
    let p = &profile.profile;
    // SAFETY: the caller's contract.
    unsafe {
        intern_function_lines(
            &**p.stacks(),
            &**p.locations(),
            &**p.functions(),
            pairs,
            out,
        )
    }
}

/// Waits for the profile's thread locks before `fork`.
///
/// Prepare from the thread that forks. Locks are taken in strings, functions,
/// mappings, locations, and stacks order. Do not also prepare any of these
/// tables directly or through another profile for the same fork. If preparing
/// other tables or profiles, ensure a consistent lock order across forks.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_prepare_fork(
    profile: *mut ddog_prof_Profile,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    profile.profile.strings().prepare_fork();
    profile.profile.functions().prepare_fork();
    profile.profile.mappings().prepare_fork();
    profile.profile.locations().prepare_fork();
    profile.profile.stacks().prepare_fork();
    ddog_prof_Status::Ok
}

/// Releases what `Profile_prepare_fork` took, in the parent, even if `fork`
/// failed. Call exactly once on the forking thread for the matching preparation.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_after_fork_parent(
    profile: *mut ddog_prof_Profile,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    // SAFETY: the caller owns the matching parent preparation.
    unsafe { finish_fork(profile) };
    ddog_prof_Status::Ok
}

/// Releases what `Profile_prepare_fork` took, in the child. Call exactly once
/// for the matching preparation inherited from the forking thread.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_after_fork_child(
    profile: *mut ddog_prof_Profile,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    // SAFETY: the caller inherited the matching child preparation.
    unsafe { finish_fork(profile) };
    ddog_prof_Status::Ok
}

/// # Safety
///
/// The caller owns an outstanding preparation for each table in this profile.
unsafe fn finish_fork(profile: &ddog_prof_Profile) {
    // SAFETY: the caller owns each acquisition. Release in reverse order.
    unsafe {
        profile.profile.stacks().finish_fork();
        profile.profile.locations().finish_fork();
        profile.profile.mappings().finish_fork();
        profile.profile.functions().finish_fork();
        profile.profile.strings().finish_fork();
    }
}

/// Adds a sample. Exclusive access to the profile, like every `*mut` function.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_add_sample(
    profile: *mut ddog_prof_Profile,
    sample: *const ddog_prof_Sample,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    let s = check!(unsafe { handle(sample) });
    let values = check!(unsafe { slice_arg(s.values, s.values_len) });
    let labels = check!(unsafe { slice_arg(s.labels, s.labels_len) });
    // SAFETY: the layout is asserted equal above, and every bit pattern is a
    // valid core `SampleValue`.
    let values =
        unsafe { slice::from_raw_parts(values.as_ptr().cast::<SampleValue>(), values.len()) };
    let sample = Sample {
        stack: Index::from_index(s.stack.0),
        values,
        labels: &[],
        link: s.link,
        local_root_span_id: s.local_root_span_id,
        timestamp_ns: s.timestamp_ns,
    };
    // Each label is converted as it is added, so there is no buffer to cap.
    // SAFETY: the caller's contract covers each label's string.
    let labels = labels.iter().map(|label| unsafe { core_label(label) });
    match profile.profile.add_sample_with_labels(sample, labels) {
        Ok(()) => ddog_prof_Status::Ok,
        Err(e) => e.into(),
    }
}

/// A C label as the core's.
///
/// # Safety
///
/// A string label's `string` is null or valid for `string_len` bytes.
unsafe fn core_label(label: &ddog_prof_Label) -> Result<Label<'_>, Error> {
    let value = match label.kind {
        // SAFETY: the caller's contract.
        DDOG_PROF_LABEL_STR => LabelValue::Str(
            unsafe { str_arg(label.string, label.string_len) }.ok_or(Error::InvalidInput)?,
        ),
        DDOG_PROF_LABEL_NUM => LabelValue::Num {
            value: label.num,
            unit: Index::from_index(label.unit.0),
        },
        _ => return Err(Error::InvalidInput),
    };
    Ok(Label {
        key: Index::from_index(label.key.0),
        value,
    })
}
/// Records the trace endpoint (the root span's resource, UTF-8) of a local
/// root span, for the samples that carry its id. The profile keeps its own
/// copy until the next reset.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_set_endpoint(
    profile: *mut ddog_prof_Profile,
    local_root_span_id: u64,
    ptr: *const u8,
    len: usize,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    let s = check!(unsafe { str_arg(ptr, len) });
    match profile.profile.set_endpoint(local_root_span_id, s) {
        Ok(()) => ddog_prof_Status::Ok,
        Err(e) => e.into(),
    }
}

/// Adds `count` hits of a trace endpoint (UTF-8), reported with the profile.
/// The profile keeps its own copy until the next reset.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_add_endpoint_count(
    profile: *mut ddog_prof_Profile,
    ptr: *const u8,
    len: usize,
    count: i64,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    let s = check!(unsafe { str_arg(ptr, len) });
    match profile.profile.add_endpoint_count(s, count) {
        Ok(()) => ddog_prof_Status::Ok,
        Err(e) => e.into(),
    }
}

/// Drops the samples, keeping the sample types and table handles, and starts
/// a new period.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_reset(
    profile: *mut ddog_prof_Profile,
    start_ns: i64,
) -> ddog_prof_Status {
    let profile = check!(unsafe { handle_mut(profile) });
    match profile.profile.reset(start_ns) {
        Ok(()) => ddog_prof_Status::Ok,
        Err(e) => e.into(),
    }
}

/// How many samples the profile holds: one per successful `add_sample` since
/// it was created or reset.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_sample_count(
    profile: *const ddog_prof_Profile,
    out: *mut usize,
) -> ddog_prof_Status {
    clear_out!(out, 0);
    let profile = check!(unsafe { handle(profile) });
    // SAFETY: `out` was checked writable above.
    unsafe { out.write(profile.profile.samples().count()) };
    ddog_prof_Status::Ok
}

/// Destroys the profile and its table handles. Null is ignored.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Profile_drop(profile: *mut ddog_prof_Profile) {
    if !profile.is_null() {
        drop(unsafe { Box::from_raw(profile) });
    }
}
