// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Encoding a profile and building the HTTP request that carries it.
//!
//! The library does no networking: it hands back a complete request (method,
//! path, headers and body), and the caller sends it with its own HTTP client,
//! adding its own credentials and entity headers. Everything the request
//! builders take is borrowed for the call only.

use crate::args::{handle, slice_arg, str_arg, try_box};
use crate::profile::ddog_prof_Profile;
use crate::status::ddog_prof_Status;
use alloc::boxed::Box;
use libdd_profiling_ng::collections::alloc::Global;
use libdd_profiling_ng::collections::vec::TryVec;
use libdd_profiling_ng::compress::Compression;
use libdd_profiling_ng::encode::{EncodeOptions, Period, Resource};
use libdd_profiling_ng::error::Error;
use libdd_profiling_ng::request::Request;

/// A UTF-8 string, not NUL-terminated. `ptr` may be null when `len` is 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Str {
    /// The first byte; may be null when `len` is 0.
    pub ptr: *const u8,
    /// The length in bytes.
    pub len: usize,
}

impl ddog_prof_Str {
    const EMPTY: Self = Self {
        ptr: core::ptr::null(),
        len: 0,
    };

    const fn of(bytes: &[u8]) -> Self {
        Self {
            ptr: bytes.as_ptr(),
            len: bytes.len(),
        }
    }
}

/// Bytes. `ptr` may be null when `len` is 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Bytes {
    /// The first byte; may be null when `len` is 0.
    pub ptr: *const u8,
    /// The length in bytes.
    pub len: usize,
}

/// A `key:value` pair.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Tag {
    /// The tag's key.
    pub key: ddog_prof_Str,
    /// The tag's value.
    pub value: ddog_prof_Str,
}

/// A sampling period: what is counted between samples, and how much.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Period {
    /// What is counted between samples, such as `cpu-time`.
    pub name: ddog_prof_Str,
    /// Its unit, such as `nanoseconds`.
    pub unit: ddog_prof_Str,
    /// How much is counted between two samples.
    pub value: i64,
}

/// What produced the profile. Empty strings and a zero process id are
/// omitted.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_Resource {
    /// The service's name.
    pub service: ddog_prof_Str,
    /// The deployment environment, such as `prod`.
    pub env: ddog_prof_Str,
    /// The service's version.
    pub version: ddog_prof_Str,
    /// The host's name.
    pub host_name: ddog_prof_Str,
    /// This process's runtime id.
    pub runtime_id: ddog_prof_Str,
    /// The language the profiled code is written in.
    pub language: ddog_prof_Str,
    /// The language runtime's name.
    pub runtime_name: ddog_prof_Str,
    /// The language runtime's version.
    pub runtime_version: ddog_prof_Str,
    /// OTLP only: `process.runtime.description`.
    pub runtime_description: ddog_prof_Str,
    /// The profiler's version.
    pub profiler_version: ddog_prof_Str,
    /// The container the process runs in, if known.
    pub container_id: ddog_prof_Str,
    /// OTLP only: `datadog.container.cgroup_inode`; 0 for none.
    pub cgroup_inode: u64,
    /// The process id; 0 for none.
    pub process_id: u32,
    /// Further tags, passed through as-is.
    pub tags: *const ddog_prof_Tag,
    /// How many tags `tags` points to.
    pub tags_len: usize,
}

/// `ddog_prof_EncodeOptions::compression`: the format chooses. For the
/// Datadog intake, zstd when built in, else gzip when built in, else none;
/// for OTLP, none.
pub const DDOG_PROF_COMPRESSION_AUTO: u32 = 0;
/// `ddog_prof_EncodeOptions::compression`: no compression.
pub const DDOG_PROF_COMPRESSION_NONE: u32 = 1;
/// `ddog_prof_EncodeOptions::compression`: gzip, if built in.
pub const DDOG_PROF_COMPRESSION_GZIP: u32 = 2;
/// `ddog_prof_EncodeOptions::compression`: zstd, if built in.
pub const DDOG_PROF_COMPRESSION_ZSTD: u32 = 3;

