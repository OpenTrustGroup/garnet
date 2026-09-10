// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_async::{self as fasync, ReadableHandle, WritableHandle, RWHandle};
use fuchsia_zircon as zx;
use fuchsia_zircon::{AsHandleRef, HandleBased};
use futures::ready;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

pub mod cache;
pub mod testing;

pub use cache::Cache;
pub use testing::FakeBlockClient;

// Upstream's BlockClient trait uses `async fn` via the async-trait proc-macro. In this 2018
// tree a proc-macro dependency of a library crate does not propagate to downstream consumers
// under the GN rustc rules, so a crate that depends on this one fails to load its rlib. The
// device-layer traits therefore return explicit boxed futures, which is what async-trait
// desugars to, matching storage_device::Device. The error type stays anyhow-backed through
// the alias below.
pub type StorageResult<T> = Result<T, anyhow::Error>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) fn storage_error(message: impl Into<String>) -> anyhow::Error {
    anyhow::anyhow!("{}", message.into())
}

pub const BLOCK_VMOID_INVALID: u16 = 0;
pub const BLOCKIO_READ: u32 = 0x00000001;
pub const BLOCKIO_WRITE: u32 = 0x00000002;
pub const BLOCKIO_FLUSH: u32 = 0x00000003;
pub const BLOCKIO_CLOSE_VMO: u32 = 0x00000004;
pub const BLOCKIO_OP_MASK: u32 = 0x000000ff;
pub const BLOCKIO_BARRIER_BEFORE: u32 = 0x00000100;
pub const BLOCKIO_BARRIER_AFTER: u32 = 0x00000200;
pub const BLOCKIO_TXN_END: u32 = 0x00000400;
pub const BLOCKIO_FLAG_MASK: u32 = 0x0000ff00;
pub const BLOCK_FIFO_MAX_DEPTH: usize = 4096 / mem::size_of::<BlockFifoRequest>();
pub const MAX_TXN_COUNT: usize = 256;
pub const TXNID_INVALID: u16 = 0xffff;

pub enum BufferSlice<'a> {
    VmoId { vmo_id: &'a VmoId, offset: u64, length: u64 },
    Memory(&'a [u8]),
}

impl<'a> BufferSlice<'a> {
    pub fn new_with_vmo_id(vmo_id: &'a VmoId, offset: u64, length: u64) -> Self {
        BufferSlice::VmoId { vmo_id, offset, length }
    }
}

impl<'a> From<&'a [u8]> for BufferSlice<'a> {
    fn from(buf: &'a [u8]) -> Self {
        BufferSlice::Memory(buf)
    }
}

pub enum MutableBufferSlice<'a> {
    VmoId { vmo_id: &'a VmoId, offset: u64, length: u64 },
    Memory(&'a mut [u8]),
}

impl<'a> MutableBufferSlice<'a> {
    pub fn new_with_vmo_id(vmo_id: &'a VmoId, offset: u64, length: u64) -> Self {
        MutableBufferSlice::VmoId { vmo_id, offset, length }
    }
}

impl<'a> From<&'a mut [u8]> for MutableBufferSlice<'a> {
    fn from(buf: &'a mut [u8]) -> Self {
        MutableBufferSlice::Memory(buf)
    }
}

/// Wraps a vmo-id. Will panic if you forget to detach.
#[derive(Debug)]
pub struct VmoId(AtomicU16);

impl VmoId {
    pub fn new(id: u16) -> Self {
        Self(AtomicU16::new(id))
    }

    pub fn take(&self) -> Self {
        Self(AtomicU16::new(self.0.swap(BLOCK_VMOID_INVALID, Ordering::Relaxed)))
    }

    pub fn is_valid(&self) -> bool {
        self.id() != BLOCK_VMOID_INVALID
    }

    pub fn into_id(self) -> u16 {
        self.0.swap(BLOCK_VMOID_INVALID, Ordering::Relaxed)
    }

    pub fn id(&self) -> u16 {
        self.0.load(Ordering::Relaxed)
    }
}

impl Drop for VmoId {
    fn drop(&mut self) {
        assert_eq!(
            self.0.load(Ordering::Relaxed),
            BLOCK_VMOID_INVALID,
            "Did you forget to detach?"
        );
    }
}

