// Copyright 2021 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

pub mod async_io;
pub mod sync_io;

use std::fmt::Debug;
use std::fs::File;

use vm_memory::GuestMemoryError;

pub use self::async_io::{AsyncFileEngine, AsyncIoError};
pub use self::sync_io::{SyncFileEngine, SyncIoError};
use crate::devices::virtio::block::virtio::PendingRequest;
use crate::devices::virtio::block::virtio::device::FileEngineType;
use crate::vstate::memory::{GuestAddress, GuestMemory, GuestMemoryMmap};

/// The alignment of the file offset, buffers and lengths a request must have to go through the
/// image's `O_DIRECT` handle. 4 KiB covers the logical block size of every host disk in use.
pub const DIRECT_IO_ALIGNMENT: usize = 4096;

/// The disk image, opened buffered and, where its filesystem allows it, a second time with
/// `O_DIRECT`. The kernel keeps the two coherent: direct I/O writes back and invalidates the page
/// cache over its range first.
#[derive(Debug)]
pub struct DiskFiles {
    pub buffered: File,
    pub direct: Option<File>,
}

impl DiskFiles {
    /// The same files, open again under new descriptors.
    pub fn try_clone(&self) -> std::io::Result<Self> {
        Ok(DiskFiles {
            buffered: self.buffered.try_clone()?,
            direct: self.direct.as_ref().map(File::try_clone).transpose()?,
        })
    }

    #[cfg(test)]
    pub fn buffered(file: File) -> Self {
        DiskFiles {
            buffered: file,
            direct: None,
        }
    }
}

/// A guest buffer as the host sees it, laid out as `struct iovec`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoVec {
    pub base: usize,
    pub len: usize,
}

const _: () = assert!(std::mem::size_of::<IoVec>() == std::mem::size_of::<libc::iovec>());

/// A read or write of guest memory at a file offset: the guest's segments and the host buffers
/// they map to, split where guest memory regions end.
#[derive(Debug)]
pub struct Transfer {
    pub offset: u64,
    pub count: u32,
    pub segments: Vec<(GuestAddress, u32)>,
    pub iovecs: Vec<IoVec>,
}

impl Transfer {
    /// Maps `segments` of `mem` for a transfer at `offset`.
    pub fn new(
        mem: &GuestMemoryMmap,
        offset: u64,
        segments: Vec<(GuestAddress, u32)>,
    ) -> Result<Self, GuestMemoryError> {
        let mut iovecs = Vec::with_capacity(segments.len());
        let mut count = 0u32;
        for &(addr, len) in &segments {
            if len == 0 {
                continue;
            }
            for slice in mem.get_slices(addr, len as usize) {
                let slice = slice?;
                iovecs.push(IoVec {
                    base: slice.ptr_guard_mut().as_ptr() as usize,
                    len: slice.len(),
                });
            }
            count = count
                .checked_add(len)
                .ok_or(GuestMemoryError::InvalidGuestAddress(addr))?;
        }
        Ok(Transfer {
            offset,
            count,
            segments,
            iovecs,
        })
    }

    /// Whether the transfer can go through the `O_DIRECT` handle.
    pub fn is_aligned(&self) -> bool {
        let aligned = |value: usize| value % DIRECT_IO_ALIGNMENT == 0;
        self.offset % DIRECT_IO_ALIGNMENT as u64 == 0
            && self
                .iovecs
                .iter()
                .all(|iovec| aligned(iovec.base) && aligned(iovec.len))
    }

    /// Records the guest memory a read wrote as dirty.
    pub fn mark_dirty(&self, mem: &GuestMemoryMmap) {
        use crate::vstate::memory::GuestMemoryExtension;
        for &(addr, len) in &self.segments {
            mem.mark_dirty(addr, len as usize);
        }
    }
}

#[derive(Debug)]
pub struct RequestOk {
    pub req: PendingRequest,
    pub count: u32,
}

