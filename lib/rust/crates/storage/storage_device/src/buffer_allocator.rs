// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::buffer::Buffer;
use std::any::Any;
use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Mutex;

/// BufferSource is a contiguous range of memory which may have some special properties (such as
/// being contained within a special memory region that can be used for block transactions, e.g.
/// a VMO).
/// This is the backing of a BufferAllocator which the allocator uses to create Buffer objects.
pub trait BufferSource: Any + std::fmt::Debug + Send + Sync {
    /// Returns the capacity of the BufferSource.
    fn size(&self) -> usize;
    /// Returns a mutable slice covering |range| in the BufferSource.
    /// Panics if |range| exceeds |self.size()|.
    unsafe fn sub_slice(&self, range: &Range<usize>) -> &mut [u8];
    fn as_any(&self) -> &dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
}

/// A basic heap-backed memory source.
#[derive(Debug)]
pub struct MemBufferSource {
    // We use an UnsafeCell here because we need interior mutability of the buffer (to hand out
    // mutable slices to it in |buffer()|), but don't want to pay the cost of wrapping the buffer in
    // a Mutex. We must guarantee that the Buffer objects we hand out don't overlap, but that is
    // already a requirement for correctness.
    data: UnsafeCell<Vec<u8>>,
}

// Safe because none of the fields in MemBufferSource are modified, except the contents of |data|,
// but that is managed by the BufferAllocator.
unsafe impl Sync for MemBufferSource {}

impl MemBufferSource {
    pub fn new(size: usize) -> Self {
        Self { data: UnsafeCell::new(vec![0; size]) }
    }
}

impl BufferSource for MemBufferSource {
    fn size(&self) -> usize {
        unsafe { (&*self.data.get()).len() }
    }

    unsafe fn sub_slice(&self, range: &Range<usize>) -> &mut [u8] {
        if range.start > self.size() || range.end > self.size() || range.start > range.end {
            panic!("Invalid range {:?} (BufferSource is {} bytes)", range, self.size());
        }
        &mut (&mut *self.data.get())[range.clone()]
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[derive(Debug)]
struct Inner {
    free_ranges: Vec<Range<usize>>,
    allocation_map: BTreeMap<usize, usize>,
}

#[derive(Debug)]
pub struct BufferAllocator {
    block_size: usize,
    source: Box<dyn BufferSource>,
    inner: Mutex<Inner>,
}

fn round_down(value: usize, granularity: usize) -> usize {
    value - value % granularity
}

fn round_up(value: usize, granularity: usize) -> usize {
    if value == 0 {
        return 0;
    }
    round_down(value + granularity - 1, granularity)
}

impl BufferAllocator {
    pub fn new(block_size: usize, source: Box<dyn BufferSource>) -> Self {
        assert!(block_size > 0);
        assert!(block_size.is_power_of_two());
        let size = round_down(source.size(), block_size);
        assert!(size >= block_size);
        Self {
            block_size,
            source,
            inner: Mutex::new(Inner {
                free_ranges: vec![0..size],
                allocation_map: BTreeMap::new(),
            }),
        }
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn buffer_source(&self) -> &dyn BufferSource {
        self.source.as_ref()
    }

    /// Takes the buffer source from the allocator and consumes the allocator.
    pub fn take_buffer_source(self) -> Box<dyn BufferSource> {
        self.source
    }

    /// Allocates a Buffer with capacity for |size| bytes. Panics if the allocation cannot be
    /// satisfied.
    ///
    /// The allocated buffer will be block-aligned and the padding up to block alignment can also
    /// be used by the buffer.
    // TODO(jfsulliv): Wait until a buffer is free, rather than asserting.
    pub fn allocate_buffer(&self, size: usize) -> Buffer<'_> {
        self.try_allocate_buffer(size).expect("Unable to allocate buffer")
    }

    /// Like |allocate_buffer|, but returns None if the allocation cannot be satisfied.
    pub fn try_allocate_buffer(&self, size: usize) -> Option<Buffer<'_>> {
        let allocated_size = round_up(size.max(1), self.block_size);
        if allocated_size > self.source.size() {
            panic!(
                "Allocation of {} bytes would exceed limit {}",
                allocated_size,
                self.source.size()
            );
        }

        let mut inner = self.inner.lock().unwrap();
        let index = inner
            .free_ranges
            .iter()
            .position(|range| range.end - range.start >= allocated_size)?;
        let range = inner.free_ranges.remove(index);
        let allocated = range.start..range.start + allocated_size;
        if allocated.end < range.end {
            inner.free_ranges.insert(index, allocated.end..range.end);
        }
        inner.allocation_map.insert(allocated.start, allocated_size);
        let visible = allocated.start..allocated.start + size;

        Some(Buffer::new(unsafe { self.source.sub_slice(&visible) }, visible, self))
    }

    pub(super) fn free_buffer(&self, range: Range<usize>) {
        let mut inner = self.inner.lock().unwrap();
        let allocated_size = inner
            .allocation_map
            .remove(&range.start)
            .expect("No allocation record found for buffer");
        let mut freed = range.start..range.start + allocated_size;
        let mut index = 0;
        while index < inner.free_ranges.len() {
            let current = inner.free_ranges[index].clone();
            if current.end == freed.start {
                freed.start = current.start;
                inner.free_ranges.remove(index);
                continue;
            }
            if current.start == freed.end {
                freed.end = current.end;
                inner.free_ranges.remove(index);
                continue;
            }
            index += 1;
        }
        let insert_at = inner
            .free_ranges
            .iter()
            .position(|range| range.start > freed.start)
            .unwrap_or(inner.free_ranges.len());
        inner.free_ranges.insert(insert_at, freed);
    }
}