/// Most users will use the RemoteBlockClient instantiation of this trait.
pub trait BlockClient: Send + Sync {
    /// Attaches the given VMO to the device.
    fn attach_vmo<'a>(&'a self, vmo: &'a zx::Vmo) -> BoxFuture<'a, StorageResult<VmoId>>;
    /// Detaches the given vmo-id from the device.
    fn detach_vmo<'a>(&'a self, vmo_id: VmoId) -> BoxFuture<'a, StorageResult<()>>;
    /// Reads from the device at |device_offset| into the given buffer slice.
    fn read_at<'a>(
        &'a self,
        buffer_slice: MutableBufferSlice<'a>,
        device_offset: u64,
    ) -> BoxFuture<'a, StorageResult<()>>;
    /// Writes the data in |buffer_slice| to the device.
    fn write_at<'a>(
        &'a self,
        buffer_slice: BufferSlice<'a>,
        device_offset: u64,
    ) -> BoxFuture<'a, StorageResult<()>>;
    /// Sends a flush request to the underlying block device.
    fn flush<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>>;
    /// Closes the fifo.
    fn close<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>>;
    /// Returns the block size of the device.
    fn block_size(&self) -> u32;
    /// Returns the size, in blocks, of the device.
    fn block_count(&self) -> u64;
    /// Returns true if the remote fifo is still connected.
    fn is_connected(&self) -> bool;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BlockFifoRequest {
    pub txnid: u16,
    pub vmoid: u16,
    pub opcode: u32,
    pub length: u64,
    pub vmo_offset: u64,
    pub dev_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BlockFifoResponse {
    pub txnid: u16,
    pub reserved0: u16,
    pub status: i32,
    pub count: u32,
    pub reserved1: u32,
    pub reserved2: u64,
    pub reserved3: u64,
}

// An async wrapper over the raw 2018 block FIFO.  Upstream uses fasync::Fifo for this, but that
// wrapper is not imported in this tree (fuchsia_async marks it PORT-BLOCKED), so the non-blocking
// poll_read/poll_write are built directly on RWHandle -- the same primitive the ported Socket
// wrapper uses.  This keeps the FIFO exchange from blocking an executor thread.
struct AsyncFifo(RWHandle<zx::Fifo>);

impl AsyncFifo {
    fn new(fifo: zx::Fifo) -> Result<Self, zx::Status> {
        Ok(AsyncFifo(RWHandle::new(fifo)?))
    }

    // Reads a single response, registering for wakeup if none is ready yet.
    fn poll_read(&self, cx: &mut Context<'_>) -> Poll<Result<BlockFifoResponse, zx::Status>> {
        ready!(self.0.poll_readable(cx))?;
        let mut response = BlockFifoResponse::default();
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut response as *mut BlockFifoResponse as *mut u8,
                mem::size_of::<BlockFifoResponse>(),
            )
        };
        loop {
            match self.0.get_ref().read_old(bytes) {
                Ok(_) => return Poll::Ready(Ok(response)),
                Err(zx::Status::SHOULD_WAIT) => ready!(self.0.need_readable(cx)?),
                Err(status) => return Poll::Ready(Err(status)),
            }
        }
    }

    // Writes as many of `requests` as the FIFO accepts, returning the element count written.
    fn poll_write(
        &self,
        cx: &mut Context<'_>,
        requests: &[BlockFifoRequest],
    ) -> Poll<Result<usize, zx::Status>> {
        ready!(self.0.poll_writable(cx))?;
        let bytes = unsafe {
            std::slice::from_raw_parts(
                requests.as_ptr() as *const u8,
                requests.len() * mem::size_of::<BlockFifoRequest>(),
            )
        };
        loop {
            match self.0.get_ref().write_old(bytes) {
                // write_old reports bytes written; convert back to an element count.
                Ok(written) => {
                    return Poll::Ready(Ok(written / mem::size_of::<BlockFifoRequest>()))
                }
                Err(zx::Status::SHOULD_WAIT) => ready!(self.0.need_writable(cx)?),
                Err(status) => return Poll::Ready(Err(status)),
            }
        }
    }
}

#[derive(Default)]
struct RequestState {
    // The block-server status once the response has been demultiplexed to this txnid.
    result: Option<i32>,
    waker: Option<Waker>,
    // Set when the awaiting send() was cancelled while its response was still outstanding.  The
    // txnid must not return to the pool until the poller drains that response, or a reused txnid
    // could be matched to the stale response.
    abandoned: bool,
}

// Shared state driving concurrent block I/O.  Upstream demultiplexes responses by request_id; the
// 2018 server echoes the request's txnid instead and only has a fixed pool of them
// (IOCTL_BLOCK_ALLOC_TXN, up to MAX_TXN_COUNT), so we hand txnids out of a free list and key the
// in-flight map on txnid.  Multiple transactions are in flight at once and no lock is held across
// the FIFO round-trip.
struct FifoState {
    // The async FIFO; taken once the client is terminated.
    fifo: Option<AsyncFifo>,
    // Txnids available for new transactions.
    free_txnids: Vec<u16>,
    // Tasks blocked because the txnid pool is exhausted (backpressure).
    txnid_waiters: VecDeque<Waker>,
    // Requests queued to be written to the FIFO.
    queue: VecDeque<BlockFifoRequest>,
    // In-flight transactions, keyed by txnid.
    map: HashMap<u16, RequestState>,
    // Waker for the FifoPoller.
    poller_waker: Option<Waker>,
}

