// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use {
    crate::{
        object_handle::ReadObjectHandle, object_store::data_buffer::DataBuffer, round::round_up,
    },
    anyhow::{bail, Error},
    async_lock::Semaphore,
    async_trait::async_trait,
    fuchsia_zircon::{self as zx},
    once_cell::sync::Lazy,
    std::{
        convert::{TryFrom, TryInto},
        ops::Range,
        sync::atomic::{AtomicU64, Ordering},
    },
};

/// A DataBuffer implementation backed by a VMO.
pub struct VmoDataBuffer {
    vmo: zx::Vmo,
    stream: zx::Stream,
    size: AtomicU64,
}

impl VmoDataBuffer {
    pub fn new(size: u64) -> Self {
        let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, size).unwrap();
        vmo.set_content_size(&size).unwrap();
        vmo.try_into().unwrap()
    }

    pub fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    fn ensure_backing_size(&self, size: u64) -> Result<(), zx::Status> {
        if size > self.vmo.get_size()? {
            self.vmo.set_size(size)?;
        }
        Ok(())
    }
}

impl TryFrom<zx::Vmo> for VmoDataBuffer {
    type Error = Error;

    fn try_from(vmo: zx::Vmo) -> Result<Self, Error> {
        let stream = zx::Stream::create(
            zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE,
            &vmo,
            0,
        )?;
        let size = vmo.get_content_size()?;
        Ok(Self { vmo, stream, size: AtomicU64::new(size) })
    }
}

// TODO(fxbug.dev/82412): Because we are using a pager, these system calls are re-entrant but
// they're blocking so they tie up an executor thread.  We could try and workaround this by using
// something like the blocking crate, but that requires making all arguments to the system call
// 'static, which is painful.  It's considerably easier if we just limit the number of threads
// that can be tied up in this way.  It does mean that we must be sure that the paging path
// never passes through here (which should be the case)
static CONCURRENT_SYSCALLS: Lazy<Semaphore> = Lazy::new(|| {
    // The number here *must* be less than the number of threads used for the executor.
    Semaphore::new(4)
});

#[async_trait]
impl DataBuffer for VmoDataBuffer {
    fn raw_read(&self, offset: u64, buf: &mut [u8]) {
        self.vmo.read(buf, offset).unwrap();
    }

    async fn read(
        &self,
        offset: u64,
        buf: &mut [u8],
        _source: &dyn ReadObjectHandle,
    ) -> Result<usize, Error> {
        let _guard = CONCURRENT_SYSCALLS.acquire().await;
        Ok(self.stream.readv_at(zx::StreamReadOptions::empty(), offset, &[buf])?)
    }

    async fn write(
        &self,
        offset: u64,
        buf: &[u8],
        _source: &dyn ReadObjectHandle,
    ) -> Result<(), Error> {
        let _guard = CONCURRENT_SYSCALLS.acquire().await;

        let old_size = self.size();
        let end = offset + buf.len() as u64;

        if end > old_size {
            // Grow the resizable backing pager VMO to fit the write and track
            // the logical EOF with the content size.
            self.ensure_backing_size(end)?;
            self.vmo.set_content_size(&end)?;
            self.size.store(end, Ordering::Relaxed);
        }

        if let Err(e) = self.vmo.write(buf, offset) {
            // Restore logical EOF without shrinking backing capacity.
            self.vmo.set_content_size(&old_size)?;
            self.size.store(old_size, Ordering::Relaxed);
            bail!(e);
        }

        Ok(())
    }

    fn size(&self) -> u64 {
        self.size.load(Ordering::Relaxed)
    }