/// How to encode: the size limit and compression.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ddog_prof_EncodeOptions {
    /// The largest encoded (uncompressed) profile; 0 means 20 MiB.
    pub max_bytes: usize,
    /// One of the `DDOG_PROF_COMPRESSION_*` constants. One not built in
    /// fails the call with `Unsupported`.
    pub compression: u32,
}

/// A request ready to send. Read it with `ddog_prof_Request_*`, and drop it
/// with `ddog_prof_Request_drop`.
pub struct ddog_prof_Request {
    request: Request,
}

/// Optional encode options: null means the defaults.
///
/// # Safety
///
/// `options` is null or valid.
unsafe fn encode_options(
    options: *const ddog_prof_EncodeOptions,
) -> Result<(EncodeOptions, Compression), Error> {
    // SAFETY: the caller's contract.
    let Some(o) = (unsafe { handle(options) }) else {
        return if options.is_null() {
            Ok((EncodeOptions::default(), Compression::Auto))
        } else {
            Err(Error::InvalidInput)
        };
    };
    let encode = if o.max_bytes == 0 {
        EncodeOptions::default()
    } else {
        EncodeOptions {
            max_bytes: o.max_bytes,
        }
    };
    let compression = match o.compression {
        DDOG_PROF_COMPRESSION_AUTO => Compression::Auto,
        DDOG_PROF_COMPRESSION_NONE => Compression::None,
        DDOG_PROF_COMPRESSION_GZIP => Compression::Gzip,
        DDOG_PROF_COMPRESSION_ZSTD => Compression::Zstd,
        _ => return Err(Error::InvalidInput),
    };
    if !compression.is_available() {
        return Err(Error::Unsupported);
    }
    Ok((encode, compression))
}

/// A string argument.
///
/// # Safety
///
/// As [`str_arg`].
unsafe fn text<'a>(s: ddog_prof_Str) -> Result<&'a str, Error> {
    // SAFETY: the caller's contract.
    unsafe { str_arg(s.ptr, s.len) }.ok_or(Error::InvalidInput)
}

/// A slice argument.
///
/// # Safety
///
/// As [`slice_arg`].
unsafe fn items<'a, T>(ptr: *const T, len: usize) -> Result<&'a [T], Error> {
    // SAFETY: the caller's contract.
    unsafe { slice_arg(ptr, len) }.ok_or(Error::InvalidInput)
}

/// An optional period: null for none.
///
/// # Safety
///
/// `period` is null or valid, and so are its strings.
unsafe fn period<'a>(period: *const ddog_prof_Period) -> Result<Option<Period<'a>>, Error> {
    if period.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller's contract.
    let p = unsafe { handle(period) }.ok_or(Error::InvalidInput)?;
    // SAFETY: the caller's contract.
    unsafe {
        Ok(Some(Period {
            name: text(p.name)?,
            unit: text(p.unit)?,
            value: p.value,
        }))
    }
}

type Pairs<'a> = TryVec<(&'a str, &'a str), Global>;

/// Tags as string pairs.
///
/// # Safety
///
/// `tags` points to `len` valid tags.
unsafe fn pairs<'a>(tags: *const ddog_prof_Tag, len: usize) -> Result<Pairs<'a>, Error> {
    // SAFETY: the caller's contract.
    let tags = unsafe { items(tags, len)? };
    let mut out =
        TryVec::try_with_capacity_in(tags.len(), Global).map_err(|_| Error::OutOfMemory)?;
    for tag in tags {
        // SAFETY: the caller's contract.
        let pair = unsafe { (text(tag.key)?, text(tag.value)?) };
        // Capacity for every tag was reserved above.
        let _ = out.push_within_capacity(pair);
    }
    Ok(out)
}

