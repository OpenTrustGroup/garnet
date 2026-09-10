// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::buffer::{Buffer, BufferRef, MutableBufferRef};
use crate::buffer_allocator::{BufferAllocator, BufferSource, MemBufferSource};
use crate::block_fd::BlockDeviceFile;
use crate::{storage_error, BoxFuture, Device, StorageResult};
use fuchsia_zircon as zx;
use remote_block_device::{BlockClient, BufferSlice, MutableBufferSlice, VmoId};
use std::any::Any;
use std::cell::UnsafeCell;
use std::ops::Range;

#[derive(Debug)]
struct VmoBufferSource {
    vmoid: VmoId,
    vmo: zx::Vmo,
    slice: UnsafeCell<Vec<u8>>,
}

// Safe because none of the fields in VmoBufferSource are modified, except the contents of |slice|,
// but that is managed by the BufferAllocator.
unsafe impl Sync for VmoBufferSource {}

impl VmoBufferSource {
    fn new(vmoid: VmoId, vmo: zx::Vmo, size: usize) -> Self {
        Self { vmoid, vmo, slice: UnsafeCell::new(vec![0; size]) }
    }

    fn vmoid(&self) -> &VmoId {
        &self.vmoid
    }

    fn take_vmoid(&self) -> VmoId {
        self.vmoid.take()
    }

    fn read_vmo_to_slice(&self, range: &Range<usize>) -> StorageResult<()> {
        let slice = unsafe { self.sub_slice(range) };
        self.vmo
            .read(slice, range.start as u64)
            .map_err(|status| storage_error(status.to_string()))
    }

    fn write_slice_to_vmo(&self, range: &Range<usize>) -> StorageResult<()> {
        let slice = unsafe { self.sub_slice(range) };
        self.vmo
            .write(slice, range.start as u64)
            .map_err(|status| storage_error(status.to_string()))
    }
}

impl BufferSource for VmoBufferSource {
    fn size(&self) -> usize {
        // Safe because the reference goes out of scope as soon as we use it.
        unsafe { (&*self.slice.get()).len() }
    }

