// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::catch_panic;
use alloc::sync::Arc;
use core::ffi::c_void;
use libdd_remote_config::RemoteConfigPath;
use libdd_remote_config::file_change_tracker::FilePath;
use libdd_remote_config::file_storage::{ParseFile, RawFile};

/// Stores the contents in an `Arc`, which is shared with the caller when handing them out.
#[derive(Clone, Default)]
pub struct SharedBytesParser;

impl ParseFile for SharedBytesParser {
    type Parsed = Arc<Vec<u8>>;

    fn parse(&self, _path: &RemoteConfigPath, contents: Vec<u8>) -> Arc<Vec<u8>> {
        Arc::new(contents)
    }
}

pub type File = RawFile<Arc<Vec<u8>>>;

pub const DDOG_RC_CHANGE_UPSERT: u32 = 0;
pub const DDOG_RC_CHANGE_REMOVE: u32 = 1;

#[repr(C)]
pub struct RcChange {
    /// The version of the config; 0 for removals.
    pub version: u64,
    /// The config path, e.g. `datadog/2/ASM_DD/blocking/config`. Valid until the changes are
    /// dropped.
    pub path_ptr: *const u8,
    pub path_len: usize,
    /// The contents of an added or updated config. Valid until passing `contents_owner` to
    /// [`ddog_rc_content_drop`], independently of the changes.
    pub contents_ptr: *const u8,
    pub contents_len: usize,
    /// Null for removals.
    pub contents_owner: *mut c_void,
    /// [`DDOG_RC_CHANGE_UPSERT`] or [`DDOG_RC_CHANGE_REMOVE`].
    pub kind: u32,
}

/// The removals come first, then the added or updated configs.
#[repr(C)]
pub struct RcChanges {
    pub ptr: *const RcChange,
    pub len: usize,
    /// Owns the changes and their paths, released by [`ddog_rc_changes_drop`].
    owner: *mut c_void,
}

impl Default for RcChanges {
    fn default() -> Self {
        Self {
            ptr: core::ptr::null(),
            len: 0,
            owner: core::ptr::null_mut(),
        }
    }
}

#[derive(Default)]
pub struct ChangesBatch {
    changes: Vec<RcChange>,
    /// Keeps the paths alive.
    files: Vec<Arc<File>>,
}

impl ChangesBatch {
    pub fn push(&mut self, file: Arc<File>, upserted: bool) {
        let (kind, version, contents_ptr, contents_len, contents_owner) = if upserted {
            let contents = file.contents().clone();
            let (ptr, len) = (contents.as_ptr(), contents.len());
            let owner = Arc::into_raw(contents) as *mut c_void;
            (DDOG_RC_CHANGE_UPSERT, file.version(), ptr, len, owner)
        } else {
            (
                DDOG_RC_CHANGE_REMOVE,
                0,
                core::ptr::null(),
                0,
                core::ptr::null_mut(),
            )
        };
        let path = file.path().as_str();
        self.changes.push(RcChange {
            version,
            path_ptr: path.as_ptr(),
            path_len: path.len(),
            contents_ptr,
            contents_len,
            contents_owner,
            kind,
        });
        self.files.push(file);
    }

    pub fn into_ffi(self) -> RcChanges {
        let batch = Box::new(self);
        RcChanges {
            ptr: batch.changes.as_ptr(),
            len: batch.changes.len(),
            owner: Box::into_raw(batch).cast::<c_void>(),
        }
    }
}

/// Releases the changes, but not the contents of the configs, see [`ddog_rc_content_drop`].
///
/// # Safety
/// `changes` must come from `ddog_rc_client_fetch` and must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_rc_changes_drop(changes: RcChanges) {
    catch_panic!(
        if !changes.owner.is_null() {
            drop(unsafe { Box::from_raw(changes.owner.cast::<ChangesBatch>()) });
        },
        ()
    );
}

/// Releases the contents of a config.
///
/// # Safety
/// `owner` must be null or the `contents_owner` of a change, and must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ddog_rc_content_drop(owner: *mut c_void) {
    catch_panic!(
        if !owner.is_null() {
            drop(unsafe { Arc::from_raw(owner as *const Vec<u8>) });
        },
        ()
    );
}
