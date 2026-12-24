// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The virtio-block device as a guest drives it: up to four request queues whose rings,
//! descriptor chains, indirect tables and requests (reads, writes, flushes, discards and
//! serial requests) all come from the input.

#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use vmm::devices::virtio::block::virtio::test_utils::set_queue;
use vmm::devices::virtio::block::virtio::device::{FileEngineType, VirtioBlockConfig};
use vmm::devices::virtio::block::virtio::{CacheType, VirtioBlock};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::queue::Queue;
use vmm::devices::virtio::test_utils::default_interrupt;
use vmm::test_utils::single_region_mem;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm_sys_util::tempfile::TempFile;

const MEM_SIZE: usize = 0x10000;
/// Each queue's rings: the descriptor table, then the available and used rings a page apart.
const QUEUE_SPAN: u64 = 0x3000;
const DISK_SIZE: u64 = 0x10000;

fn disk() -> &'static str {
    static DISK: OnceLock<TempFile> = OnceLock::new();
    DISK.get_or_init(|| {
        let file = TempFile::new().unwrap();
        file.as_file().set_len(DISK_SIZE).unwrap();
        file
    })
    .as_path()
    .to_str()
    .unwrap()
}

fuzz_target!(|data: &[u8]| {
    let Some((header, contents)) = data.split_first_chunk::<4>() else {
        return;
    };
    let num_queues = u16::from(header[0] % 4) + 1;
    let size = 1u16 << (header[1] % 8 + 1);
    let mem = single_region_mem(MEM_SIZE);
    let len = contents.len().min(MEM_SIZE);
    mem.write_slice(&contents[..len], GuestAddress(0)).unwrap();

    let config = VirtioBlockConfig {
        drive_id: "fuzz".to_string(),
        partuuid: None,
        is_root_device: false,
        cache_type: match header[3] & 1 {
            0 => CacheType::Unsafe,
            _ => CacheType::Writeback,
        },
        is_read_only: header[3] & 2 != 0,
        path_on_host: disk().to_string(),
        rate_limiter: None,
        file_engine_type: FileEngineType::Sync,
        num_queues: Some(num_queues),
        poll_us: None,
    };
    let mut block = VirtioBlock::new(config).unwrap();
    // Indirect descriptors and event indices are what the input chooses; the rest is acked.
    let optional = (1u64 << 28) | (1u64 << 29);
    let chosen = (u64::from(header[2]) & 3) << 28;
    block.set_acked_features(block.avail_features() & (!optional | chosen));
    for index in 0..usize::from(num_queues) {
        let base = QUEUE_SPAN * index as u64;
        let mut queue = Queue::new(size);
        queue.size = size;
        queue.ready = true;
        queue.desc_table_address = GuestAddress(base);
        queue.avail_ring_address = GuestAddress(base + 0x1000);
        queue.used_ring_address = GuestAddress(base + 0x2000);
        set_queue(&mut block, index, queue);
    }
    if block.activate(mem, default_interrupt()).is_err() {
        return;
    }
    for _ in 0..2 {
        for index in 0..usize::from(num_queues) {
            let _ = block.process_queue(index);
        }
    }
});
