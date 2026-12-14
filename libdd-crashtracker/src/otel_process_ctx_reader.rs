// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Read the OTel process context from the crashing process.
//!
//! The process context is published as a memory-mapped region discoverable via
//! `/proc/<pid>/maps` entries named `OTEL_CTX`. The 32-byte header contains a
//! pointer to a protobuf-encoded payload and a seqlock-style timestamp for
//! consistency.
//!
//! Because the mapping is marked `MADV_DONTFORK`, a forked collector child must
//! read it from the parent's address space. The actual memory reads go through
//! [`ProcMemReader`](crate::otel_tls_reader::ProcMemReader) which requires an
//! active ptrace relationship — so process context reading is coupled with thread
//! context collection.

use std::fs::File;
use std::io::{self, BufRead, BufReader};

use crate::otel_tls_reader::ProcMemReader;

/// The 8-byte magic signature at the start of the mapping header.
const SIGNATURE: &[u8; 8] = b"OTEL_CTX";

/// Expected version of the process context format.
const PROCESS_CTX_VERSION: u32 = 2;

/// Sentinel value for `monotonic_published_at_ns` indicating the context is
/// unpublished or being updated.
const UNPUBLISHED_OR_UPDATING: u64 = 0;

/// Size of the mapping header in bytes.
pub(crate) const HEADER_SIZE: usize = 32;

/// Find the start address of the `OTEL_CTX` mapping in `/proc/<pid>/maps`.
pub(crate) fn find_otel_mapping(pid: i32) -> io::Result<u64> {
    let path = format!("/proc/{pid}/maps");
    let file = File::open(&path)?;
    // BufReader is used here for its `lines()` iterator; the underlying reads
    // are from procfs (kernel-generated, not disk I/O).
    let reader = BufReader::new(file);

    for line in reader.lines() {
        let line = line?;
        if is_named_otel_mapping(&line)
            && let Some(addr) = parse_mapping_start(&line)
        {
            return Ok(addr);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "OTEL_CTX mapping not found in /proc maps",
    ))
}

fn parse_mapping_start(line: &str) -> Option<u64> {
    u64::from_str_radix(line.split('-').next()?, 16).ok()
}

fn is_named_otel_mapping(line: &str) -> bool {
    let Some(name) = line.split_whitespace().nth(5) else {
        return false;
    };
    matches!(
        name,
        "/memfd:OTEL_CTX" | "[anon_shmem:OTEL_CTX]" | "[anon:OTEL_CTX]"
    )
}

/// Stream the OTel process context payload as hex bytes directly to `w`,
/// reading from `/proc/<pid>/mem` through `mem` in fixed-size stack chunks.
///
/// This avoids heap allocation on the collector side. `mapping_addr` is the
/// start address of the OTEL_CTX mapping, obtained from [`find_otel_mapping`].
pub(crate) fn stream_process_context_hex(
    mem: &mut ProcMemReader,
    mapping_addr: u64,
    w: &mut impl std::io::Write,
) -> io::Result<()> {
    const TIMESTAMP_OFFSET: u64 = 16;

    // Read the timestamp first, before copying the rest of the header. The
    // header copy via /proc/<pid>/mem is not atomic: if another thread updates
    // the process context concurrently, we could observe the old payload_size
    // with the new timestamp and pointer. By capturing the timestamp in a
    // separate read and comparing it after the payload copy, we detect any
    // update that overlaps with our reads.
    let mut ts_bytes = [0u8; 8];
    mem.read_exact_at(mapping_addr + TIMESTAMP_OFFSET, &mut ts_bytes)
        .map_err(|e| io::Error::other(format!("timestamp read: {e}")))?;
    let published_at = u64::from_ne_bytes(ts_bytes);

    if published_at == UNPUBLISHED_OR_UPDATING {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "process context is currently being updated",
        ));
    }

    // Now read the full 32-byte header.
    let mut header_bytes = [0u8; HEADER_SIZE];
    mem.read_exact_at(mapping_addr, &mut header_bytes)
        .map_err(|e| io::Error::other(format!("header read: {e}")))?;

    let header = MappingHeader::from_bytes(&header_bytes);

    if header.signature != *SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid OTEL_CTX signature",
        ));
    }
    if header.version != PROCESS_CTX_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported process context version {}", header.version),
        ));
    }
    if header.payload_ptr == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process context payload pointer is null",
        ));
    }

    // Stream the payload as hex in fixed-size stack chunks.
    let payload_size = header.payload_size as usize;
    let mut remaining = payload_size;
    let mut addr = header.payload_ptr;
    let mut chunk = [0u8; 512];

    while remaining > 0 {
        let n = remaining.min(chunk.len());
        mem.read_exact_at(addr, &mut chunk[..n])
            .map_err(|e| io::Error::other(format!("payload read: {e}")))?;
        for byte in &chunk[..n] {
            write!(w, "{byte:02x}")?;
        }
        addr += n as u64;
        remaining -= n;
    }

    // Re-read the timestamp to detect torn reads (seqlock validation).
    mem.read_exact_at(mapping_addr + TIMESTAMP_OFFSET, &mut ts_bytes)
        .map_err(|e| io::Error::other(format!("seqlock re-read: {e}")))?;
    let published_at_after = u64::from_ne_bytes(ts_bytes);

    if published_at_after != published_at {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "process context changed while being read",
        ));
    }

    Ok(())
}