    async fn resize(&self, size: u64) -> Result<(), Error> {
        let _guard = CONCURRENT_SYSCALLS.acquire().await;
        let old_size = self.size();
        // Resize the backing pager VMO to match: the 2018 kernel now supports
        // growing and shrinking pager-backed VMOs, so a truncate drops the
        // trimmed pages instead of leaving a fixed capacity behind. Content size
        // still tracks the byte-precise logical EOF.
        //
        // The 2018 kernel resizes pager-backed VMOs at page granularity and
        // tracks only a page-aligned size, so shrinking does not zero the
        // sub-page tail of the new last page the way modern kernels (which track
        // a byte-precise size) do. Without zeroing it here, shrinking a file and
        // then growing it again within the same page would expose stale bytes
        // instead of zeros. Zero that tail explicitly; whole pages past the new
        // size are dropped by set_size and refaulted as zeros by the pager.
        if size < old_size {
            let page_end = round_up(size, zx::system_get_page_size() as u64).unwrap_or(size);
            if page_end > size {
                self.vmo.op_range(zx::VmoOp::ZERO, size, page_end - size)?;
            }
        }
        self.vmo.set_size(size)?;
        self.vmo.set_content_size(&size)?;
        self.size.store(size, Ordering::Relaxed);
        Ok(())
    }

    fn zero(&self, range: Range<u64>) {
        // TODO(csuter): Is this used, and does it need the CONCURRENT_SYSCALLS guard?
        if range.end == range.start {
            return;
        }
        self.vmo.op_range(zx::VmoOp::ZERO, range.start, range.end - range.start).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::VmoDataBuffer;
    use crate::object_handle::{ObjectHandle, ReadObjectHandle};
    use crate::object_store::data_buffer::DataBuffer;
    use fuchsia_zircon as zx;
    use futures::executor::block_on;
    use std::convert::TryFrom;

    const PAGE_SIZE: u64 = 4096;

    struct ZeroSource {
        size: u64,
    }

    impl ObjectHandle for ZeroSource {
        fn object_id(&self) -> u64 {
            1
        }

        fn get_size(&self) -> u64 {
            self.size
        }

        fn block_size(&self) -> u32 {
            PAGE_SIZE as u32
        }

        fn allocate_buffer(&self, _size: usize) -> storage_device::buffer::Buffer<'_> {
            unreachable!();
        }
    }

    #[async_trait::async_trait]
    impl ReadObjectHandle for ZeroSource {
        async fn read(
            &self,
            _offset: u64,
            mut buf: storage_device::buffer::MutableBufferRef<'_>,
        ) -> Result<usize, anyhow::Error> {
            for byte in buf.as_mut_slice() {
                *byte = 0;
            }
            Ok(buf.len())
        }
    }

    #[test]
    fn io_updates_size_and_zeroes_ranges() {
        block_on(async move {
            let source = ZeroSource { size: PAGE_SIZE * 2 };
            let buffer = VmoDataBuffer::new(PAGE_SIZE);
            if buffer.size() != PAGE_SIZE {
                return Err(anyhow::anyhow!("initial content size mismatch"));
            }
            buffer.write(0, b"vmo-data", &source).await?;
            let mut readback = [0u8; 8];
            let actual = buffer.read(0, &mut readback, &source).await?;
            if actual != readback.len() || &readback != b"vmo-data" {
                return Err(anyhow::anyhow!("readback mismatch"));
            }
            buffer.write(PAGE_SIZE + 8, b"tail", &source).await?;
            if buffer.size() != PAGE_SIZE + 12 {
                return Err(anyhow::anyhow!("extended content size mismatch"));
            }
            buffer.zero(2..5);
            let mut zeroed = [0u8; 8];
            buffer.raw_read(0, &mut zeroed);
            if &zeroed != &[b'v', b'm', 0, 0, 0, b'a', b't', b'a'] {
                return Err(anyhow::anyhow!("zero range mismatch"));
            }
            Ok::<(), anyhow::Error>(())
        })
        .unwrap();
    }

    #[test]
    fn can_import_resizable_vmo() {
        block_on(async move {
            let source = ZeroSource { size: PAGE_SIZE };
            let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, PAGE_SIZE)
                .map_err(|status| anyhow::anyhow!("create VMO failed: {}", status))?;
            vmo.set_content_size(&0)
                .map_err(|status| anyhow::anyhow!("set content size failed: {}", status))?;
            let buffer = VmoDataBuffer::try_from(vmo)?;
            buffer.write(4, b"abcd", &source).await?;
            let mut readback = [0u8; 4];
            let actual = buffer.read(4, &mut readback, &source).await?;
            if actual != readback.len() || &readback != b"abcd" {
                return Err(anyhow::anyhow!("imported VMO readback mismatch"));
            }
            Ok::<(), anyhow::Error>(())
        })
        .unwrap();
    }
}