impl FifoState {
    // Returns a txnid to the pool and wakes every task waiting for one.  Waiters only exist while
    // the pool is exhausted; waking all of them (rather than a single one) ensures a cancelled or
    // otherwise dead waker cannot strand a live waiter while a txnid is available.
    fn release_txnid(&mut self, txnid: u16) {
        self.free_txnids.push(txnid);
        for waker in self.txnid_waiters.drain(..) {
            waker.wake();
        }
    }

    fn terminate(&mut self) {
        self.fifo.take();
        for (_, request_state) in self.map.iter_mut() {
            request_state.result.get_or_insert(zx::Status::CANCELED.into_raw());
            if let Some(waker) = request_state.waker.take() {
                waker.wake();
            }
        }
        for waker in self.txnid_waiters.drain(..) {
            waker.wake();
        }
        if let Some(waker) = self.poller_waker.take() {
            waker.wake();
        }
    }

    // Writes queued requests to the FIFO.  Returns true if polling should terminate.
    fn poll_send_requests(&mut self, cx: &mut Context<'_>) -> bool {
        let fifo = match self.fifo.as_ref() {
            Some(fifo) => fifo,
            None => return true,
        };
        loop {
            let slice = self.queue.as_slices().0;
            if slice.is_empty() {
                return false;
            }
            match fifo.poll_write(cx, slice) {
                Poll::Ready(Ok(sent)) => {
                    self.queue.drain(0..sent);
                }
                Poll::Ready(Err(_)) => {
                    self.terminate();
                    return true;
                }
                Poll::Pending => return false,
            }
        }
    }
}

type FifoStateRef = Arc<Mutex<FifoState>>;

// Owns a txnid for the lifetime of one transaction and guarantees its release even if the send()
// future is cancelled.  On drop it reclaims the txnid immediately when the response has already
// arrived (or was never sent), and otherwise marks the in-flight entry abandoned so the poller
// reclaims the txnid once the outstanding response drains.
struct Transaction {
    txnid: u16,
    fifo_state: FifoStateRef,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        let mut state = self.fifo_state.lock().unwrap();
        let reclaim = match state.map.get_mut(&self.txnid) {
            Some(request_state) => {
                if request_state.result.is_some() {
                    true
                } else {
                    request_state.abandoned = true;
                    request_state.waker = None;
                    false
                }
            }
            // Never entered the in-flight map (cancelled before the request was queued): no
            // response will arrive, so reclaim immediately.
            None => true,
        };
        if reclaim {
            state.map.remove(&self.txnid);
            state.release_txnid(self.txnid);
        }
    }
}

// Resolves once the FifoPoller has demultiplexed the response for the transaction's txnid.
struct ResponseFuture<'a> {
    transaction: &'a Transaction,
}

impl Future for ResponseFuture<'_> {
    type Output = StorageResult<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let txnid = self.transaction.txnid;
        let mut state = self.transaction.fifo_state.lock().unwrap();
        let request_state = state.map.get_mut(&txnid).unwrap();
        if let Some(status) = request_state.result {
            let status = zx::Status::from_raw(status);
            if status == zx::Status::OK {
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(storage_error(format!("block server status={}", status))))
            }
        } else {
            request_state.waker.replace(cx.waker().clone());
            Poll::Pending
        }
    }
}

// Resolves to a free txnid, waiting if the pool is exhausted.
struct AcquireTxnid {
    fifo_state: FifoStateRef,
}

impl Future for AcquireTxnid {
    type Output = StorageResult<u16>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.fifo_state.lock().unwrap();
        if state.fifo.is_none() {
            return Poll::Ready(Err(storage_error("block fifo closed")));
        }
        if let Some(txnid) = state.free_txnids.pop() {
            Poll::Ready(Ok(txnid))
        } else {
            state.txnid_waiters.push_back(cx.waker().clone());
            Poll::Pending
        }
    }
}

// The single task that drives the FIFO: it flushes queued requests and reads responses, waking the
// matching ResponseFuture by the echoed txnid.
struct FifoPoller {
    fifo_state: FifoStateRef,
}