/// The resource, with its tags already converted.
///
/// # Safety
///
/// `resource`'s strings are valid.
unsafe fn resource<'a>(
    resource: &ddog_prof_Resource,
    tags: &'a [(&'a str, &'a str)],
) -> Result<Resource<'a>, Error> {
    // SAFETY: the caller's contract.
    unsafe {
        Ok(Resource {
            service: text(resource.service)?,
            env: text(resource.env)?,
            version: text(resource.version)?,
            host_name: text(resource.host_name)?,
            runtime_id: text(resource.runtime_id)?,
            language: text(resource.language)?,
            runtime_name: text(resource.runtime_name)?,
            runtime_version: text(resource.runtime_version)?,
            runtime_description: text(resource.runtime_description)?,
            profiler_version: text(resource.profiler_version)?,
            container_id: text(resource.container_id)?,
            cgroup_inode: resource.cgroup_inode,
            process_id: resource.process_id,
            tags,
        })
    }
}

/// Boxes `request` into `out`.
///
/// # Safety
///
/// `out` is valid for a write.
unsafe fn put(
    request: Result<Request, Error>,
    out: *mut *mut ddog_prof_Request,
) -> ddog_prof_Status {
    let request = match request {
        Ok(request) => request,
        Err(e) => return e.into(),
    };
    let Ok(boxed) = try_box(ddog_prof_Request { request }) else {
        return ddog_prof_Status::OutOfMemory;
    };
    // SAFETY: the caller's contract.
    unsafe { out.write(Box::into_raw(boxed)) };
    ddog_prof_Status::Ok
}

#[cfg(feature = "pprof")]
pub use pprof::*;

#[cfg(feature = "pprof")]
mod pprof {
    use super::{
        Error, Global, Request, TryVec, ddog_prof_Bytes, ddog_prof_EncodeOptions, ddog_prof_Period,
        ddog_prof_Profile, ddog_prof_Request, ddog_prof_Resource, ddog_prof_Status, ddog_prof_Str,
        encode_options, handle, items, pairs, period, put, resource, text,
    };
    use libdd_profiling_ng::request::{self, DatadogOptions};

