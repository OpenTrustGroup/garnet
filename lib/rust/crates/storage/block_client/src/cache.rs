// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::storage_error;
use crate::{BlockClient, BufferSlice, MutableBufferSlice, StorageResult, VmoId};
use fuchsia_zircon as zx;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

const VMO_SIZE: u64 = 262_144;
const CACHE_BLOCK_SIZE: u64 = 8192;
const CACHE_BLOCK_COUNT: usize = (VMO_SIZE / CACHE_BLOCK_SIZE) as usize;

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub read_count: u64,
    pub write_count: u64,
    pub cache_hits: u64,
}

struct CacheEntry {
    vmo_offset: u64,
    dirty: bool,
}

pub struct Cache {
    device: Arc<dyn BlockClient>,
    vmo: zx::Vmo,
    vmo_id: VmoId,
    map: BTreeMap<u64, CacheEntry>,
    lru: VecDeque<u64>,
    stats: Stats,
}

impl Cache {
    pub async fn new(device: Arc<dyn BlockClient>) -> StorageResult<Self> {
        if CACHE_BLOCK_SIZE % device.block_size() as u64 != 0 {
            return Err(storage_error("underlying block size not supported"));
        }
        let vmo = zx::Vmo::create(VMO_SIZE).map_err(|status| storage_error(status.to_string()))?;
        let vmo_id = device.attach_vmo(&vmo).await?;
        Ok(Self {
            device,
            vmo,
            vmo_id,
            map: BTreeMap::new(),
            lru: VecDeque::new(),
            stats: Stats::default(),
        })
    }

    fn device_size(&self) -> u64 {
        self.device.block_count() * self.device.block_size() as u64
    }

    fn validate_range(&self, offset: u64, length: usize, operation: &str) -> StorageResult<()> {
        if offset > self.device_size() || length as u64 > self.device_size() - offset {
            Err(storage_error(format!("{} exceeds device size", operation)))
        } else {
            Ok(())
        }
    }

    fn refresh_lru(&mut self, offset: u64) {
        self.lru.retain(|entry| *entry != offset);
        self.lru.push_back(offset);
    }

    async fn get_block(&mut self, offset: u64, mark_dirty: bool) -> StorageResult<(u64, bool)> {
        if let Some(entry) = self.map.get_mut(&offset) {
            self.stats.cache_hits += 1;
            if mark_dirty {
                entry.dirty = true;
            }
            let vmo_offset = entry.vmo_offset;
            self.refresh_lru(offset);
            return Ok((vmo_offset, true));
        }

        let vmo_offset = if self.map.len() < CACHE_BLOCK_COUNT {
            self.map.len() as u64 * CACHE_BLOCK_SIZE
        } else {
            let old_offset = self.lru.pop_front().ok_or_else(|| storage_error("cache LRU is empty"))?;
            let old_entry = self
                .map
                .remove(&old_offset)
                .ok_or_else(|| storage_error("cache entry is missing"))?;
            if old_entry.dirty {
                self.stats.write_count += 1;
                self.device
                    .write_at(
                        BufferSlice::new_with_vmo_id(
                            &self.vmo_id,
                            old_entry.vmo_offset,
                            std::cmp::min(CACHE_BLOCK_SIZE, self.device_size() - old_offset),
                        ),
                        old_offset,
                    )
                    .await?;
            }
            old_entry.vmo_offset
        };
        Ok((vmo_offset, false))
    }

    async fn read_block(&mut self, offset: u64, mark_dirty: bool) -> StorageResult<u64> {
        let (vmo_offset, hit) = self.get_block(offset, mark_dirty).await?;
        if !hit {
            self.stats.read_count += 1;
            self.device
                .read_at(
                    MutableBufferSlice::new_with_vmo_id(
                        &self.vmo_id,
                        vmo_offset,
                        std::cmp::min(CACHE_BLOCK_SIZE, self.device_size() - offset),
                    ),
                    offset,
                )
                .await?;
            self.map.insert(offset, CacheEntry { vmo_offset, dirty: mark_dirty });
            self.refresh_lru(offset);
        }
        Ok(vmo_offset)
    }