    unsafe fn sub_slice(&self, range: &Range<usize>) -> &mut [u8] {
        if range.start > self.size() || range.end > self.size() || range.start > range.end {
            panic!("Invalid range {:?} (BufferSource is {} bytes)", range, self.size());
        }
        &mut (&mut *self.slice.get())[range.clone()]
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

// Keep the 2018 block fd so close can release the legacy FIFO binding.
pub struct BlockDevice {
    allocator: BufferAllocator,
    remote: Box<dyn BlockClient>,
    read_only: bool,
    block_file: Option<BlockDeviceFile>,
}

const TRANSFER_HEAP_SIZE: usize = 16 * 1024 * 1024;

impl BlockDevice {
    pub fn new_fake_remote(remote: Box<dyn BlockClient>, read_only: bool) -> StorageResult<Self> {
        let allocator = BufferAllocator::new(
            remote.block_size() as usize,
            Box::new(MemBufferSource::new(TRANSFER_HEAP_SIZE)),
        );
        Ok(Self { allocator, remote, read_only, block_file: None })
    }

    pub fn new_remote_with_vmoid(
        remote: Box<dyn BlockClient>,
        read_only: bool,
        vmoid: VmoId,
        vmo: zx::Vmo,
        transfer_size: usize,
    ) -> StorageResult<Self> {
        let allocator = BufferAllocator::new(
            remote.block_size() as usize,
            Box::new(VmoBufferSource::new(vmoid, vmo, transfer_size)),
        );
        Ok(Self { allocator, remote, read_only, block_file: None })
    }

    pub fn new_remote_with_vmoid_and_block_file(
        remote: Box<dyn BlockClient>,
        read_only: bool,
        vmoid: VmoId,
        vmo: zx::Vmo,
        transfer_size: usize,
        block_file: BlockDeviceFile,
    ) -> StorageResult<Self> {
        let mut device = Self::new_remote_with_vmoid(remote, read_only, vmoid, vmo, transfer_size)?;
        device.block_file = Some(block_file);
        Ok(device)
    }

    fn vmo_buffer_source(&self) -> Option<&VmoBufferSource> {
        self.allocator.buffer_source().as_any().downcast_ref::<VmoBufferSource>()
    }
}

impl Device for BlockDevice {
    fn allocate_buffer(&self, size: usize) -> Buffer<'_> {
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.remote.block_size()
    }

    fn block_count(&self) -> u64 {
        self.remote.block_count()
    }

    fn read<'a>(&'a self, offset: u64, mut buffer: MutableBufferRef<'a>) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            if buffer.is_empty() {
                return Ok(());
            }
            assert_eq!(offset % self.block_size() as u64, 0);
            assert_eq!(buffer.range().start % self.block_size() as usize, 0);
            assert_eq!((offset + buffer.len() as u64) % self.block_size() as u64, 0);
            if let Some(source) = self.vmo_buffer_source() {
                self.remote
                    .read_at(
                        MutableBufferSlice::new_with_vmo_id(
                            source.vmoid(),
                            buffer.range().start as u64,
                            buffer.len() as u64,
                        ),
                        offset,
                    )
                    .await?;
                // read_vmo_to_slice reads the VMO directly into this buffer's backing
                // memory: the buffer is allocated from this same VmoBufferSource, so
                // buffer.as_mut_slice() and source.sub_slice(buffer.range()) are the same
                // bytes. An extra copy between them would alias (undefined behavior) and is
                // redundant, so the buffer already holds the data here.
                source.read_vmo_to_slice(&buffer.range())?;
                Ok(())
            } else {
                self.remote.read_at(MutableBufferSlice::Memory(buffer.as_mut_slice()), offset).await
            }
        })
    }

    fn write<'a>(&'a self, offset: u64, buffer: BufferRef<'a>) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            if self.read_only {
                return Err(storage_error(zx::Status::ACCESS_DENIED.to_string()));
            }
            if buffer.is_empty() {
                return Ok(());
            }
            assert_eq!(offset % self.block_size() as u64, 0);
            assert_eq!(buffer.range().start % self.block_size() as usize, 0);
            assert_eq!((offset + buffer.len() as u64) % self.block_size() as u64, 0);
            if let Some(source) = self.vmo_buffer_source() {
                // The buffer is allocated from this same VmoBufferSource, so
                // buffer.as_slice() and source.sub_slice(buffer.range()) are the same
                // bytes; write_slice_to_vmo writes them straight to the VMO. An extra copy
                // between them would alias (undefined behavior) and is redundant.
                source.write_slice_to_vmo(&buffer.range())?;
                self.remote
                    .write_at(
                        BufferSlice::new_with_vmo_id(
                            source.vmoid(),
                            buffer.range().start as u64,
                            buffer.len() as u64,
                        ),
                        offset,
                    )
                    .await
            } else {
                self.remote.write_at(BufferSlice::Memory(buffer.as_slice()), offset).await
            }
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            // Run every teardown step unconditionally and report the first error.
            // detaching the VMO is sent over the FIFO, so it must happen before
            // the FIFO is closed; releasing the 2018 block FIFO binding must still
            // run even if detaching the VMO fails, otherwise the binding leaks for
            // the life of the process.
            let detach_result = match self.vmo_buffer_source() {
                Some(source) => self.remote.detach_vmo(source.take_vmoid()).await,
                None => Ok(()),
            };
            let fifo_result = match &self.block_file {
                Some(block_file) => block_file.close_fifo(),
                None => Ok(()),
            };
            let close_result = self.remote.close().await;
            detach_result?;
            fifo_result?;
            close_result
        })
    }

    fn flush<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move { self.remote.flush().await })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }
}

impl Drop for BlockDevice {
    fn drop(&mut self) {
        if let Some(source) = self.vmo_buffer_source() {
            source.take_vmoid().into_id();
        }
    }
}