impl Future for FifoPoller {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.fifo_state.lock().unwrap();
        if state.poll_send_requests(cx) {
            return Poll::Ready(());
        }
        loop {
            // Reading returns an owned Poll so the borrow of state.fifo ends before we touch
            // state.map / state.terminate below.
            let poll = state.fifo.as_ref().unwrap().poll_read(cx);
            match poll {
                Poll::Ready(Ok(response)) => {
                    let txnid = response.txnid;
                    // If the txnid isn't in the map the transaction guard already reclaimed it, so
                    // drop the response.  If the entry is present but abandoned, the awaiter was
                    // cancelled: drain the stale response and return the txnid to the pool now that
                    // the wire is clean for it.  Otherwise deliver the status to the awaiter.
                    let reclaim = match state.map.get_mut(&txnid) {
                        Some(request_state) => {
                            if request_state.abandoned {
                                true
                            } else {
                                request_state.result.replace(response.status);
                                if let Some(waker) = request_state.waker.take() {
                                    waker.wake();
                                }
                                false
                            }
                        }
                        None => false,
                    };
                    if reclaim {
                        state.map.remove(&txnid);
                        state.release_txnid(txnid);
                    }
                }
                Poll::Ready(Err(_)) => {
                    state.terminate();
                    return Poll::Ready(());
                }
                Poll::Pending => break,
            }
        }
        state.poller_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

pub struct RemoteBlockClient {
    block_size: u32,
    block_count: u64,
    fifo_state: FifoStateRef,
    connected: Mutex<bool>,
}

impl RemoteBlockClient {
    /// Creates a client from the block FIFO and a pool of pre-allocated txnids (one per concurrent
    /// transaction to allow).  Must be called on a fuchsia_async executor: it wraps the FIFO for
    /// async I/O and spawns the response poller.
    pub fn new(
        fifo: zx::Fifo,
        txnids: Vec<u16>,
        block_size: u32,
        block_count: u64,
    ) -> StorageResult<Self> {
        let fifo = AsyncFifo::new(fifo)
            .map_err(|status| storage_error(format!("block fifo async wrap failed: {}", status)))?;
        let fifo_state = Arc::new(Mutex::new(FifoState {
            fifo: Some(fifo),
            free_txnids: txnids,
            txnid_waiters: VecDeque::new(),
            queue: VecDeque::new(),
            map: HashMap::new(),
            poller_waker: None,
        }));
        fasync::Task::spawn(FifoPoller { fifo_state: fifo_state.clone() }).detach();
        Ok(Self { block_size, block_count, fifo_state, connected: Mutex::new(true) })
    }

    fn to_blocks(&self, bytes: u64) -> StorageResult<u64> {
        if bytes % self.block_size as u64 != 0 {
            return Err(storage_error("bad alignment"));
        }
        Ok(bytes / self.block_size as u64)
    }

    // Sends a single-request transaction and awaits its response.  A distinct txnid is used per
    // in-flight transaction so responses demultiplex without holding a lock across the round-trip.
    async fn send(&self, mut request: BlockFifoRequest) -> StorageResult<()> {
        let txnid = AcquireTxnid { fifo_state: self.fifo_state.clone() }.await?;
        // From here the txnid is owned by `transaction`, whose Drop returns it to the pool (or
        // defers reclaim to the poller) even if this future is cancelled.
        let transaction = Transaction { txnid, fifo_state: self.fifo_state.clone() };
        request.txnid = txnid;
        // The 2018 server emits one response per txnid transaction when it sees BLOCKIO_TXN_END.
        request.opcode = (request.opcode & BLOCKIO_OP_MASK) | BLOCKIO_TXN_END;
        {
            let mut state = self.fifo_state.lock().unwrap();
            if state.fifo.is_none() {
                return Err(storage_error("block fifo closed"));
            }
            state.map.insert(txnid, RequestState::default());
            state.queue.push_back(request);
            if let Some(waker) = state.poller_waker.clone() {
                state.poll_send_requests(&mut Context::from_waker(&waker));
            }
        }
        ResponseFuture { transaction: &transaction }.await
    }
}

impl Drop for RemoteBlockClient {
    fn drop(&mut self) {
        // If the client is dropped without close(), terminate so the detached poller task and the
        // FIFO handle don't leak: this takes the FIFO (closing it) and wakes the poller, which
        // then completes and releases its FifoState reference.  Idempotent with close().
        self.fifo_state.lock().unwrap().terminate();
    }
}

impl BlockClient for RemoteBlockClient {
    // Attaching registers a VMO handle with the block server, which takes IOCTL_BLOCK_ATTACH_VMO
    // on the device fd.  A FIFO carries fixed-size records and cannot transfer a handle, and this
    // client holds only the FIFO, so the caller has to attach through the fd it opened the device
    // with.  Detaching is a FIFO opcode because releasing a vmoid needs no handle.
    fn attach_vmo<'a>(&'a self, _vmo: &'a zx::Vmo) -> BoxFuture<'a, StorageResult<VmoId>> {
        Box::pin(async {
            Err(storage_error("attach_vmo needs the device fd: use BlockDeviceFile::attach_vmo"))
        })
    }