    pub async fn read_at(&mut self, mut buf: &mut [u8], offset: u64) -> StorageResult<()> {
        self.validate_range(offset, buf.len(), "read")?;
        let mut aligned_offset = offset - offset % CACHE_BLOCK_SIZE;
        let end = offset + buf.len() as u64;
        if aligned_offset < offset {
            let vmo_offset = self.read_block(aligned_offset, false).await?;
            let to_copy = std::cmp::min(aligned_offset + CACHE_BLOCK_SIZE, end) - offset;
            self.vmo
                .read(&mut buf[..to_copy as usize], vmo_offset + offset - aligned_offset)
                .map_err(|status| storage_error(status.to_string()))?;
            aligned_offset += CACHE_BLOCK_SIZE;
            buf = &mut buf[to_copy as usize..];
        }
        while aligned_offset + CACHE_BLOCK_SIZE <= end {
            let vmo_offset = self.read_block(aligned_offset, false).await?;
            self.vmo
                .read(&mut buf[..CACHE_BLOCK_SIZE as usize], vmo_offset)
                .map_err(|status| storage_error(status.to_string()))?;
            aligned_offset += CACHE_BLOCK_SIZE;
            buf = &mut buf[CACHE_BLOCK_SIZE as usize..];
        }
        if end > aligned_offset {
            let vmo_offset = self.read_block(aligned_offset, false).await?;
            self.vmo.read(buf, vmo_offset).map_err(|status| storage_error(status.to_string()))?;
        }
        Ok(())
    }

    pub async fn write_at(&mut self, mut buf: &[u8], offset: u64) -> StorageResult<()> {
        self.validate_range(offset, buf.len(), "write")?;
        let mut aligned_offset = offset - offset % CACHE_BLOCK_SIZE;
        let end = offset + buf.len() as u64;
        if aligned_offset < offset {
            let vmo_offset = self.read_block(aligned_offset, true).await?;
            let to_copy = std::cmp::min(aligned_offset + CACHE_BLOCK_SIZE, end) - offset;
            self.vmo
                .write(&buf[..to_copy as usize], vmo_offset + offset - aligned_offset)
                .map_err(|status| storage_error(status.to_string()))?;
            aligned_offset += CACHE_BLOCK_SIZE;
            buf = &buf[to_copy as usize..];
        }
        while aligned_offset + CACHE_BLOCK_SIZE <= end {
            let (vmo_offset, hit) = self.get_block(aligned_offset, true).await?;
            self.vmo
                .write(&buf[..CACHE_BLOCK_SIZE as usize], vmo_offset)
                .map_err(|status| storage_error(status.to_string()))?;
            if !hit {
                self.map.insert(aligned_offset, CacheEntry { vmo_offset, dirty: true });
                self.refresh_lru(aligned_offset);
            }
            aligned_offset += CACHE_BLOCK_SIZE;
            buf = &buf[CACHE_BLOCK_SIZE as usize..];
        }
        if end > aligned_offset {
            let vmo_offset = self.read_block(aligned_offset, true).await?;
            self.vmo.write(buf, vmo_offset).map_err(|status| storage_error(status.to_string()))?;
        }
        Ok(())
    }

    pub async fn flush(&mut self) -> StorageResult<()> {
        let offsets: Vec<u64> = self.map.keys().copied().collect();
        for offset in offsets {
            if self.map.get(&offset).map_or(false, |entry| entry.dirty) {
                let vmo_offset = self.map.get(&offset).unwrap().vmo_offset;
                self.stats.write_count += 1;
                self.device
                    .write_at(
                        BufferSlice::new_with_vmo_id(
                            &self.vmo_id,
                            vmo_offset,
                            std::cmp::min(CACHE_BLOCK_SIZE, self.device_size() - offset),
                        ),
                        offset,
                    )
                    .await?;
                self.map.get_mut(&offset).unwrap().dirty = false;
            }
        }
        Ok(())
    }

    pub async fn flush_device(&self) -> StorageResult<()> {
        self.device.flush().await
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn device(&self) -> &dyn BlockClient {
        &*self.device
    }

    pub async fn close(mut self) -> StorageResult<()> {
        self.flush().await?;
        self.device.detach_vmo(self.vmo_id.take()).await
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        if self.vmo_id.is_valid() {
            self.vmo_id.take().into_id();
        }
    }
}
