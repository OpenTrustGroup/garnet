// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::storage_error;
use crate::{BlockClient, BoxFuture, BufferSlice, MutableBufferSlice, StorageResult, VmoId};
use fuchsia_zircon as zx;
use fuchsia_zircon::HandleBased;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

const BLOCK_VMOID_INVALID: u16 = 0;

type VmoRegistry = BTreeMap<u16, zx::Vmo>;

struct Inner {
    data: Vec<u8>,
    vmo_registry: VmoRegistry,
}

/// A fake instance of BlockClient for use in tests.
pub struct FakeBlockClient {
    inner: Mutex<Inner>,
    block_size: u32,
    flush_count: AtomicU32,
}

impl FakeBlockClient {
    pub fn new(block_size: u32, block_count: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                data: vec![0; block_size as usize * block_count],
                vmo_registry: BTreeMap::new(),
            }),
            block_size,
            flush_count: AtomicU32::new(0),
        }
    }

    pub fn flush_count(&self) -> u32 {
        self.flush_count.load(Ordering::Relaxed)
    }
}

impl BlockClient for FakeBlockClient {
    fn attach_vmo<'a>(&'a self, vmo: &'a zx::Vmo) -> BoxFuture<'a, StorageResult<VmoId>> {
        Box::pin(async move {
            let vmo = vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .map_err(|status| storage_error(status.to_string()))?;
            let mut inner = self.inner.lock().unwrap();
            for id in (BLOCK_VMOID_INVALID + 1)..u16::MAX {
                if !inner.vmo_registry.contains_key(&id) {
                    inner.vmo_registry.insert(id, vmo);
                    return Ok(VmoId::new(id));
                }
            }
            Err(storage_error("Out of vmoids"))
        })
    }

    fn detach_vmo<'a>(&'a self, vmo_id: VmoId) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            let mut inner = self.inner.lock().unwrap();
            let id = vmo_id.into_id();
            if inner.vmo_registry.remove(&id).is_none() {
                Err(storage_error(format!("Removed nonexistent vmoid {}", id)))
            } else {
                Ok(())
            }
        })
    }

    fn read_at<'a>(
        &'a self,
        buffer_slice: MutableBufferSlice<'a>,
        device_offset: u64,
    ) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            if device_offset % self.block_size as u64 != 0 {
                return Err(storage_error("bad alignment"));
            }
            let device_offset = device_offset as usize;
            let inner = self.inner.lock().unwrap();
            match buffer_slice {
                MutableBufferSlice::VmoId { vmo_id, offset, length } => {
                    if offset % self.block_size as u64 != 0 || length % self.block_size as u64 != 0 {
                        return Err(storage_error("bad alignment"));
                    }
                    let vmo = inner
                        .vmo_registry
                        .get(&vmo_id.id())
                        .ok_or_else(|| storage_error("invalid vmoid"))?;
                    vmo.write(&inner.data[device_offset..device_offset + length as usize], offset)
                        .map_err(|status| storage_error(status.to_string()))
                }
                MutableBufferSlice::Memory(slice) => {
                    let len = slice.len();
                    if device_offset + len > inner.data.len() {
                        return Err(storage_error("invalid range"));
                    }
                    slice.copy_from_slice(&inner.data[device_offset..device_offset + len]);
                    Ok(())
                }
            }
        })
    }

    fn write_at<'a>(
        &'a self,
        buffer_slice: BufferSlice<'a>,
        device_offset: u64,
    ) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            if device_offset % self.block_size as u64 != 0 {
                return Err(storage_error("bad alignment"));
            }
            let device_offset = device_offset as usize;
            let mut inner = self.inner.lock().unwrap();
            match buffer_slice {
                BufferSlice::VmoId { vmo_id, offset, length } => {
                    if offset % self.block_size as u64 != 0 || length % self.block_size as u64 != 0 {
                        return Err(storage_error("bad alignment"));
                    }
                    let vmo = inner
                        .vmo_registry
                        .get(&vmo_id.id())
                        .ok_or_else(|| storage_error("invalid vmoid"))?;
                    let end = device_offset + length as usize;
                    let mut scratch = vec![0; length as usize];
                    vmo.read(&mut scratch, offset)
                        .map_err(|status| storage_error(status.to_string()))?;
                    inner.data[device_offset..end].copy_from_slice(&scratch);
                    Ok(())
                }
                BufferSlice::Memory(slice) => {
                    let len = slice.len();
                    if device_offset + len > inner.data.len() {
                        return Err(storage_error("invalid range"));
                    }
                    inner.data[device_offset..device_offset + len].copy_from_slice(slice);
                    Ok(())
                }
            }
        })
    }

    fn flush<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            self.flush_count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.inner.lock().unwrap().data.len() as u64 / self.block_size as u64
    }

    fn is_connected(&self) -> bool {
        true
    }
}
