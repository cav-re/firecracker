// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The virtio-gpu device model the display device serves its queues with: a sequence of
//! control and cursor requests, config space accesses and service passes, over guest memory
//! that also comes from the input, which backing entries and transfers point into.

#![no_main]

use burrow_display::gpu::Gpu;
use burrow_display::{GuestMemory, MemoryError};
use libfuzzer_sys::fuzz_target;

const MEM_SIZE: usize = 1 << 20;

struct Memory(Vec<u8>);

impl GuestMemory for Memory {
    fn read(&self, addr: u64, buf: &mut [u8]) -> Result<(), MemoryError> {
        let start = usize::try_from(addr).map_err(|_| MemoryError)?;
        let end = start.checked_add(buf.len()).ok_or(MemoryError)?;
        buf.copy_from_slice(self.0.get(start..end).ok_or(MemoryError)?);
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&memory_len, mut rest)) = data.split_first() else {
        return;
    };
    // The first byte says how much of the input is guest memory, in 256 byte units.
    let memory_len = (usize::from(memory_len) * 256).min(rest.len());
    let mut memory = vec![0u8; MEM_SIZE];
    memory[..memory_len].copy_from_slice(&rest[..memory_len]);
    rest = &rest[memory_len..];
    let memory = Memory(memory);

    let mut gpu: Gpu = Gpu::new(1024, 768);
    let mut response = Vec::new();
    // Each operation: a kind byte, a little-endian length, then that many bytes.
    while let Some((&kind, tail)) = rest.split_first() {
        let Some((len, tail)) = tail.split_first_chunk::<2>() else {
            break;
        };
        let len = usize::from(u16::from_le_bytes(*len)).min(tail.len());
        let (body, tail) = tail.split_at(len);
        rest = tail;
        match kind % 5 {
            0 => {
                response.clear();
                gpu.process(&memory, body, &mut response);
            }
            1 => gpu.process_cursor(&memory, body),
            2 => {
                let offset = body.first().copied().map_or(0, u64::from);
                gpu.write_config(offset, body.get(1..).unwrap_or_default());
            }
            3 => {
                let offset = body.first().copied().map_or(0, u64::from);
                let mut out = vec![0u8; body.len().saturating_sub(1)];
                gpu.read_config(offset, &mut out);
            }
            _ => {
                gpu.service(&memory);
            }
        }
    }
    let _ = gpu.state();
});