#[derive(Debug)]
pub enum FileEngineOk {
    Submitted,
    Executed(RequestOk),
}

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum BlockIoError {
    /// Sync error: {0}
    Sync(SyncIoError),
    /// Async error: {0}
    Async(AsyncIoError),
}

impl BlockIoError {
    pub fn is_throttling_err(&self) -> bool {
        match self {
            BlockIoError::Async(AsyncIoError::IoUring(err)) => err.is_throttling_err(),
            _ => false,
        }
    }
}

#[derive(Debug)]
pub struct RequestError<E> {
    pub req: PendingRequest,
    pub error: E,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum FileEngine {
    #[allow(unused)]
    Async(AsyncFileEngine),
    Sync(SyncFileEngine),
}

impl FileEngine {
    pub fn from_files(
        files: DiskFiles,
        engine_type: FileEngineType,
    ) -> Result<FileEngine, BlockIoError> {
        match engine_type {
            FileEngineType::Async => Ok(FileEngine::Async(
                AsyncFileEngine::from_files(files).map_err(BlockIoError::Async)?,
            )),
            FileEngineType::Sync => Ok(FileEngine::Sync(SyncFileEngine::from_files(files))),
        }
    }

    /// An engine of the same type over the same files.
    pub fn share(&self) -> Result<FileEngine, BlockIoError> {
        match self {
            FileEngine::Async(engine) => {
                let files = engine
                    .files()
                    .try_clone()
                    .map_err(|err| BlockIoError::Async(AsyncIoError::IO(err)))?;
                Ok(FileEngine::Async(
                    AsyncFileEngine::from_files(files).map_err(BlockIoError::Async)?,
                ))
            }
            FileEngine::Sync(engine) => {
                let files = engine
                    .files()
                    .try_clone()
                    .map_err(|err| BlockIoError::Sync(SyncIoError::Transfer(err)))?;
                Ok(FileEngine::Sync(SyncFileEngine::from_files(files)))
            }
        }
    }

    pub fn update_files(&mut self, files: DiskFiles) -> Result<(), BlockIoError> {
        match self {
            FileEngine::Async(engine) => engine.update_files(files).map_err(BlockIoError::Async)?,
            FileEngine::Sync(engine) => engine.update_files(files),
        };

        Ok(())
    }

    #[cfg(test)]
    pub fn file(&self) -> &File {
        match self {
            FileEngine::Async(engine) => engine.file(),
            FileEngine::Sync(engine) => engine.file(),
        }
    }

    pub fn read(
        &mut self,
        mem: &GuestMemoryMmap,
        transfer: Transfer,
        req: PendingRequest,
    ) -> Result<FileEngineOk, RequestError<BlockIoError>> {
        match self {
            FileEngine::Async(engine) => match engine.push_read(transfer, req) {
                Ok(_) => Ok(FileEngineOk::Submitted),
                Err(err) => Err(RequestError {
                    req: err.req,
                    error: BlockIoError::Async(err.error),
                }),
            },
            FileEngine::Sync(engine) => match engine.read(mem, &transfer) {
                Ok(count) => Ok(FileEngineOk::Executed(RequestOk { req, count })),
                Err(err) => Err(RequestError {
                    req,
                    error: BlockIoError::Sync(err),
                }),
            },
        }
    }

    pub fn write(
        &mut self,
        transfer: Transfer,
        req: PendingRequest,
    ) -> Result<FileEngineOk, RequestError<BlockIoError>> {
        match self {
            FileEngine::Async(engine) => match engine.push_write(transfer, req) {
                Ok(_) => Ok(FileEngineOk::Submitted),
                Err(err) => Err(RequestError {
                    req: err.req,
                    error: BlockIoError::Async(err.error),
                }),
            },
            FileEngine::Sync(engine) => match engine.write(&transfer) {
                Ok(count) => Ok(FileEngineOk::Executed(RequestOk { req, count })),
                Err(err) => Err(RequestError {
                    req,
                    error: BlockIoError::Sync(err),
                }),
            },
        }
    }