    /// A named attachment for the Datadog intake, such as
    /// `code-provenance.json`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct ddog_prof_Attachment {
        /// The attachment's file name, such as `code-provenance.json`.
        pub name: ddog_prof_Str,
        /// Its contents.
        pub bytes: ddog_prof_Bytes,
    }

    /// Extra inputs of a Datadog intake request. Empty strings are omitted.
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct ddog_prof_DatadogOptions {
        /// `DD-EVP-ORIGIN`: the library sending the profile.
        pub library_name: ddog_prof_Str,
        /// `DD-EVP-ORIGIN-VERSION`.
        pub library_version: ddog_prof_Str,
        /// The profiler family, such as the language.
        pub family: ddog_prof_Str,
        /// A JSON object for `event.json`'s `internal`.
        pub internal_json: ddog_prof_Str,
        /// A JSON object for `event.json`'s `info`.
        pub info_json: ddog_prof_Str,
        /// Process tags, sent in `event.json`.
        pub process_tags: ddog_prof_Str,
        /// Files sent alongside the profile.
        pub attachments: *const ddog_prof_Attachment,
        /// How many attachments `attachments` points to.
        pub attachments_len: usize,
        /// The pprof's sampling period; null for none.
        pub period: *const ddog_prof_Period,
    }

    /// Encodes the profile, which ends at `end_ns` (Unix nanoseconds), as a
    /// Datadog intake request: a multipart form with `event.json` and
    /// `profile.pprof`.
    ///
    /// `encode` (null for the defaults) sets the size limit, and its
    /// compression applies to the profile and the attachments. `*out` is set to
    /// null on failure.
    ///
    /// # Safety
    ///
    /// Every pointer argument is null or valid for its type and length, as the
    /// parameters say; each handle came from this library and has not been
    /// dropped; and a `*mut` handle is used by no other call at the same time.
    // allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
    // fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_prof_Profile_datadog_request(
        profile: *const ddog_prof_Profile,
        end_ns: i64,
        resource_ptr: *const ddog_prof_Resource,
        options: *const ddog_prof_DatadogOptions,
        encode: *const ddog_prof_EncodeOptions,
        out: *mut *mut ddog_prof_Request,
    ) -> ddog_prof_Status {
        clear_out!(out, core::ptr::null_mut());
        // SAFETY: the caller's contract.
        let request = unsafe {
            (|| {
                let (encode, compression) = encode_options(encode)?;
                let profile = handle(profile).ok_or(Error::InvalidInput)?;
                let res = handle(resource_ptr).ok_or(Error::InvalidInput)?;
                let options = handle(options).ok_or(Error::InvalidInput)?;
                let tags = pairs(res.tags, res.tags_len)?;
                let resource = resource(res, &tags)?;
                let attachments = items(options.attachments, options.attachments_len)?;
                let mut files: TryVec<(&str, &[u8]), Global> =
                    TryVec::try_with_capacity_in(attachments.len(), Global)
                        .map_err(|_| Error::OutOfMemory)?;
                for attachment in attachments {
                    let file = (
                        text(attachment.name)?,
                        items(attachment.bytes.ptr, attachment.bytes.len)?,
                    );
                    // Capacity for every attachment was reserved above.
                    let _ = files.push_within_capacity(file);
                }
                let options = DatadogOptions {
                    library_name: text(options.library_name)?,
                    library_version: text(options.library_version)?,
                    family: text(options.family)?,
                    internal_json: text(options.internal_json)?,
                    info_json: text(options.info_json)?,
                    process_tags: text(options.process_tags)?,
                    attachments: &files,
                    period: period(options.period)?,
                };
                request::datadog(
                    profile.profile(),
                    end_ns,
                    &resource,
                    &options,
                    encode,
                    compression,
                )
            })()
        };
        // SAFETY: `out` was checked writable above.
        unsafe { put(request, out) }
    }

    /// Encodes the profile as pprof alone, without the intake envelope, for a
    /// file.
    ///
    /// Read it with `ddog_prof_Request_body`; the method and path are empty
    /// and there are no headers. Compressed as `encode` says (`AUTO` as
    /// for `ddog_prof_Profile_datadog_request`). `*out` is set to null on
    /// failure.
    ///
    /// # Safety
    ///
    /// Every pointer argument is null or valid for its type and length, as the
    /// parameters say; each handle came from this library and has not been
    /// dropped; and a `*mut` handle is used by no other call at the same time.
    // allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
    // fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_prof_Profile_encode_pprof(
        profile: *const ddog_prof_Profile,
        end_ns: i64,
        period_ptr: *const ddog_prof_Period,
        encode: *const ddog_prof_EncodeOptions,
        out: *mut *mut ddog_prof_Request,
    ) -> ddog_prof_Status {
        clear_out!(out, core::ptr::null_mut());
        // SAFETY: the caller's contract.
        let request = unsafe {
            (|| {
                let (encode, compression) = encode_options(encode)?;
                let profile = handle(profile).ok_or(Error::InvalidInput)?;
                let body = libdd_profiling_ng::encode::pprof::encode(
                    profile.profile(),
                    end_ns,
                    period(period_ptr)?,
                    encode,
                )?;
                let body = libdd_profiling_ng::compress::compress(body, compression.for_pprof())?;
                Ok(Request {
                    method: "",
                    path: "",
                    headers: TryVec::new_in(Global),
                    body,
                })
            })()
        };
        // SAFETY: `out` was checked writable above.
        unsafe { put(request, out) }
    }
}

#[cfg(feature = "otel")]
pub use otel::*;

#[cfg(feature = "otel")]
mod otel {
    use super::{
        Error, Global, TryVec, ddog_prof_EncodeOptions, ddog_prof_Period, ddog_prof_Profile,
        ddog_prof_Request, ddog_prof_Resource, ddog_prof_Status, ddog_prof_Str, ddog_prof_Tag,
        encode_options, handle, items, pairs, period, put, resource, text,
    };
    use libdd_profiling_ng::encode::otlp::{OtlpSampleType, ProfileSpec, Scope};
    use libdd_profiling_ng::profile::SampleTypeIndex;
    use libdd_profiling_ng::request;

