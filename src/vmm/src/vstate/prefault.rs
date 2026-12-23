// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pre-faulting a restored guest's memory into KVM's page tables.
//!
//! A restored guest's memory may be present in the host's page tables while
//! KVM's second-level tables are empty, so the guest takes an EPT or stage-2
//! fault, a VM exit, on the first touch of every page or huge page. On a
//! large working set, and nested above all, those exits are most of the time
//! a guest takes to come back to it. `KVM_PRE_FAULT_MEMORY` (Linux 6.10)
//! builds those tables from the host's ahead of time, at the size the host
//! maps each page with.
//!
//! Only memory present in the host is pre-faulted: the rest would be mapped
//! to the zero page, or allocated, for no gain. The work is shared among the
//! vCPU threads, which issue the ioctl on their own vCPU while paused, a
//! range of at most [`CHUNK`] at a time. A kernel without the ioctl, or one
//! that refuses it for a vCPU, leaves the guest to fault as before.

use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use kvm_ioctls::VcpuFd;

use crate::arch::host_page_size;
use crate::vstate::memory::{Address, GuestMemory, GuestMemoryMmap};

/// The most one vCPU pre-faults before taking more work.
const CHUNK: u64 = 64 << 20;

/// `_IOWR(KVMIO, 0xd5, struct kvm_pre_fault_memory)`.
const KVM_PRE_FAULT_MEMORY: libc::c_ulong = 0xC040_AED5;

#[repr(C)]
#[derive(Default)]
struct KvmPreFaultMemory {
    gpa: u64,
    size: u64,
    flags: u64,
    padding: [u64; 5],
}

/// Guest-physical ranges left to pre-fault, shared by the vCPU threads.
#[derive(Debug)]
pub struct PreFault {
    ranges: Mutex<Vec<(u64, u64)>>,
    /// Set once a vCPU finds the kernel cannot do it, so the rest stop.
    is_refused: AtomicBool,
}

impl PreFault {
    /// The guest memory present in the host, as guest-physical ranges.
    pub fn present(memory: &GuestMemoryMmap) -> Self {
        let page = host_page_size() as u64;
        let mut ranges = Vec::new();
        for region in memory.iter() {
            for slot in region.plugged_slots() {
                let (addr, len) = (slot.slice.ptr_guard_mut().as_ptr(), slot.slice.len());
                let mut present = vec![0u8; len.div_ceil(page as usize)];
                // SAFETY: `addr` and `len` describe this slot's mapping, and
                // `present` holds a byte for each of its pages.
                if unsafe { libc::mincore(addr.cast(), len, present.as_mut_ptr()) } != 0 {
                    continue;
                }
                let base = slot.guest_addr.raw_value();
                let mut page_index = 0;
                while page_index < present.len() {
                    if present[page_index] & 1 == 0 {
                        page_index += 1;
                        continue;
                    }
                    let start = page_index;
                    while page_index < present.len() && present[page_index] & 1 != 0 {
                        page_index += 1;
                    }
                    let (mut at, end) =
                        (base + start as u64 * page, base + page_index as u64 * page);
                    while at < end {
                        let to = (at + CHUNK).min(end);
                        ranges.push((at, to - at));
                        at = to;
                    }
                }
            }
        }
        // Taken from the end, so reversed to go in address order.
        ranges.reverse();
        Self {
            ranges: Mutex::new(ranges),
            is_refused: AtomicBool::new(false),
        }
    }

    /// The bytes left to pre-fault.
    pub fn pending(&self) -> u64 {
        self.ranges
            .lock()
            .expect("Poisoned lock")
            .iter()
            .map(|(_, size)| size)
            .sum()
    }

    /// Pre-faults ranges through `fd` until none are left, returning how
    /// many bytes it mapped. Fails with the kernel's refusal, which stops
    /// every vCPU doing it.
    pub fn run(&self, fd: &VcpuFd) -> std::io::Result<u64> {
        let mut done = 0;
        loop {
            if self.is_refused.load(Ordering::Relaxed) {
                return Ok(done);
            }
            let Some((gpa, size)) = self.ranges.lock().expect("Poisoned lock").pop() else {
                return Ok(done);
            };
            let mut range = KvmPreFaultMemory {
                gpa,
                size,
                ..Default::default()
            };
            while range.size > 0 {
                // SAFETY: `fd` is a vCPU and `range` matches
                // `struct kvm_pre_fault_memory`, which the kernel updates to
                // what is left.
                let ret =
                    unsafe { libc::ioctl(fd.as_raw_fd(), KVM_PRE_FAULT_MEMORY as _, &mut range) };
                if ret >= 0 {
                    continue;
                }
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EINTR | libc::EAGAIN) => continue,
                    // Not in a memslot: skipped, the rest is still worth it.
                    Some(libc::ENOENT) => break,
                    _ => {
                        self.is_refused.store(true, Ordering::Relaxed);
                        return Err(err);
                    }
                }
            }
            done += size - range.size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ioctl_number_and_struct_match_the_kernel_abi() {
        assert_eq!(std::mem::size_of::<KvmPreFaultMemory>(), 64);
        assert_eq!(
            KVM_PRE_FAULT_MEMORY,
            (3 << 30) | (64 << 16) | (0xAE << 8) | 0xD5
        );
    }
}