    /// Punches `len` bytes at `offset` out of the image, which then reads as zeroes.
    pub fn discard(
        &mut self,
        offset: u64,
        len: u64,
        req: PendingRequest,
    ) -> Result<FileEngineOk, RequestError<BlockIoError>> {
        match self {
            FileEngine::Async(engine) => match engine.push_discard(offset, len, req) {
                Ok(_) => Ok(FileEngineOk::Submitted),
                Err(err) => Err(RequestError {
                    req: err.req,
                    error: BlockIoError::Async(err.error),
                }),
            },
            FileEngine::Sync(engine) => match engine.discard(offset, len) {
                Ok(_) => Ok(FileEngineOk::Executed(RequestOk { req, count: 0 })),
                Err(err) => Err(RequestError {
                    req,
                    error: BlockIoError::Sync(err),
                }),
            },
        }
    }

    pub fn flush(
        &mut self,
        req: PendingRequest,
    ) -> Result<FileEngineOk, RequestError<BlockIoError>> {
        match self {
            FileEngine::Async(engine) => match engine.push_flush(req) {
                Ok(_) => Ok(FileEngineOk::Submitted),
                Err(err) => Err(RequestError {
                    req: err.req,
                    error: BlockIoError::Async(err.error),
                }),
            },
            FileEngine::Sync(engine) => match engine.flush() {
                Ok(_) => Ok(FileEngineOk::Executed(RequestOk { req, count: 0 })),
                Err(err) => Err(RequestError {
                    req,
                    error: BlockIoError::Sync(err),
                }),
            },
        }
    }

    pub fn drain(&mut self, discard: bool) -> Result<(), BlockIoError> {
        match self {
            FileEngine::Async(engine) => engine.drain(discard).map_err(BlockIoError::Async),
            FileEngine::Sync(_engine) => Ok(()),
        }
    }