    /// `ddog_prof_OtlpProfile::sample_type`: `cpu-time`, in nanoseconds.
    pub const DDOG_PROF_OTLP_CPU_TIME: u32 = 0;
    /// `ddog_prof_OtlpProfile::sample_type`: `alloc-size`, in bytes.
    pub const DDOG_PROF_OTLP_ALLOC_SIZE: u32 = 1;
    /// `ddog_prof_OtlpProfile::sample_type`: `alloc-samples`, a count.
    pub const DDOG_PROF_OTLP_ALLOC_SAMPLES: u32 = 2;
    /// `ddog_prof_OtlpProfile::sample_type`: `heap-live-size`, in bytes.
    pub const DDOG_PROF_OTLP_HEAP_LIVE_SIZE: u32 = 3;
    /// `ddog_prof_OtlpProfile::sample_type`: `heap-live-samples`, a count.
    pub const DDOG_PROF_OTLP_HEAP_LIVE_SAMPLES: u32 = 4;

    /// The OTLP instrumentation scope: the profiler.
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct ddog_prof_Scope {
        /// The instrumentation scope's name: the profiler's.
        pub name: ddog_prof_Str,
        /// Its version.
        pub version: ddog_prof_Str,
        /// Further scope attributes.
        pub attributes: *const ddog_prof_Tag,
        /// How many attributes `attributes` points to.
        pub attributes_len: usize,
    }

    /// One OTLP profile to write: the profile's sample type at `source`, as
    /// the sanctioned `sample_type` (a `DDOG_PROF_OTLP_*` constant), with an
    /// optional period (null for none).
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct ddog_prof_OtlpProfile {
        /// The position of the profile's sample type to send.
        pub source: u32,
        /// What it is sent as: a `DDOG_PROF_OTLP_*` constant.
        pub sample_type: u32,
        /// The sampling period; null for none.
        pub period: *const ddog_prof_Period,
    }

    const fn sample_type(value: u32) -> Result<OtlpSampleType, Error> {
        Ok(match value {
            DDOG_PROF_OTLP_CPU_TIME => OtlpSampleType::CpuTime,
            DDOG_PROF_OTLP_ALLOC_SIZE => OtlpSampleType::AllocSize,
            DDOG_PROF_OTLP_ALLOC_SAMPLES => OtlpSampleType::AllocSamples,
            DDOG_PROF_OTLP_HEAP_LIVE_SIZE => OtlpSampleType::HeapLiveSize,
            DDOG_PROF_OTLP_HEAP_LIVE_SAMPLES => OtlpSampleType::HeapLiveSamples,
            _ => return Err(Error::InvalidInput),
        })
    }

    /// Encodes the profile, which ends at `end_ns` (Unix nanoseconds), as an
    /// OTLP/HTTP profiles request.
    ///
    /// The request has one OTLP profile per entry of `profiles`, and nothing
    /// else. It is compressed as `encode` says, with `Content-Encoding` set.
    /// `*out` is set to null on failure.
    ///
    /// # Safety
    ///
    /// Every pointer argument is null or valid for its type and length, as the
    /// parameters say; each handle came from this library and has not been
    /// dropped; and a `*mut` handle is used by no other call at the same time.
    // allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
    // fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_prof_Profile_otlp_request(
        profile: *const ddog_prof_Profile,
        end_ns: i64,
        resource_ptr: *const ddog_prof_Resource,
        scope: *const ddog_prof_Scope,
        profiles: *const ddog_prof_OtlpProfile,
        profiles_len: usize,
        encode: *const ddog_prof_EncodeOptions,
        out: *mut *mut ddog_prof_Request,
    ) -> ddog_prof_Status {
        clear_out!(out, core::ptr::null_mut());
        // SAFETY: the caller's contract.
        let request = unsafe {
            (|| {
                let (encode, compression) = encode_options(encode)?;
                let profile = handle(profile).ok_or(Error::InvalidInput)?;
                let res = handle(resource_ptr).ok_or(Error::InvalidInput)?;
                let scope = handle(scope).ok_or(Error::InvalidInput)?;
                let tags = pairs(res.tags, res.tags_len)?;
                let resource = resource(res, &tags)?;
                let attributes = pairs(scope.attributes, scope.attributes_len)?;
                let scope = Scope {
                    name: text(scope.name)?,
                    version: text(scope.version)?,
                    attributes: &attributes,
                };
                let profiles = items(profiles, profiles_len)?;
                let mut specs = TryVec::try_with_capacity_in(profiles.len(), Global)
                    .map_err(|_| Error::OutOfMemory)?;
                for p in profiles {
                    let spec = ProfileSpec {
                        source: SampleTypeIndex::from_index(p.source),
                        sample_type: sample_type(p.sample_type)?,
                        period: period(p.period)?,
                    };
                    // Capacity for every profile was reserved above.
                    let _ = specs.push_within_capacity(spec);
                }
                request::otlp(
                    profile.profile(),
                    end_ns,
                    &resource,
                    &scope,
                    &specs,
                    encode,
                    compression,
                )
            })()
        };
        // SAFETY: `out` was checked writable above.
        unsafe { put(request, out) }
    }
}