    fn detach_vmo<'a>(&'a self, vmo_id: VmoId) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            self.send(BlockFifoRequest {
                vmoid: vmo_id.into_id(),
                opcode: BLOCKIO_CLOSE_VMO,
                ..BlockFifoRequest::default()
            })
            .await
        })
    }

    fn read_at<'a>(
        &'a self,
        buffer_slice: MutableBufferSlice<'a>,
        device_offset: u64,
    ) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            match buffer_slice {
                MutableBufferSlice::VmoId { vmo_id, offset, length } => {
                    self.send(BlockFifoRequest {
                        vmoid: vmo_id.id(),
                        opcode: BLOCKIO_READ,
                        length: self.to_blocks(length)?,
                        vmo_offset: self.to_blocks(offset)?,
                        dev_offset: self.to_blocks(device_offset)?,
                        ..BlockFifoRequest::default()
                    })
                    .await
                }
                MutableBufferSlice::Memory(_) => {
                    Err(storage_error("remote memory slices require a temporary VMO"))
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
            match buffer_slice {
                BufferSlice::VmoId { vmo_id, offset, length } => {
                    self.send(BlockFifoRequest {
                        vmoid: vmo_id.id(),
                        opcode: BLOCKIO_WRITE,
                        length: self.to_blocks(length)?,
                        vmo_offset: self.to_blocks(offset)?,
                        dev_offset: self.to_blocks(device_offset)?,
                        ..BlockFifoRequest::default()
                    })
                    .await
                }
                BufferSlice::Memory(_) => {
                    Err(storage_error("remote memory slices require a temporary VMO"))
                }
            }
        })
    }

    fn flush<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>> {
        // The 2018 block server does not implement BLOCKIO_FLUSH and fails the transaction
        // with ZX_ERR_IO, so flush is a no-op as in upstream's RemoteBlockClient.
        Box::pin(async { Ok(()) })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            *self.connected.lock().unwrap() = false;
            // Drop the FIFO and wake the poller so it finishes; any in-flight waiters get CANCELED.
            self.fifo_state.lock().unwrap().terminate();
            Ok(())
        })
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn is_connected(&self) -> bool {
        *self.connected.lock().unwrap()
    }
}

// Upstream also provides RemoteBlockClientSync, which wraps the async client with a dedicated
// FifoPoller thread so std::io callers can use it synchronously. 2018 Fxfs drives the async
// BlockClient directly, so the synchronous wrapper is not ported.

#[cfg(test)]
mod tests {
    use super::{
        testing::FakeBlockClient, BlockClient, BlockFifoRequest, BlockFifoResponse, BoxFuture,
        BufferSlice, Cache, MutableBufferSlice, RemoteBlockClient, StorageResult, VmoId,
        BLOCKIO_CLOSE_VMO, BLOCKIO_TXN_END, BLOCKIO_WRITE, BLOCK_FIFO_MAX_DEPTH,
        BLOCK_VMOID_INVALID,
    };
    use fuchsia_async::{self as fasync, ReadableHandle, RWHandle};
    use fuchsia_zircon as zx;
    use futures::executor::block_on;
    use futures::future::poll_fn;
    use std::future::Future;
    use std::mem;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    const TEST_BLOCK_SIZE: u32 = 512;
    const TEST_BLOCK_COUNT: u64 = 16;

    // The peer end of a block FIFO, standing in for the 2018 block server.  Requests are read
    // asynchronously so a test can observe every request that is in flight before answering any of
    // them, and responses are written in whatever order the test chooses -- which is how the
    // demultiplexing the client does can be exercised without a real block device.
    struct FakeBlockServer(RWHandle<zx::Fifo>);

