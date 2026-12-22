// Copyright 2021 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Debug;
use std::fs::File;
use std::os::fd::RawFd;
use std::os::unix::io::AsRawFd;

use vm_memory::GuestMemoryError;
use vmm_sys_util::eventfd::EventFd;

use super::{DiskFiles, RequestError, Transfer};
use crate::devices::virtio::block::virtio::{IO_URING_NUM_ENTRIES, PendingRequest};
use crate::io_uring::operation::{Cqe, FixedFd, OpCode, Operation};
use crate::io_uring::restriction::Restriction;
use crate::io_uring::{IoUring, IoUringError};
use crate::logger::log_dev_preview_warning;
use crate::vstate::memory::GuestMemoryMmap;

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum AsyncIoError {
    /// IO: {0}
    IO(std::io::Error),
    /// IoUring: {0}
    IoUring(IoUringError),
    /// Submit: {0}
    Submit(std::io::Error),
    /// SyncAll: {0}
    SyncAll(std::io::Error),
    /// EventFd: {0}
    EventFd(std::io::Error),
    /// GuestMemory: {0}
    GuestMemory(GuestMemoryError),
}

#[derive(Debug)]
pub struct AsyncFileEngine {
    files: DiskFiles,
    ring: IoUring<WrappedRequest>,
    completion_evt: EventFd,
}

/// A request in flight. A read keeps its transfer, to mark the guest memory it wrote dirty;
/// every transfer keeps its iovecs here until it completes.
#[derive(Debug)]
pub struct WrappedRequest {
    transfer: Option<Transfer>,
    is_read: bool,
    req: PendingRequest,
}

impl WrappedRequest {
    fn mark_dirty_mem_and_unwrap(self, mem: &GuestMemoryMmap) -> PendingRequest {
        if let (true, Some(transfer)) = (self.is_read, &self.transfer) {
            transfer.mark_dirty(mem);
        }
        self.req
    }
}

/// The fixed file index of the buffered handle.
const BUFFERED: FixedFd = 0;
/// The fixed file index of the `O_DIRECT` handle, when there is one.
const DIRECT: FixedFd = 1;

impl AsyncFileEngine {
    fn new_ring(
        files: &DiskFiles,
        completion_fd: RawFd,
    ) -> Result<IoUring<WrappedRequest>, IoUringError> {
        let mut registered = vec![&files.buffered];
        registered.extend(files.direct.as_ref());
        IoUring::new(
            u32::from(IO_URING_NUM_ENTRIES),
            registered,
            vec![
                // Make sure we only allow operations on pre-registered fds.
                Restriction::RequireFixedFds,
                // Allowlist of opcodes.
                Restriction::AllowOpCode(OpCode::Readv),
                Restriction::AllowOpCode(OpCode::Writev),
                Restriction::AllowOpCode(OpCode::Fsync),
                Restriction::AllowOpCode(OpCode::Fallocate),
            ],
            Some(completion_fd),
        )
    }

    pub fn from_files(files: DiskFiles) -> Result<AsyncFileEngine, AsyncIoError> {
        log_dev_preview_warning("Async file IO", Option::None);

        let completion_evt = EventFd::new(libc::EFD_NONBLOCK).map_err(AsyncIoError::EventFd)?;
        let ring =
            Self::new_ring(&files, completion_evt.as_raw_fd()).map_err(AsyncIoError::IoUring)?;

        Ok(AsyncFileEngine {
            files,
            ring,
            completion_evt,
        })
    }

    pub fn update_files(&mut self, files: DiskFiles) -> Result<(), AsyncIoError> {
        let ring = Self::new_ring(&files, self.completion_evt.as_raw_fd())
            .map_err(AsyncIoError::IoUring)?;

        self.files = files;
        self.ring = ring;
        Ok(())
    }

    #[cfg(test)]
    pub fn file(&self) -> &File {
        &self.files.buffered
    }

    pub fn files(&self) -> &DiskFiles {
        &self.files
    }

