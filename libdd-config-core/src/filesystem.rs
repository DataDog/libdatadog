// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use std::fs::read;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub fn read(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    read_limited(path, i32::MAX as usize)
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub fn read_limited(path: &std::path::Path, maximum: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};

    #[link(wasm_import_module = "datadog")]
    unsafe extern "C" {
        fn read_file(path: *const u8, length: usize, maximum: usize) -> i32;
        fn copy_file(destination: *mut u8, length: usize) -> i32;
    }

    let path = path.to_str().ok_or(ErrorKind::InvalidInput)?;
    // SAFETY: The path is a live UTF-8 slice for the duration of the call.
    let length = match unsafe { read_file(path.as_ptr(), path.len(), maximum) } {
        -1 => return Err(ErrorKind::NotFound.into()),
        -2 => return Err(ErrorKind::PermissionDenied.into()),
        -4 => return Err(ErrorKind::FileTooLarge.into()),
        result if result < 0 => return Err(Error::other("configuration file read failed")),
        0 => return Ok(Vec::new()),
        result => usize::try_from(result).map_err(Error::other)?,
    };
    if length > maximum {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let mut contents = Vec::new();
    contents.try_reserve_exact(length).map_err(Error::other)?;
    contents.resize(length, 0);
    // SAFETY: The destination is initialized, writable, and exactly length bytes long.
    if unsafe { copy_file(contents.as_mut_ptr(), length) } != 0 {
        return Err(Error::other("configuration file copy failed"));
    }
    Ok(contents)
}