/// The 32-byte mapping header layout, matching the OTel process context spec.
///
/// Field offsets and total size are verified at compile time. The struct is read
/// from `/proc/<pid>/mem` via `ptr::read_unaligned`.
#[repr(C)]
struct MappingHeader {
    signature: [u8; 8],
    version: u32,
    payload_size: u32,
    monotonic_published_at_ns: u64,
    payload_ptr: u64,
}

const _: () = {
    assert!(core::mem::size_of::<MappingHeader>() == HEADER_SIZE);
    assert!(core::mem::offset_of!(MappingHeader, signature) == 0);
    assert!(core::mem::offset_of!(MappingHeader, version) == 8);
    assert!(core::mem::offset_of!(MappingHeader, payload_size) == 12);
    assert!(core::mem::offset_of!(MappingHeader, monotonic_published_at_ns) == 16);
    assert!(core::mem::offset_of!(MappingHeader, payload_ptr) == 24);
};

impl MappingHeader {
    fn from_bytes(bytes: &[u8; HEADER_SIZE]) -> Self {
        // SAFETY: MappingHeader is repr(C) with no padding, and the byte array
        // has the correct size. read_unaligned handles any alignment.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast()) }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_named_otel_mapping, parse_mapping_start};

    #[test]
    fn recognizes_exact_mapping_names() {
        assert!(is_named_otel_mapping(
            "7f000000-7f001000 rw-p 00000000 00:00 0 /memfd:OTEL_CTX"
        ));
        assert!(is_named_otel_mapping(
            "7f000000-7f001000 rw-p 00000000 00:00 0 /memfd:OTEL_CTX (deleted)"
        ));
        assert!(is_named_otel_mapping(
            "7f000000-7f001000 rw-p 00000000 00:00 0 [anon_shmem:OTEL_CTX]"
        ));
        assert!(is_named_otel_mapping(
            "7f000000-7f001000 rw-p 00000000 00:00 0 [anon:OTEL_CTX]"
        ));
        assert!(!is_named_otel_mapping(
            "7f000000-7f001000 rw-p 00000000 00:00 0 /memfd:OTEL_CTX_BACKUP"
        ));
    }

    #[test]
    fn parses_mapping_start_address() {
        assert_eq!(
            parse_mapping_start("7f000000-7f001000 rw-p 00000000 00:00 0 /memfd:OTEL_CTX"),
            Some(0x7f000000)
        );
        assert_eq!(
            parse_mapping_start("deadbeef-cafebabe rw-p 00000000 00:00 0 [anon:OTEL_CTX]"),
            Some(0xdeadbeef)
        );
    }
}
