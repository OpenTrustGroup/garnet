// Copyright 2026 Open Trust Group. All rights reserved.

use crate::block_fd::{ioctl, BlockDeviceFile, IOCTL_KIND_DEFAULT};
use crate::{storage_error, StorageResult};
use fuchsia_zircon as zx;
use remote_block_device::{RemoteBlockClient, VmoId};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::thread;
use std::time::{Duration, Instant};

pub use crate::block_fd::BlockInfo;

const IOCTL_FAMILY_RAMDISK: i32 = 0x22;
const IOCTL_RAMDISK_CONFIG: i32 = ioctl(IOCTL_KIND_DEFAULT, IOCTL_FAMILY_RAMDISK, 1);
const IOCTL_RAMDISK_UNLINK: i32 = ioctl(IOCTL_KIND_DEFAULT, IOCTL_FAMILY_RAMDISK, 2);
const RAMCTL_PATH: &str = "/dev/misc/ramctl";
const NAME_MAX: usize = 255;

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

#[repr(C)]
struct RamdiskConfig {
    blk_size: u64,
    blk_count: u64,
}

#[repr(C)]
struct RamdiskConfigResponse {
    name: [u8; NAME_MAX + 1],
}

impl Default for RamdiskConfigResponse {
    fn default() -> Self {
        Self { name: [0; NAME_MAX + 1] }
    }
}

pub struct Ramdisk {
    path: String,
    file: File,
}

impl Ramdisk {
    pub fn create(block_size: u64, block_count: u64) -> StorageResult<Self> {
        let ramctl = OpenOptions::new()
            .read(true)
            .write(true)
            .open(RAMCTL_PATH)
            .map_err(|error| storage_error(format!("open {} failed: {}", RAMCTL_PATH, error)))?;
        let config = RamdiskConfig { blk_size: block_size, blk_count: block_count };
        let mut response = RamdiskConfigResponse::default();
        let result = unsafe {
            fdio_ioctl(
                ramctl.as_raw_fd(),
                IOCTL_RAMDISK_CONFIG,
                &config as *const RamdiskConfig as *const u8,
                std::mem::size_of::<RamdiskConfig>(),
                &mut response as *mut RamdiskConfigResponse as *mut u8,
                std::mem::size_of::<RamdiskConfigResponse>(),
            )
        };
        if result < 0 {
            return Err(storage_error(format!("ramdisk config failed: {}", result)));
        }
        let name = std::str::from_utf8(&response.name[..result as usize])
            .map_err(|error| storage_error(format!("ramdisk name is not UTF-8: {}", error)))?;
        let path = format!("{}/{}/block", RAMCTL_PATH, name);
        let file = wait_for_block_file(&path)?;
        Ok(Self { path, file })
    }

    // A ramdisk answers the generic block ioctls through the same block core driver as any other
    // block device, so they are issued through BlockDeviceFile rather than reimplemented here.
    // Only IOCTL_RAMDISK_CONFIG and IOCTL_RAMDISK_UNLINK are specific to the ramdisk driver.
    fn block_device(&self) -> BlockDeviceFile {
        BlockDeviceFile::from_raw_fd(self.file.as_raw_fd())
    }

    pub fn block_info(&self) -> StorageResult<BlockInfo> {
        self.block_device().block_info()
    }

    pub fn remote_block_client(&self) -> StorageResult<RemoteBlockClient> {
        self.block_device().remote_block_client()
    }

    pub fn attach_vmo(&self, vmo: &zx::Vmo) -> StorageResult<VmoId> {
        self.block_device().attach_vmo(vmo)
    }

    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for Ramdisk {
    fn drop(&mut self) {
        let _ = self.block_device().close_fifo();
        unsafe {
            fdio_ioctl(
                self.file.as_raw_fd(),
                IOCTL_RAMDISK_UNLINK,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
            );
        }
    }
}

fn wait_for_block_file(path: &str) -> StorageResult<File> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => return Ok(file),
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(storage_error(format!("open {} failed: {}", path, error))),
        }
    }
}