    pub fn drain_and_flush(&mut self, discard: bool) -> Result<(), BlockIoError> {
        match self {
            FileEngine::Async(engine) => {
                engine.drain_and_flush(discard).map_err(BlockIoError::Async)
            }
            FileEngine::Sync(engine) => engine.flush().map_err(BlockIoError::Sync),
        }
    }
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::undocumented_unsafe_blocks)]
    use std::os::unix::ffi::OsStrExt;

    use vm_memory::GuestMemoryRegion;
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::devices::virtio::block::virtio::device::FileEngineType;
    use crate::utils::u64_to_usize;
    use crate::vmm_config::machine_config::HugePageConfig;
    use crate::vstate::memory;
    use crate::vstate::memory::{Bitmap, Bytes, GuestMemory, GuestRegionMmapExt};

    const FILE_LEN: u32 = 1024;
    // 2 pages of memory should be enough to test read/write ops and also dirty tracking.
    const MEM_LEN: usize = 8192;

    macro_rules! assert_sync_execution {
        ($expression:expr, $count:expr) => {
            match $expression {
                Ok(FileEngineOk::Executed(RequestOk { req: _, count })) => {
                    assert_eq!(count, $count)
                }
                other => panic!(
                    "Expected: Ok(FileEngineOk::Executed(UserDataOk {{ user_data: _, count: {} \
                     }})), got: {:?}",
                    $count, other
                ),
            }
        };
    }

    macro_rules! assert_queued {
        ($expression:expr) => {
            assert!(matches!($expression, Ok(FileEngineOk::Submitted)))
        };
    }

    fn assert_async_execution(mem: &GuestMemoryMmap, engine: &mut FileEngine, count: u32) {
        if let FileEngine::Async(engine) = engine {
            engine.drain(false).unwrap();
            assert_eq!(engine.pop(mem).unwrap().unwrap().result().unwrap(), count);
        }
    }

    fn create_mem() -> GuestMemoryMmap {
        GuestMemoryMmap::from_regions(
            memory::anonymous(
                [(GuestAddress(0), MEM_LEN)].into_iter(),
                true,
                HugePageConfig::None,
            )
            .unwrap()
            .into_iter()
            .map(|region| GuestRegionMmapExt::dram_from_mmap_region(region, 0))
            .collect(),
        )
        .unwrap()
    }

    fn transfer(mem: &GuestMemoryMmap, offset: u64, addr: GuestAddress, len: u32) -> Transfer {
        Transfer::new(mem, offset, vec![(addr, len)]).unwrap()
    }

    fn check_dirty_mem(mem: &GuestMemoryMmap, addr: GuestAddress, len: u32) {
        let bitmap = mem.find_region(addr).unwrap().bitmap();
        for offset in addr.0..addr.0 + u64::from(len) {
            assert!(bitmap.dirty_at(u64_to_usize(offset)));
        }
    }

    fn check_clean_mem(mem: &GuestMemoryMmap, addr: GuestAddress, len: u32) {
        let bitmap = mem.find_region(addr).unwrap().bitmap();
        for offset in addr.0..addr.0 + u64::from(len) {
            assert!(!bitmap.dirty_at(u64_to_usize(offset)));
        }
    }

    #[test]
    fn test_sync() {
        let mem = create_mem();
        // Create backing file.
        let file = TempFile::new().unwrap().into_file();
        let mut engine =
            FileEngine::from_files(DiskFiles::buffered(file), FileEngineType::Sync).unwrap();

        let data = vmm_sys_util::rand::rand_alphanumerics(FILE_LEN as usize)
            .as_bytes()
            .to_vec();

        // Partial write
        let partial_len = 50;
        let addr = GuestAddress(MEM_LEN as u64 - u64::from(partial_len));
        mem.write(&data, addr).unwrap();
        assert_sync_execution!(
            engine.write(
                transfer(&mem, 0, addr, partial_len),
                PendingRequest::default()
            ),
            partial_len
        );
        // Partial read
        let mem = create_mem();
        assert_sync_execution!(
            engine.read(
                &mem,
                transfer(&mem, 0, addr, partial_len),
                PendingRequest::default()
            ),
            partial_len
        );
        // Check data
        let mut buf = vec![0u8; partial_len as usize];
        mem.read_slice(&mut buf, addr).unwrap();
        assert_eq!(buf, data[..partial_len as usize]);

        // Offset write
        let offset = 100;
        let partial_len = 50;
        let addr = GuestAddress(0);
        mem.write(&data, addr).unwrap();
        assert_sync_execution!(
            engine.write(
                transfer(&mem, offset, addr, partial_len),
                PendingRequest::default()
            ),
            partial_len
        );
        // Offset read
        let mem = create_mem();
        assert_sync_execution!(
            engine.read(
                &mem,
                transfer(&mem, offset, addr, partial_len),
                PendingRequest::default()
            ),
            partial_len
        );
        // Check data
        let mut buf = vec![0u8; partial_len as usize];
        mem.read_slice(&mut buf, addr).unwrap();
        assert_eq!(buf, data[..partial_len as usize]);

        // Full write
        mem.write(&data, GuestAddress(0)).unwrap();
        assert_sync_execution!(
            engine.write(
                transfer(&mem, 0, GuestAddress(0), FILE_LEN),
                PendingRequest::default()
            ),
            FILE_LEN
        );
        // Full read
        let mem = create_mem();
        assert_sync_execution!(
            engine.read(
                &mem,
                transfer(&mem, 0, GuestAddress(0), FILE_LEN),
                PendingRequest::default()
            ),
            FILE_LEN
        );
        // Check data
        let mut buf = vec![0u8; FILE_LEN as usize];
        mem.read_slice(&mut buf, GuestAddress(0)).unwrap();
        assert_eq!(buf, data.as_slice());

        // Check other ops
        engine.flush(PendingRequest::default()).unwrap();
        engine.drain(true).unwrap();
        engine.drain_and_flush(true).unwrap();
    }

    #[test]
    fn test_async() {
        // Create backing file.
        let file = TempFile::new().unwrap().into_file();
        let mut engine =
            FileEngine::from_files(DiskFiles::buffered(file), FileEngineType::Async).unwrap();

        let data = vmm_sys_util::rand::rand_alphanumerics(FILE_LEN as usize)
            .as_bytes()
            .to_vec();

        // Partial reads and writes cannot really be tested because io_uring will return an error
        // code for trying to write to unmapped memory.

        // Offset write
        let mem = create_mem();
        let offset = 100;
        let partial_len = 50;
        let addr = GuestAddress(0);
        mem.write(&data, addr).unwrap();
        assert_queued!(engine.write(
            transfer(&mem, offset, addr, partial_len),
            PendingRequest::default()
        ));
        assert_async_execution(&mem, &mut engine, partial_len);
        // Offset read
        let mem = create_mem();
        assert_queued!(engine.read(
            &mem,
            transfer(&mem, offset, addr, partial_len),
            PendingRequest::default()
        ));
        assert_async_execution(&mem, &mut engine, partial_len);
        // Check data
        let mut buf = vec![0u8; partial_len as usize];
        mem.read_slice(&mut buf, addr).unwrap();
        assert_eq!(buf, data[..partial_len as usize]);
        // check dirty mem
        check_dirty_mem(&mem, addr, partial_len);
        check_clean_mem(&mem, GuestAddress(4096), 4096);

        // Full write
        mem.write(&data, GuestAddress(0)).unwrap();
        assert_queued!(engine.write(transfer(&mem, 0, addr, FILE_LEN), PendingRequest::default()));
        assert_async_execution(&mem, &mut engine, FILE_LEN);

        // Full read
        let mem = create_mem();
        assert_queued!(engine.read(
            &mem,
            transfer(&mem, 0, addr, FILE_LEN),
            PendingRequest::default()
        ));
        assert_async_execution(&mem, &mut engine, FILE_LEN);
        // Check data
        let mut buf = vec![0u8; FILE_LEN as usize];
        mem.read_slice(&mut buf, GuestAddress(0)).unwrap();
        assert_eq!(buf, data.as_slice());
        // check dirty mem
        check_dirty_mem(&mem, addr, FILE_LEN);
        check_clean_mem(&mem, GuestAddress(4096), 4096);

        // Check other ops
        assert_queued!(engine.flush(PendingRequest::default()));
        assert_async_execution(&mem, &mut engine, 0);

        engine.drain(true).unwrap();
        engine.drain_and_flush(true).unwrap();
    }

    fn direct_files(file: File) -> Option<DiskFiles> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = format!(
            "/proc/self/fd/{}",
            std::os::unix::io::AsRawFd::as_raw_fd(&file)
        );
        let direct = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_DIRECT)
            .open(path)
            .ok()?;
        Some(DiskFiles {
            buffered: file,
            direct: Some(direct),
        })
    }

    fn run(
        mem: &GuestMemoryMmap,
        engine: &mut FileEngine,
        res: Result<FileEngineOk, RequestError<BlockIoError>>,
        count: u32,
    ) {
        match res.unwrap() {
            FileEngineOk::Executed(ok) => assert_eq!(ok.count, count),
            FileEngineOk::Submitted => assert_async_execution(mem, engine, count),
        }
    }

    #[test]
    fn test_direct_and_buffered_requests_see_each_other() {
        for engine_type in [FileEngineType::Sync, FileEngineType::Async] {
            let file = TempFile::new().unwrap().into_file();
            file.set_len(4 * DIRECT_IO_ALIGNMENT as u64).unwrap();
            let Some(files) = direct_files(file) else {
                // The temporary directory's filesystem refuses O_DIRECT.
                return;
            };
            let mut engine = FileEngine::from_files(files, engine_type).unwrap();
            let mem = create_mem();
            let page = vec![b'a'; DIRECT_IO_ALIGNMENT];
            mem.write_slice(&page, GuestAddress(0)).unwrap();

            // Aligned: through the O_DIRECT handle.
            let aligned = transfer(&mem, 4096, GuestAddress(0), 4096);
            assert!(aligned.is_aligned());
            let res = engine.write(aligned, PendingRequest::default());
            run(&mem, &mut engine, res, 4096);

            // Unaligned: through the buffered handle, over the same block.
            mem.write_slice(&[b'b'; 512], GuestAddress(4096)).unwrap();
            let unaligned = transfer(&mem, 4096 + 512, GuestAddress(4096), 512);
            assert!(!unaligned.is_aligned());
            let res = engine.write(unaligned, PendingRequest::default());
            run(&mem, &mut engine, res, 512);

            // An aligned read sees both.
            let mem = create_mem();
            let res = engine.read(
                &mem,
                transfer(&mem, 4096, GuestAddress(0), 4096),
                PendingRequest::default(),
            );
            run(&mem, &mut engine, res, 4096);
            let mut buf = vec![0u8; 4096];
            mem.read_slice(&mut buf, GuestAddress(0)).unwrap();
            assert_eq!(&buf[..512], &page[..512]);
            assert_eq!(&buf[512..1024], &[b'b'; 512]);
            assert_eq!(&buf[1024..], &page[1024..]);
            check_dirty_mem(&mem, GuestAddress(0), 4096);
        }
    }

    #[test]
    fn test_segments_are_one_contiguous_transfer() {
        for engine_type in [FileEngineType::Sync, FileEngineType::Async] {
            let file = TempFile::new().unwrap().into_file();
            let mut engine =
                FileEngine::from_files(DiskFiles::buffered(file), engine_type).unwrap();
            let mem = create_mem();
            mem.write_slice(&[1u8; 512], GuestAddress(4096)).unwrap();
            mem.write_slice(&[2u8; 512], GuestAddress(0)).unwrap();
            let segments = vec![(GuestAddress(4096), 512), (GuestAddress(0), 512)];
            let write = Transfer::new(&mem, 512, segments).unwrap();
            assert_eq!(write.count, 1024);
            let res = engine.write(write, PendingRequest::default());
            run(&mem, &mut engine, res, 1024);

            let mem = create_mem();
            let res = engine.read(
                &mem,
                transfer(&mem, 512, GuestAddress(0), 1024),
                PendingRequest::default(),
            );
            run(&mem, &mut engine, res, 1024);
            let mut buf = vec![0u8; 1024];
            mem.read_slice(&mut buf, GuestAddress(0)).unwrap();
            assert_eq!(&buf[..512], &[1u8; 512]);
            assert_eq!(&buf[512..], &[2u8; 512]);
        }
    }

    #[test]
    fn test_discard_punches_a_hole() {
        use std::os::unix::fs::MetadataExt;
        for engine_type in [FileEngineType::Sync, FileEngineType::Async] {
            let file = TempFile::new().unwrap().into_file();
            let len = 1u64 << 20;
            std::os::unix::fs::FileExt::write_all_at(&file, &vec![7u8; len as usize], 0).unwrap();
            file.sync_all().unwrap();
            let mut engine =
                FileEngine::from_files(DiskFiles::buffered(file), engine_type).unwrap();
            let mem = create_mem();
            let blocks = engine.file().metadata().unwrap().blocks();
            let res = engine.discard(0, len, PendingRequest::default());
            run(&mem, &mut engine, res, 0);
            assert!(engine.file().metadata().unwrap().blocks() < blocks);
            let mut buf = vec![1u8; 4096];
            std::os::unix::fs::FileExt::read_exact_at(engine.file(), &mut buf, 0).unwrap();
            assert!(buf.iter().all(|b| *b == 0));
        }
    }
}