    impl FakeBlockServer {
        // Reads one request, waiting until the client sends it.
        async fn next_request(&self) -> BlockFifoRequest {
            poll_fn(|cx: &mut Context<'_>| self.poll_next_request(cx)).await
        }

        fn poll_next_request(&self, cx: &mut Context<'_>) -> Poll<BlockFifoRequest> {
            match self.0.poll_readable(cx) {
                Poll::Ready(Ok(_)) => (),
                Poll::Ready(Err(status)) => panic!("fifo not readable: {}", status),
                Poll::Pending => return Poll::Pending,
            }
            let mut bytes = [0u8; mem::size_of::<BlockFifoRequest>()];
            loop {
                match self.0.get_ref().read_old(&mut bytes) {
                    Ok(_) => {
                        // The FIFO carries the request as plain bytes; both ends agree on the
                        // repr(C) layout, so reinterpret rather than field-by-field decode.
                        return Poll::Ready(unsafe {
                            std::ptr::read_unaligned(bytes.as_ptr() as *const BlockFifoRequest)
                        });
                    }
                    Err(zx::Status::SHOULD_WAIT) => match self.0.need_readable(cx) {
                        Poll::Ready(Ok(())) => (),
                        Poll::Ready(Err(status)) => panic!("fifo wait failed: {}", status),
                        Poll::Pending => return Poll::Pending,
                    },
                    Err(status) => panic!("fifo read failed: {}", status),
                }
            }
        }

        // Waits for the next request while also driving `blocked`, which must make progress before
        // that request can be sent.  A transaction blocked on the txnid pool is woken by the
        // poller rather than by the test task, so it has to be polled again after the wakeup or
        // its request is never queued.
        async fn next_request_while_polling(
            &self,
            blocked: &mut BoxFuture<'_, StorageResult<()>>,
        ) -> BlockFifoRequest {
            poll_fn(|cx: &mut Context<'_>| {
                assert!(blocked.as_mut().poll(cx).is_pending());
                self.poll_next_request(cx)
            })
            .await
        }

