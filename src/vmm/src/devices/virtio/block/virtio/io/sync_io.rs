// Copyright 2021 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;

use super::{DiskFiles, IoVec, Transfer};
use crate::vstate::memory::GuestMemoryMmap;

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum SyncIoError {
    /// Discard: {0}
    Discard(std::io::Error),
    /// Flush: {0}
    Flush(std::io::Error),
    /// SyncAll: {0}
    SyncAll(std::io::Error),
    /// Transfer: {0}
    Transfer(std::io::Error),
}

#[derive(Debug)]
pub struct SyncFileEngine {
    files: DiskFiles,
}

// SAFETY: `File` is send and ultimately a POD.
unsafe impl Send for SyncFileEngine {}

impl SyncFileEngine {
    pub fn from_files(files: DiskFiles) -> SyncFileEngine {
        SyncFileEngine { files }
    }

    #[cfg(test)]
    pub fn file(&self) -> &File {
        &self.files.buffered
    }

    pub fn files(&self) -> &DiskFiles {
        &self.files
    }

    /// Update the backing file of the engine
    pub fn update_files(&mut self, files: DiskFiles) {
        self.files = files
    }

    fn file_for(&self, transfer: &Transfer) -> &File {
        match &self.files.direct {
            Some(direct) if transfer.is_aligned() => direct,
            _ => &self.files.buffered,
        }
    }

    pub fn read(&mut self, mem: &GuestMemoryMmap, transfer: &Transfer) -> Result<u32, SyncIoError> {
        let file = self.file_for(transfer);
        // SAFETY: the iovecs are guest memory, mapped for as long as the VM exists, and the
        // file is open for reading.
        transfer_all(transfer, |iovecs, count, offset| unsafe {
            libc::preadv(file.as_raw_fd(), iovecs, count, offset)
        })?;
        transfer.mark_dirty(mem);
        Ok(transfer.count)
    }

    pub fn write(&mut self, transfer: &Transfer) -> Result<u32, SyncIoError> {
        let file = self.file_for(transfer);
        // SAFETY: the iovecs are guest memory, mapped for as long as the VM exists, and the
        // file is open for writing.
        transfer_all(transfer, |iovecs, count, offset| unsafe {
            libc::pwritev(file.as_raw_fd(), iovecs, count, offset)
        })?;
        Ok(transfer.count)
    }

    pub fn discard(&mut self, offset: u64, len: u64) -> Result<(), SyncIoError> {
        punch_hole(&self.files.buffered, offset, len).map_err(SyncIoError::Discard)
    }

    pub fn flush(&mut self) -> Result<(), SyncIoError> {
        // flush() first to force any cached data out of rust buffers.
        self.files.buffered.flush().map_err(SyncIoError::Flush)?;
        // Sync data out to physical media on host. An fsync covers what either handle wrote.
        self.files.buffered.sync_all().map_err(SyncIoError::SyncAll)
    }
}

/// Punches `len` bytes at `offset` out of `file`, keeping its size.
pub fn punch_hole(file: &File, offset: u64, len: u64) -> std::io::Result<()> {
    let (Ok(offset), Ok(len)) = (i64::try_from(offset), i64::try_from(len)) else {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    };
    // SAFETY: fallocate takes no pointers; the fd is open.
    let ret = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            offset,
            len,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Runs `op` over the transfer's iovecs until all of it is done, resuming after a short count.
fn transfer_all(
    transfer: &Transfer,
    mut op: impl FnMut(*const libc::iovec, libc::c_int, libc::off_t) -> isize,
) -> Result<(), SyncIoError> {
    let mut iovecs: Vec<IoVec> = transfer.iovecs.clone();
    let mut first = 0;
    let mut offset = transfer.offset;
    while first < iovecs.len() {
        let count = (iovecs.len() - first).min(libc::UIO_MAXIOV as usize);
        let file_offset = libc::off_t::try_from(offset)
            .map_err(|_| SyncIoError::Transfer(std::io::Error::from_raw_os_error(libc::EINVAL)))?;
        let done = op(
            iovecs[first..].as_ptr().cast(),
            libc::c_int::try_from(count).unwrap(),
            file_offset,
        );
        let mut done = match done {
            0 => {
                return Err(SyncIoError::Transfer(std::io::Error::from(
                    std::io::ErrorKind::UnexpectedEof,
                )));
            }
            n if n < 0 => {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(SyncIoError::Transfer(err));
            }
            n => n.unsigned_abs(),
        };
        offset += done as u64;
        while done > 0 {
            let iovec = &mut iovecs[first];
            if done >= iovec.len {
                done -= iovec.len;
                first += 1;
            } else {
                iovec.base += done;
                iovec.len -= done;
                done = 0;
            }
        }
    }
    Ok(())
}
