// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg(target_arch = "wasm32")]

use core::cell::RefCell;
use std::collections::HashMap;

use libdd_config_core::WireDriver;

const DESCRIPTOR_LENGTH: usize = 8;
const SUCCESS: u32 = 0;
const BAD_BUFFER: u32 = 1;
const BAD_RESPONSE: u32 = 2;

struct Reactor {
    resolver: WireDriver,
    buffers: RefCell<HashMap<u32, Box<[u8]>>>,
}

thread_local! {
    static REACTOR: Reactor = Reactor {
        resolver: WireDriver::portable(),
        buffers: RefCell::new(HashMap::new()),
    };
}

#[cfg(target_os = "unknown")]
getrandom::register_custom_getrandom!(random_fill);

#[cfg(target_os = "unknown")]
fn random_fill(bytes: &mut [u8]) -> Result<(), getrandom::Error> {
    #[link(wasm_import_module = "datadog")]
    unsafe extern "C" {
        fn random_fill(destination: *mut u8, length: usize) -> i32;
    }

    // SAFETY: The destination is a live writable slice for the duration of the call.
    if unsafe { random_fill(bytes.as_mut_ptr(), bytes.len()) } == 0 {
        Ok(())
    } else {
        Err(getrandom::Error::UNSUPPORTED)
    }
}

// allow(ffi-panic-boundary): A panic in this Wasm guest traps to the host.
#[unsafe(no_mangle)]
pub extern "C" fn config_v1_alloc(length: u32) -> u32 {
    if length == 0 {
        return 0;
    }
    REACTOR.with(|reactor| {
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(length as usize).is_err() {
            return 0;
        }
        bytes.resize(length as usize, 0);
        reactor.store(bytes)
    })
}

// allow(ffi-panic-boundary): A panic in this Wasm guest traps to the host.
#[unsafe(no_mangle)]
pub extern "C" fn config_v1_resolve(input: u32, length: u32, descriptor: u32) -> u32 {
    REACTOR.with(|reactor| {
        reactor.resolve(input, length as usize, descriptor, |request| {
            reactor
                .resolver
                .request_text(request)
                .ok()
                .map(String::into_bytes)
        })
    })
}

#[cfg(target_os = "unknown")]
// allow(ffi-panic-boundary): A panic in this Wasm guest traps to the host.
#[unsafe(no_mangle)]
pub extern "C" fn config_v2_run(input: u32, length: u32, descriptor: u32) -> u32 {
    REACTOR.with(|reactor| {
        reactor.resolve(input, length as usize, descriptor, |request| {
            reactor
                .resolver
                .run_text(request, |effect| reactor.call_host(effect))
                .ok()
                .map(String::into_bytes)
        })
    })
}

// allow(ffi-panic-boundary): A panic in this Wasm guest traps to the host.
#[unsafe(no_mangle)]
pub extern "C" fn config_v1_free(pointer: u32) -> u32 {
    REACTOR.with(|reactor| {
        if reactor.buffers.borrow_mut().remove(&pointer).is_some() {
            SUCCESS
        } else {
            BAD_BUFFER
        }
    })
}

impl Reactor {
    fn store(&self, bytes: Vec<u8>) -> u32 {
        let mut bytes = bytes.into_boxed_slice();
        let pointer = bytes.as_mut_ptr() as u32;
        self.buffers.borrow_mut().insert(pointer, bytes);
        pointer
    }

    fn resolve(
        &self,
        input: u32,
        length: usize,
        descriptor: u32,
        execute: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
    ) -> u32 {
        // Keep active allocations out of the table while the host can call back into the reactor.
        let (request, mut descriptor_bytes) = {
            let mut buffers = self.buffers.borrow_mut();
            if input == descriptor
                || buffers
                    .get(&descriptor)
                    .is_none_or(|bytes| bytes.len() != DESCRIPTOR_LENGTH)
                || buffers.get(&input).is_none_or(|bytes| bytes.len() < length)
            {
                return BAD_BUFFER;
            }
            let (Some(request), Some(descriptor_bytes)) =
                (buffers.remove(&input), buffers.remove(&descriptor))
            else {
                return BAD_BUFFER;
            };
            (request, descriptor_bytes)
        };
        let response = execute(&request[..length]);
        let status = if let Some(response) = response {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "The reactor uses 32-bit linear memory"
            )]
            let length = response.len() as u32;
            let pointer = self.store(response);
            descriptor_bytes[..4].copy_from_slice(&pointer.to_le_bytes());
            descriptor_bytes[4..].copy_from_slice(&length.to_le_bytes());
            SUCCESS
        } else {
            BAD_RESPONSE
        };
        let mut buffers = self.buffers.borrow_mut();
        buffers.insert(input, request);
        buffers.insert(descriptor, descriptor_bytes);
        status
    }

    #[cfg(target_os = "unknown")]
    fn call_host(&self, effect: &[u8]) -> Option<Vec<u8>> {
        #[link(wasm_import_module = "datadog")]
        unsafe extern "C" {
            fn resolve_host(effect: *const u8, length: usize) -> u32;
        }

        // SAFETY: The effect is a live readable slice for the duration of the call.
        let pointer = unsafe { resolve_host(effect.as_ptr(), effect.len()) };
        self.buffers.borrow_mut().remove(&pointer).map(Vec::from)
    }
}