    pub fn completion_evt(&self) -> &EventFd {
        &self.completion_evt
    }

    fn fd_for(&self, transfer: &Transfer) -> FixedFd {
        match self.files.direct {
            Some(_) if transfer.is_aligned() => DIRECT,
            _ => BUFFERED,
        }
    }

    fn push(
        &mut self,
        transfer: Transfer,
        is_read: bool,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        let fd = self.fd_for(&transfer);
        let iovecs = transfer.iovecs.as_ptr() as usize;
        let count = u32::try_from(transfer.iovecs.len()).unwrap();
        let offset = transfer.offset;
        // The iovecs stay in the request, which the ring holds until it completes.
        let wrapped = WrappedRequest {
            transfer: Some(transfer),
            is_read,
            req,
        };
        let op = match is_read {
            true => Operation::readv(fd, iovecs, count, offset, wrapped),
            false => Operation::writev(fd, iovecs, count, offset, wrapped),
        };
        self.ring
            .push(op)
            .map_err(|(io_uring_error, data)| RequestError {
                req: data.req,
                error: AsyncIoError::IoUring(io_uring_error),
            })
    }

    pub fn push_read(
        &mut self,
        transfer: Transfer,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        self.push(transfer, true, req)
    }

    pub fn push_write(
        &mut self,
        transfer: Transfer,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        self.push(transfer, false, req)
    }

    pub fn push_discard(
        &mut self,
        offset: u64,
        len: u64,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        let wrapped_user_data = WrappedRequest {
            transfer: None,
            is_read: false,
            req,
        };
        let mode = u32::try_from(libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE).unwrap();
        self.ring
            .push(Operation::fallocate(
                BUFFERED,
                mode,
                offset,
                len,
                wrapped_user_data,
            ))
            .map_err(|(io_uring_error, data)| RequestError {
                req: data.req,
                error: AsyncIoError::IoUring(io_uring_error),
            })
    }

    pub fn push_flush(&mut self, req: PendingRequest) -> Result<(), RequestError<AsyncIoError>> {
        let wrapped_user_data = WrappedRequest {
            transfer: None,
            is_read: false,
            req,
        };

        self.ring
            .push(Operation::fsync(BUFFERED, wrapped_user_data))
            .map_err(|(io_uring_error, data)| RequestError {
                req: data.req,
                error: AsyncIoError::IoUring(io_uring_error),
            })
    }

    pub fn kick_submission_queue(&mut self) -> Result<(), AsyncIoError> {
        self.ring
            .submit()
            .map(|_| ())
            .map_err(AsyncIoError::IoUring)
    }

    pub fn drain(&mut self, discard_cqes: bool) -> Result<(), AsyncIoError> {
        self.ring
            .submit_and_wait_all()
            .map(|_| ())
            .map_err(AsyncIoError::IoUring)?;

        if discard_cqes {
            // Drain the completion queue so that we may deallocate the user_data fields.
            while self.do_pop()?.is_some() {}
        }

        Ok(())
    }

    pub fn drain_and_flush(&mut self, discard_cqes: bool) -> Result<(), AsyncIoError> {
        self.drain(discard_cqes)?;

        // Sync data out to physical media on host.
        // We don't need to call flush first since all the ops are performed through io_uring
        // and Rust shouldn't manage any data in its internal buffers.
        self.files
            .buffered
            .sync_all()
            .map_err(AsyncIoError::SyncAll)?;

        Ok(())
    }

    fn do_pop(&mut self) -> Result<Option<Cqe<WrappedRequest>>, AsyncIoError> {
        self.ring.pop().map_err(AsyncIoError::IoUring)
    }

    pub fn pop(
        &mut self,
        mem: &GuestMemoryMmap,
    ) -> Result<Option<Cqe<PendingRequest>>, AsyncIoError> {
        let cqe = self.do_pop()?.map(|cqe| {
            cqe.map_user_data(|wrapped_user_data| wrapped_user_data.mark_dirty_mem_and_unwrap(mem))
        });

        Ok(cqe)
    }
}
