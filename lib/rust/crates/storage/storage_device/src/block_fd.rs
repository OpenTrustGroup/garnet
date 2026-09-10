// Copyright 2026 Open Trust Group. All rights reserved.

use crate::{storage_error, StorageResult};
use fuchsia_zircon as zx;
use fuchsia_zircon::HandleBased;
use remote_block_device::{BlockFifoResponse, RemoteBlockClient, VmoId};
use std::convert::TryInto;

pub const FS_FD_BLOCKDEVICE: i32 = 200;
pub const IOCTL_KIND_DEFAULT: i32 = 0x0;
pub const IOCTL_KIND_GET_HANDLE: i32 = 0x1;
pub const IOCTL_KIND_SET_HANDLE: i32 = 0x3;
pub const IOCTL_FAMILY_BLOCK: i32 = 0x13;
pub const IOCTL_BLOCK_GET_INFO: i32 = ioctl(IOCTL_KIND_DEFAULT, IOCTL_FAMILY_BLOCK, 1);
pub const IOCTL_BLOCK_GET_FIFOS: i32 = ioctl(IOCTL_KIND_GET_HANDLE, IOCTL_FAMILY_BLOCK, 6);
pub const IOCTL_BLOCK_ATTACH_VMO: i32 = ioctl(IOCTL_KIND_SET_HANDLE, IOCTL_FAMILY_BLOCK, 7);
pub const IOCTL_BLOCK_ALLOC_TXN: i32 = ioctl(IOCTL_KIND_DEFAULT, IOCTL_FAMILY_BLOCK, 8);
pub const IOCTL_BLOCK_FIFO_CLOSE: i32 = ioctl(IOCTL_KIND_DEFAULT, IOCTL_FAMILY_BLOCK, 10);

pub const fn ioctl(kind: i32, family: i32, number: i32) -> i32 {
    ((kind & 0xf) << 20) | ((family & 0xff) << 8) | (number & 0xff)
}

extern "C" {
    fn fdio_ioctl(
        fd: i32,
        op: i32,
        in_buf: *const u8,
        in_len: usize,
        out_buf: *mut u8,
        out_len: usize,
    ) -> isize;
}

#[derive(Clone, Copy, Debug)]
pub struct BlockInfo {
    pub block_count: u64,
    pub block_size: u32,
}

pub struct BlockDeviceFile {
    fd: i32,
}

impl BlockDeviceFile {
    pub fn from_raw_fd(fd: i32) -> Self {
        Self { fd }
    }

    pub fn block_info(&self) -> StorageResult<BlockInfo> {
        let mut bytes = [0u8; 256];
        let result = unsafe {
            fdio_ioctl(
                self.fd,
                IOCTL_BLOCK_GET_INFO,
                std::ptr::null(),
                0,
                bytes.as_mut_ptr(),
                bytes.len(),
            )
        };
        if result < 0 {
            return Err(storage_error(format!("block get info failed: {}", result)));
        }
        let block_count = u64::from_ne_bytes(bytes[0..8].try_into().unwrap());
        let block_size = u32::from_ne_bytes(bytes[8..12].try_into().unwrap());
        Ok(BlockInfo { block_count, block_size })
    }

    pub fn remote_block_client(&self) -> StorageResult<RemoteBlockClient> {
        let info = self.block_info()?;
        let mut fifo_handle: zx::sys::zx_handle_t = zx::sys::ZX_HANDLE_INVALID;
        let result = unsafe {
            fdio_ioctl(
                self.fd,
                IOCTL_BLOCK_GET_FIFOS,
                std::ptr::null(),
                0,
                &mut fifo_handle as *mut zx::sys::zx_handle_t as *mut u8,
                std::mem::size_of::<zx::sys::zx_handle_t>(),
            )
        };
        if result < 0 {
            return Err(storage_error(format!("block get fifos failed: {}", result)));
        }
        // Allocate a pool of txnids so multiple block transactions can be in flight at once; the
        // response poller demultiplexes responses by the echoed txnid.  The 2018 server supports
        // up to MAX_TXN_COUNT txnids per fifo; a bounded pool is plenty for concurrent Fxfs I/O.
        const TXNID_POOL_SIZE: usize = 64;
        let mut txnids = Vec::with_capacity(TXNID_POOL_SIZE);
        for _ in 0..TXNID_POOL_SIZE {
            let mut txnid = 0u16;
            let result = unsafe {
                fdio_ioctl(
                    self.fd,
                    IOCTL_BLOCK_ALLOC_TXN,
                    std::ptr::null(),
                    0,
                    &mut txnid as *mut u16 as *mut u8,
                    std::mem::size_of::<u16>(),
                )
            };
            if result < 0 {
                if txnids.is_empty() {
                    unsafe {
                        zx::sys::zx_handle_close(fifo_handle);
                    }
                    return Err(storage_error(format!("block alloc txn failed: {}", result)));
                }
                break;
            }
            txnids.push(txnid);
        }
        let fifo = zx::Fifo::from_handle_and_elem_size(
            unsafe { zx::Handle::from_raw(fifo_handle) },
            std::mem::size_of::<BlockFifoResponse>(),
        );
        RemoteBlockClient::new(fifo, txnids, info.block_size, info.block_count)
    }

    pub fn attach_vmo(&self, vmo: &zx::Vmo) -> StorageResult<VmoId> {
        let duplicate = vmo
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .map_err(|status| storage_error(status.to_string()))?;
        let mut raw = duplicate.into_raw();
        let mut vmoid = 0u16;
        let result = unsafe {
            fdio_ioctl(
                self.fd,
                IOCTL_BLOCK_ATTACH_VMO,
                &mut raw as *mut zx::sys::zx_handle_t as *const u8,
                std::mem::size_of::<zx::sys::zx_handle_t>(),
                &mut vmoid as *mut u16 as *mut u8,
                std::mem::size_of::<u16>(),
            )
        };
        if result < 0 {
            unsafe {
                zx::sys::zx_handle_close(raw);
            }
            return Err(storage_error(format!("block attach vmo failed: {}", result)));
        }
        Ok(VmoId::new(vmoid))
    }

    pub fn close_fifo(&self) -> StorageResult<()> {
        let result = unsafe {
            fdio_ioctl(
                self.fd,
                IOCTL_BLOCK_FIFO_CLOSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
            )
        };
        if result < 0 {
            return Err(storage_error(format!("block fifo close failed: {}", result)));
        }
        Ok(())
    }
}