        // Echoes a transaction's txnid back with the given block-server status.
        fn respond(&self, txnid: u16, status: i32) {
            let response = BlockFifoResponse { txnid, status, ..BlockFifoResponse::default() };
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    &response as *const BlockFifoResponse as *const u8,
                    mem::size_of::<BlockFifoResponse>(),
                )
            };
            assert_eq!(self.0.get_ref().write_old(bytes).unwrap(), bytes.len());
        }
    }

    // Builds a client backed by a FIFO whose peer is under the test's control.  `txnids` is the
    // pool the real client would have obtained from IOCTL_BLOCK_ALLOC_TXN.
    fn connect(txnids: Vec<u16>) -> (RemoteBlockClient, FakeBlockServer) {
        connect_with_depth(txnids, BLOCK_FIFO_MAX_DEPTH)
    }

    fn connect_with_depth(
        txnids: Vec<u16>,
        depth: usize,
    ) -> (RemoteBlockClient, FakeBlockServer) {
        let (client_fifo, server_fifo) =
            zx::Fifo::create(depth, mem::size_of::<BlockFifoRequest>()).unwrap();
        let client =
            RemoteBlockClient::new(client_fifo, txnids, TEST_BLOCK_SIZE, TEST_BLOCK_COUNT).unwrap();
        (client, FakeBlockServer(RWHandle::new(server_fifo).unwrap()))
    }

    #[test]
    fn vmoid_take_invalidates_original_id() {
        let vmo_id = VmoId::new(7);
        let taken = vmo_id.take();

        assert_eq!(taken.id(), 7);
        assert_eq!(vmo_id.id(), BLOCK_VMOID_INVALID);
        assert!(!vmo_id.is_valid());
        assert_eq!(taken.into_id(), 7);
    }

    #[test]
    fn fake_block_client_reads_and_writes_memory_slices() {
        let client = FakeBlockClient::new(512, 4);
        let pattern = vec![0x5a; 512];
        let mut readback = vec![0; 512];

        block_on(client.write_at(BufferSlice::from(&pattern[..]), 512)).unwrap();
        block_on(client.read_at(MutableBufferSlice::from(&mut readback[..]), 512)).unwrap();

        assert_eq!(readback, pattern);
        assert_eq!(client.block_size(), 512);
        assert_eq!(client.block_count(), 4);
        assert!(client.is_connected());
    }

    #[test]
    fn fake_block_client_rejects_unaligned_access() {
        let client = FakeBlockClient::new(512, 4);
        let pattern = vec![0x33; 512];
        let mut readback = vec![0; 512];

        assert!(block_on(client.write_at(BufferSlice::from(&pattern[..]), 1)).is_err());
        assert!(block_on(client.read_at(MutableBufferSlice::from(&mut readback[..]), 1)).is_err());
    }

    #[test]
    fn fake_block_client_vmo_path_copies_blocks() {
        let client = FakeBlockClient::new(512, 4);
        let vmo = zx::Vmo::create(1024).unwrap();
        let vmo_id = block_on(client.attach_vmo(&vmo)).unwrap();
        let pattern = vec![0xa5; 512];
        let mut readback = vec![0; 512];

        vmo.write(&pattern, 0).unwrap();
        block_on(client.write_at(BufferSlice::new_with_vmo_id(&vmo_id, 0, 512), 0)).unwrap();
        vmo.write(&vec![0; 512], 0).unwrap();
        block_on(client.read_at(MutableBufferSlice::new_with_vmo_id(&vmo_id, 0, 512), 0)).unwrap();
        vmo.read(&mut readback, 0).unwrap();

        assert_eq!(readback, pattern);
        block_on(client.detach_vmo(vmo_id)).unwrap();
    }

    #[test]
    fn cache_flush_writes_dirty_blocks_to_device() {
        let client = Arc::new(FakeBlockClient::new(512, 64));
        let mut cache = block_on(Cache::new(client.clone())).unwrap();
        let pattern = vec![0x7c; 1024];
        let mut readback = vec![0; 1024];

        block_on(cache.write_at(&pattern, 1024)).unwrap();
        assert_eq!(cache.stats().write_count, 0);
        block_on(cache.flush()).unwrap();
        assert_eq!(cache.stats().write_count, 1);

        block_on(client.read_at(MutableBufferSlice::from(&mut readback[..]), 1024)).unwrap();
        assert_eq!(readback, pattern);
        block_on(cache.close()).unwrap();
    }

    #[test]
    fn cache_reuses_cached_reads() {
        let client = Arc::new(FakeBlockClient::new(512, 64));
        let pattern = vec![0x91; 512];
        let mut cache = block_on(Cache::new(client.clone())).unwrap();
        let mut first = vec![0; 512];
        let mut second = vec![0; 512];

        block_on(client.write_at(BufferSlice::from(&pattern[..]), 0)).unwrap();
        block_on(cache.read_at(&mut first, 0)).unwrap();
        block_on(cache.read_at(&mut second, 0)).unwrap();

        assert_eq!(first, pattern);
        assert_eq!(second, pattern);
        assert_eq!(cache.stats().read_count, 1);
        assert_eq!(cache.stats().cache_hits, 1);
        block_on(cache.close()).unwrap();
    }

    #[fasync::run_singlethreaded(test)]
    async fn send_tags_the_request_with_a_txnid_and_ends_the_transaction() {
        let (client, server) = connect(vec![5]);
        let mut detach = client.detach_vmo(VmoId::new(3));

        assert!(futures::poll!(&mut detach).is_pending());
        let request = server.next_request().await;

        assert_eq!(request.txnid, 5);
        assert_eq!(request.vmoid, 3);
        // The 2018 server only emits a response once it sees BLOCKIO_TXN_END, so send() must set
        // it while leaving the opcode itself intact.
        assert_eq!(request.opcode, BLOCKIO_CLOSE_VMO | BLOCKIO_TXN_END);

        server.respond(request.txnid, zx::Status::OK.into_raw());
        detach.await.unwrap();
    }

    #[fasync::run_singlethreaded(test)]
    async fn write_at_describes_the_transfer_in_blocks() {
        let (client, server) = connect(vec![1]);
        let vmo_id = VmoId::new(4);
        let mut write = client.write_at(
            BufferSlice::new_with_vmo_id(&vmo_id, 2 * TEST_BLOCK_SIZE as u64, TEST_BLOCK_SIZE as u64),
            3 * TEST_BLOCK_SIZE as u64,
        );

        assert!(futures::poll!(&mut write).is_pending());
        let request = server.next_request().await;

        assert_eq!(request.opcode, BLOCKIO_WRITE | BLOCKIO_TXN_END);
        assert_eq!(request.length, 1);
        assert_eq!(request.vmo_offset, 2);
        assert_eq!(request.dev_offset, 3);

        server.respond(request.txnid, zx::Status::OK.into_raw());
        write.await.unwrap();
        let _ = vmo_id.into_id();
    }

    #[fasync::run_singlethreaded(test)]
    async fn responses_are_demultiplexed_by_txnid() {
        let (client, server) = connect(vec![1, 2]);
        let mut first = client.detach_vmo(VmoId::new(1));
        let mut second = client.detach_vmo(VmoId::new(2));

        // Both transactions are in flight before either is answered.
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        let first_request = server.next_request().await;
        let second_request = server.next_request().await;
        assert_ne!(first_request.txnid, second_request.txnid);

        // Answer out of order, and give the two transactions different outcomes: each caller must
        // see the status echoed with its own txnid, not whichever response arrived first.
        server.respond(second_request.txnid, zx::Status::OK.into_raw());
        second.await.unwrap();
        assert!(futures::poll!(&mut first).is_pending());

        server.respond(first_request.txnid, zx::Status::IO.into_raw());
        assert!(first.await.is_err());
    }

    #[fasync::run_singlethreaded(test)]
    async fn an_exhausted_txnid_pool_applies_backpressure() {
        let (client, server) = connect(vec![9]);
        let mut first = client.detach_vmo(VmoId::new(1));
        assert!(futures::poll!(&mut first).is_pending());
        let first_request = server.next_request().await;
        assert_eq!(first_request.txnid, 9);

        // The pool is empty, so the second transaction cannot even be queued yet.
        let mut second = client.detach_vmo(VmoId::new(2));
        assert!(futures::poll!(&mut second).is_pending());

        server.respond(first_request.txnid, zx::Status::OK.into_raw());
        first.await.unwrap();

        // Releasing the txnid wakes the waiter, which reuses it.
        assert!(futures::poll!(&mut second).is_pending());
        let second_request = server.next_request().await;
        assert_eq!(second_request.txnid, 9);
        server.respond(second_request.txnid, zx::Status::OK.into_raw());
        second.await.unwrap();
    }

    #[fasync::run_singlethreaded(test)]
    async fn a_cancelled_send_holds_its_txnid_until_the_response_drains() {
        let (client, server) = connect(vec![7]);
        let mut cancelled = client.detach_vmo(VmoId::new(1));
        assert!(futures::poll!(&mut cancelled).is_pending());
        let request = server.next_request().await;
        assert_eq!(request.txnid, 7);

        // Cancel the caller while its response is still outstanding.  Handing txnid 7 straight
        // back to the pool here would let the next transaction be matched to this stale response.
        drop(cancelled);
        let mut next = client.detach_vmo(VmoId::new(2));
        assert!(futures::poll!(&mut next).is_pending());

        // Draining the abandoned response makes the txnid safe to reuse.
        server.respond(request.txnid, zx::Status::OK.into_raw());
        let next_request = server.next_request_while_polling(&mut next).await;
        assert_eq!(next_request.txnid, 7);
        server.respond(next_request.txnid, zx::Status::OK.into_raw());
        next.await.unwrap();
    }

    #[fasync::run_singlethreaded(test)]
    async fn a_cancelled_send_reclaims_a_txnid_whose_response_already_arrived() {
        let (client, server) = connect(vec![1, 2]);
        let mut cancelled = client.detach_vmo(VmoId::new(1));
        let mut other = client.detach_vmo(VmoId::new(2));
        assert!(futures::poll!(&mut cancelled).is_pending());
        assert!(futures::poll!(&mut other).is_pending());
        let cancelled_request = server.next_request().await;
        let other_request = server.next_request().await;

        // Answer the transaction that is about to be cancelled first.  Completing the second
        // transaction proves the poller has drained both responses in FIFO order, so the first
        // one has been recorded by the time the caller goes away.
        server.respond(cancelled_request.txnid, zx::Status::OK.into_raw());
        server.respond(other_request.txnid, zx::Status::OK.into_raw());
        other.await.unwrap();
        drop(cancelled);

        // Both txnids are back in the pool: two more transactions can be in flight at once.
        let mut third = client.detach_vmo(VmoId::new(3));
        let mut fourth = client.detach_vmo(VmoId::new(4));
        assert!(futures::poll!(&mut third).is_pending());
        assert!(futures::poll!(&mut fourth).is_pending());
        let third_request = server.next_request().await;
        let fourth_request = server.next_request().await;
        assert_ne!(third_request.txnid, fourth_request.txnid);

        server.respond(third_request.txnid, zx::Status::OK.into_raw());
        server.respond(fourth_request.txnid, zx::Status::OK.into_raw());
        third.await.unwrap();
        fourth.await.unwrap();
    }

    #[fasync::run_singlethreaded(test)]
    async fn requests_queue_while_the_fifo_is_full() {
        // One element of FIFO capacity, so the second request cannot be written until the server
        // has drained the first and the poller is woken to flush the queue.
        let (client, server) = connect_with_depth(vec![1, 2], 1);
        let mut first = client.detach_vmo(VmoId::new(1));
        let mut second = client.detach_vmo(VmoId::new(2));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());

        let first_request = server.next_request().await;
        let second_request = server.next_request().await;
        assert_ne!(first_request.txnid, second_request.txnid);

        // The response direction is just as narrow, so answer one transaction at a time.
        server.respond(first_request.txnid, zx::Status::OK.into_raw());
        first.await.unwrap();
        server.respond(second_request.txnid, zx::Status::OK.into_raw());
        second.await.unwrap();
    }

    #[fasync::run_singlethreaded(test)]
    async fn closing_the_client_cancels_in_flight_transactions() {
        let (client, server) = connect(vec![1]);
        let mut in_flight = client.detach_vmo(VmoId::new(1));
        assert!(futures::poll!(&mut in_flight).is_pending());
        server.next_request().await;

        client.close().await.unwrap();

        assert!(in_flight.await.is_err());
        assert!(!client.is_connected());
        // A transaction started after the FIFO is gone fails rather than waiting for a txnid.
        assert!(client.detach_vmo(VmoId::new(2)).await.is_err());
    }
}