/// The request's method, such as `POST`.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Request_method(
    request: *const ddog_prof_Request,
    out: *mut ddog_prof_Str,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_Str::EMPTY);
    let request = check!(unsafe { handle(request) });
    // SAFETY: `out` was checked writable above.
    unsafe { out.write(ddog_prof_Str::of(request.request.method.as_bytes())) };
    ddog_prof_Status::Ok
}

/// The request's path, relative to the destination's base URL.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Request_path(
    request: *const ddog_prof_Request,
    out: *mut ddog_prof_Str,
) -> ddog_prof_Status {
    clear_out!(out, ddog_prof_Str::EMPTY);
    let request = check!(unsafe { handle(request) });
    // SAFETY: `out` was checked writable above.
    unsafe { out.write(ddog_prof_Str::of(request.request.path.as_bytes())) };
    ddog_prof_Status::Ok
}

/// How many headers the request has.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Request_header_count(
    request: *const ddog_prof_Request,
    out: *mut usize,
) -> ddog_prof_Status {
    clear_out!(out, 0);
    let request = check!(unsafe { handle(request) });
    // SAFETY: `out` was checked writable above.
    unsafe { out.write(request.request.headers.len()) };
    ddog_prof_Status::Ok
}

/// Header `index`'s name and value. They live as long as the request.
/// `NotFound` for an index past the last header.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Request_header(
    request: *const ddog_prof_Request,
    index: usize,
    name: *mut ddog_prof_Str,
    value: *mut ddog_prof_Str,
) -> ddog_prof_Status {
    clear_out!(name, ddog_prof_Str::EMPTY);
    clear_out!(value, ddog_prof_Str::EMPTY);
    let request = check!(unsafe { handle(request) });
    let Some(header) = request.request.headers.get(index) else {
        return ddog_prof_Status::NotFound;
    };
    // SAFETY: both were checked writable above.
    unsafe {
        name.write(ddog_prof_Str::of(header.name.as_bytes()));
        value.write(ddog_prof_Str::of(&header.value));
    }
    ddog_prof_Status::Ok
}

/// The request body. It lives as long as the request.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Request_body(
    request: *const ddog_prof_Request,
    out: *mut ddog_prof_Bytes,
) -> ddog_prof_Status {
    clear_out!(
        out,
        ddog_prof_Bytes {
            ptr: core::ptr::null(),
            len: 0,
        }
    );
    let request = check!(unsafe { handle(request) });
    let body = &request.request.body;
    // SAFETY: `out` was checked writable above.
    unsafe {
        out.write(ddog_prof_Bytes {
            ptr: body.as_ptr(),
            len: body.len(),
        });
    }
    ddog_prof_Status::Ok
}

/// Frees a request. Null is ignored.
///
/// # Safety
///
/// Every pointer argument is null or valid for its type and length, as the
/// parameters say; each handle came from this library and has not been dropped;
/// and a `*mut` handle is used by no other call at the same time.
// allow(ffi-panic-boundary): arguments are checked before use, nothing indexes or does
// fallible arithmetic, and allocation is fallible; the no-panic link check covers it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_prof_Request_drop(request: *mut ddog_prof_Request) {
    if !request.is_null() {
        // SAFETY: a live handle from this library, dropped once.
        drop(unsafe { Box::from_raw(request) });
    }
}
