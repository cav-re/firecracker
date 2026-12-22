// Copyright 2018 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Implements a virtio block device.

pub mod device;
mod event_handler;
mod io;
mod lane;
pub mod metrics;
pub mod persist;
pub mod request;
pub mod test_utils;
mod worker;

use vm_memory::GuestMemoryError;

pub use self::device::VirtioBlock;
pub use self::request::*;
pub use crate::devices::virtio::block::CacheType;
use crate::devices::virtio::queue::FIRECRACKER_MAX_QUEUE_SIZE;

/// Sector shift for block device.
pub const SECTOR_SHIFT: u8 = 9;
/// Size of block sector.
pub const SECTOR_SIZE: u32 = (0x01_u32) << SECTOR_SHIFT;
/// The most queues a block device may have.
pub const BLOCK_MAX_QUEUES: u16 = 16;
/// The size of each of a block device's queues: twice the size of other devices' queues, so that
/// a request can carry 1 MiB in 4 KiB pages and the guest need not split a 1 MiB I/O.
pub const BLOCK_QUEUE_SIZE: u16 = 2 * FIRECRACKER_MAX_QUEUE_SIZE;
/// The most data segments a request may have, offered as `seg_max`: a request without an
/// indirect table takes a descriptor for each, one for its header and one for its status.
pub const BLOCK_SEG_MAX: u32 = BLOCK_QUEUE_SIZE as u32 - 2;
// With indirect descriptors a request takes one entry of its queue and one io_uring operation.
// The device's queues share the ring; when they have more requests in flight than it holds, the
// device waits for completions before taking more (`is_io_engine_throttled`).
/// Maximum number of io uring entries we allow in the queue.
pub const IO_URING_NUM_ENTRIES: u16 = BLOCK_QUEUE_SIZE;
/// The most sectors one discard may cover.
pub const MAX_DISCARD_SECTORS: u32 = u32::MAX;
/// The alignment, in sectors, the guest gives its discards: 4 KiB, the block size of the host
/// filesystems an image lives on, which frees whole blocks rather than zeroing parts of them.
pub const DISCARD_SECTOR_ALIGNMENT: u32 = 8;

/// Errors the block device can trigger.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum VirtioBlockError {
    /// Cannot create config
    Config,
    /// Guest gave us too few descriptors in a descriptor chain.
    DescriptorChainTooShort,
    /// Guest gave us a descriptor that was too short to use.
    DescriptorLengthTooSmall,
    /// Getting a block's metadata fails for any reason.
    GetFileMetadata(std::io::Error),
    /// Guest gave us bad memory addresses.
    GuestMemory(GuestMemoryError),
    /// The data length is invalid.
    InvalidDataLength,
    /// The requested operation would cause a seek beyond disk end.
    InvalidOffset,
    /// Guest gave us a read only descriptor that protocol says to write to.
    UnexpectedReadOnlyDescriptor,
    /// Guest gave us a write only descriptor that protocol says to read from.
    UnexpectedWriteOnlyDescriptor,
    /// Error coming from the IO engine: {0}
    FileEngine(io::BlockIoError),
    /// Error manipulating the backing file: {0} {1}
    BackingFile(std::io::Error, String),
    /// Error opening eventfd: {0}
    EventFd(std::io::Error),
    /// Error creating an interrupt: {0}
    Interrupt(std::io::Error),
    /// Error spawning a queue thread: {0}
    IoThread(std::io::Error),
    /// Error coming from the rate limiter: {0}
    RateLimiter(std::io::Error),
    /// Invalid number of queues: {0}, a block device takes 1 to 16
    NumQueues(u16),
    /// Persistence error: {0}
    Persist(crate::devices::virtio::persist::PersistError),
}
