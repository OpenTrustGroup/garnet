use anyhow::{anyhow, Error};
#[cfg(fxfs_mount_root_bridge)]
use fidl_fuchsia_io as fio;
use fuchsia_zircon::{self as zx, AsHandleRef};
use fuchsia_zircon::HandleBased;
#[cfg(fxfs_mount_root_bridge)]
use std::cell::RefCell;
use std::convert::TryInto;
use std::sync::Arc;
use std::thread;

#[cfg(fxfs_mount_root_bridge)]
thread_local! {
    // Each bridge serving thread owns a fuchsia_async executor. The real (v2)
    // fuchsia_async Channel/proxy primitives bind to the executor of the thread
    // that creates them and must be driven by that executor; a bare
    // futures::executor::block_on neither creates that executor nor services its
    // port, so proxy calls issued from these threads would otherwise panic with
    // "Fuchsia Executor must be created first".
    static BRIDGE_EXECUTOR: RefCell<Option<fuchsia_async::LocalExecutor>> = RefCell::new(None);
}

// Creates this thread's bridge executor if it does not already exist. Creating a
// LocalExecutor installs the thread-local executor that fuchsia_async::Channel
// creation relies on, so this must run before any proxy is built on the thread.
#[cfg(fxfs_mount_root_bridge)]
fn ensure_bridge_executor() {
    BRIDGE_EXECUTOR.with(|cell| {
        if cell.borrow().is_none() {
            *cell.borrow_mut() = Some(
                fuchsia_async::LocalExecutor::new()
                    .expect("failed to create mount-root bridge executor"),
            );
        }
    });
}

// Drops this thread's bridge executor while the thread is still running. The
// LocalExecutor's Drop calls EHandle::rm_local, which touches fuchsia_async's own
// executor thread-local; deferring the drop to thread-local destruction races
// with that thread-local's teardown and panics with a TLS AccessError. Creating
// this guard at the top of a bridge thread ensures the executor is torn down on
// every exit path while both thread-locals are still alive.
#[cfg(fxfs_mount_root_bridge)]
struct BridgeExecutorGuard;

#[cfg(fxfs_mount_root_bridge)]
impl Drop for BridgeExecutorGuard {
    fn drop(&mut self) {
        let _ = BRIDGE_EXECUTOR.try_with(|cell| cell.borrow_mut().take());
    }
}

// Runs `future` to completion on this thread's bridge executor. The executor is
// taken out of the thread-local for the duration of the run so a nested call
// cannot re-borrow it.
#[cfg(fxfs_mount_root_bridge)]
fn bridge_block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut executor = BRIDGE_EXECUTOR.with(|cell| cell.borrow_mut().take()).unwrap_or_else(|| {
        fuchsia_async::LocalExecutor::new().expect("failed to create mount-root bridge executor")
    });
    let result = executor.run_singlethreaded(future);
    BRIDGE_EXECUTOR.with(|cell| *cell.borrow_mut() = Some(executor));
    result
}

const FDIO_CHUNK_SIZE: usize = 8192;
const FDIO_MAX_HANDLES: usize = 64;
const ZXRIO_HDR_SZ: usize = 56;
const ZXRIO_STATUS: u32 = 0x00000000;
const ZXRIO_CLOSE: u32 = 0x00000001;
const ZXRIO_CLONE: u32 = 0x00000102;
const ZXRIO_OPEN: u32 = 0x00000103;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_READ: u32 = 0x00000005;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_WRITE: u32 = 0x00000006;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_SEEK: u32 = 0x00000007;
const ZXRIO_STAT: u32 = 0x00000008;
const ZXRIO_READDIR: u32 = 0x00000009;
const ZXRIO_IOCTL: u32 = 0x0000000a;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_UNLINK: u32 = 0x0000000b;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_READ_AT: u32 = 0x0000000c;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_WRITE_AT: u32 = 0x0000000d;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_TRUNCATE: u32 = 0x0000000e;
const ZXRIO_SYNC: u32 = 0x00000019;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_MMAP: u32 = 0x0000001b;
const ZXRIO_REWIND: u32 = 0x0000001d;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_ON_OPEN: u32 = 0x80000007;
#[cfg(fxfs_mount_root_bridge)]
const ZXFIDL_GET_VMO: u32 = 0x82000009;
#[cfg(fxfs_mount_root_bridge)]
const FIDL_HEADER_SIZE: usize = 16;
#[cfg(fxfs_mount_root_bridge)]
const FIDL_STATUS_OFFSET: usize = 16;
const IOCTL_VFS_UNMOUNT_FS: u32 = ioctl(IOCTL_KIND_DEFAULT, IOCTL_FAMILY_VFS, 1);
const IOCTL_KIND_DEFAULT: u32 = 0x0;
const IOCTL_FAMILY_VFS: u32 = 0x02;
#[cfg(fxfs_mount_root_bridge)]
const ZX_FS_FLAG_DESCRIBE: u32 = 0x00800000;
#[cfg(fxfs_mount_root_bridge)]
const ZX_FS_FLAG_DIRECTORY: u32 = 0x00080000;
const V_TYPE_DIR: u32 = 0o040000;
#[cfg(fxfs_mount_root_bridge)]
const V_TYPE_FILE: u32 = 0o100000;
const V_IRUSR: u32 = 0o400;
const VNATTR_BLKSIZE: u64 = 512;
#[cfg(fxfs_mount_root_bridge)]
const FDIO_PROTOCOL_FILE: u32 = 1;
#[cfg(fxfs_mount_root_bridge)]
const FDIO_PROTOCOL_DIRECTORY: u32 = 2;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_DESCRIBE_SIZE: usize = 64;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_DESCRIBE_EXTRA_PTR: usize = 24;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_DESCRIBE_EXTRA: usize = 32;
#[cfg(fxfs_mount_root_bridge)]
const FIDL_ALLOC_PRESENT: u64 = u64::MAX;
#[cfg(fxfs_mount_root_bridge)]
const ZXRIO_MMAP_DATA_SIZE: usize = 24;
#[cfg(fxfs_mount_root_bridge)]
const FDIO_MMAP_FLAG_READ: i32 = 1 << 0;
#[cfg(fxfs_mount_root_bridge)]
const FDIO_MMAP_FLAG_WRITE: i32 = 1 << 1;
#[cfg(fxfs_mount_root_bridge)]
const FDIO_MMAP_FLAG_PRIVATE: i32 = 1 << 16;
#[cfg(fxfs_mount_root_bridge)]
const FDIO_MMAP_FLAG_EXACT: i32 = 1 << 17;

const fn ioctl(kind: u32, family: u32, number: u32) -> u32 {
    ((kind & 0xf) << 20) | ((family & 0xff) << 8) | (number & 0xff)
}

#[derive(Default)]
struct ZxrioMessage {
    txid: u32,
    flags: u32,
    op: u32,
    datalen: u32,
    arg: i32,
    arg2: i64,
    hcount: u32,
    handles: Vec<zx::Handle>,
    data: Vec<u8>,
}

/// A connector receives the server end of a freshly opened service channel and
/// wires it into the owning `ServiceFs` request queue. Type-erased so the zxrio
/// bridge can host services of any FIDL protocol.
pub type ServiceConnector = Box<dyn Fn(zx::Channel) + Send + Sync>;

/// A local outgoing service directory served over a CFv1 zxrio channel. Holds
/// one connector per exported protocol name; an incoming `Open("svc/<name>")`
/// routes the server channel to the matching connector.
pub struct ServiceDir {
    services: Vec<(String, ServiceConnector)>,
}

impl ServiceDir {
    pub fn new(services: Vec<(String, ServiceConnector)>) -> Self {
        Self { services }
    }

    /// Hand `channel` to the connector exported under `leaf`. Returns false and
    /// drops the channel (closing it) when no such service exists.
    fn connect(&self, leaf: &str, channel: zx::Channel) -> bool {
        for (name, connector) in &self.services {
            if name == leaf {
                connector(channel);
                return true;
            }
        }
        false
    }
}

/// Names of the outgoing-directory subdirectory that holds exported services. A
/// 2018 CFv1 client connects through `public/` (the legacy exported-dir
/// convention); the modern ServiceFs API (`fs.dir("svc")`) uses `svc/`. Accept
/// both so devices written against either convention interoperate.
const SERVICE_DIR_NAMES: [&str; 2] = ["public", "svc"];

/// Reduce a zxrio open path to the service leaf name. Strips a leading "./" or
/// "/" and an optional service-directory prefix (`public/` or `svc/`) so both
/// `Open("public/Proto")` on the outgoing dir and `Open("Proto")` on an
/// already-opened service subdirectory resolve.
fn service_leaf(path: &str) -> &str {
    let path = path.trim_start_matches("./").trim_start_matches('/');
    for dir in SERVICE_DIR_NAMES.iter() {
        if let Some(rest) = path.strip_prefix(*dir).and_then(|r| r.strip_prefix('/')) {
            return rest;
        }
    }
    path
}

/// Serve `services` as a CFv1 outgoing directory over `channel`, speaking the
/// 2018 zxrio protocol. Runs until the peer closes the channel.
pub fn serve_service_dir(channel: zx::Channel, services: Arc<ServiceDir>) -> Result<(), Error> {
    loop {
        let mut message = read_message(&channel)?;
        let action = dispatch_service(&mut message, &services);
        if action.reply {
            write_response(&channel, &mut message)?;
        }
        if action.close_request_channel {
            for handle in message.handles.drain(..) {
                drop(handle);
            }
        }
        if action.done {
            return Ok(());
        }
    }
}

fn dispatch_service(message: &mut ZxrioMessage, services: &Arc<ServiceDir>) -> Action {
    let op = message.op;
    let mut action = Action { reply: true, done: false, close_request_channel: false };
    // Echo the request op in the reply; see the note in `dispatch`.
    message.op = op;
    message.datalen = 0;
    message.hcount = 0;

    match op {
        ZXRIO_CLOSE => {
            message.data.clear();
            message.arg = zx::Status::OK.into_raw();
            action.done = true;
        }
        ZXRIO_OPEN => {
            let child = message.handles.pop();
            message.handles.clear();
            let path = std::str::from_utf8(&message.data).unwrap_or("").to_string();
            message.data.clear();
            // A service connect is fire-and-forget: the client does not wait for
            // a reply, so route the channel and suppress the zxrio response.
            action.reply = false;
            match child {
                Some(handle) => {
                    let channel = zx::Channel::from_handle(handle);
                    let leaf = service_leaf(&path);
                    if leaf.is_empty() || SERVICE_DIR_NAMES.contains(&leaf) {
                        // Opening the directory itself (or its public/svc service
                        // subdirectory): serve another connection sharing the same
                        // service registry.
                        let child_services = services.clone();
                        thread::spawn(move || {
                            let _ = serve_service_dir(channel, child_services);
                        });
                    } else {
                        // Unknown leaves drop the channel inside `connect`.
                        let _ = services.connect(leaf, channel);
                    }
                }
                None => action.close_request_channel = true,
            }
        }
        ZXRIO_CLONE => {
            let child = message.handles.pop();
            message.handles.clear();
            message.data.clear();
            action.reply = false;
            match child {
                Some(handle) => {
                    let channel = zx::Channel::from_handle(handle);
                    let child_services = services.clone();
                    thread::spawn(move || {
                        let _ = serve_service_dir(channel, child_services);
                    });
                }
                None => action.close_request_channel = true,
            }
        }
        ZXRIO_STAT => {
            message.handles.clear();
            message.data = legacy_dir_attr_bytes();
            message.arg = message.data.len() as i32;
            message.datalen = message.data.len() as u32;
        }
        ZXRIO_READDIR => {
            // The VMM controller connects by path, not by enumeration, so an
            // empty listing is sufficient for the rng spike.
            message.handles.clear();
            message.data.clear();
            message.arg = 0;
            message.datalen = 0;
        }
        ZXRIO_SYNC | ZXRIO_REWIND => {
            message.handles.clear();
            message.data.clear();
            message.arg = zx::Status::OK.into_raw();
        }
        _ => {
            message.handles.clear();
            message.data.clear();
            message.arg = zx::Status::NOT_SUPPORTED.into_raw();
        }
    }
    action
}

pub fn serve_mount_root(channel: zx::Channel) -> Result<(), Error> {
    serve_mount_root_with_unmount(channel, || zx::Status::OK)
}

pub fn serve_mount_root_with_unmount<F>(
    channel: zx::Channel,
    on_unmount: F,
) -> Result<(), Error>
where
    F: FnMut() -> zx::Status,
{
    serve_mount_root_with_node(channel, None, on_unmount)
}

#[cfg(fxfs_mount_root_bridge)]
pub fn serve_mount_root_with_root(
    channel: zx::Channel,
    root: zx::Channel,
) -> Result<(), Error> {
    serve_mount_root_with_root_and_unmount(channel, root, || zx::Status::OK)
}

#[cfg(fxfs_mount_root_bridge)]
pub fn serve_mount_root_with_root_and_unmount<F>(
    channel: zx::Channel,
    root: zx::Channel,
    on_unmount: F,
) -> Result<(), Error>
where
    F: FnMut() -> zx::Status,
{
    // Build the root directory proxy on this serving thread so it binds to this
    // thread's bridge executor.
    ensure_bridge_executor();
    let _bridge_executor_guard = BridgeExecutorGuard;
    let root = fidl::AsyncChannel::from_channel(root)
        .map_err(|status| anyhow!("mount root proxy create failed: {}", status))?;
    let root = fio::DirectoryProxy::new(root);
    serve_mount_root_with_node(channel, Some(ModernNode::Directory(root)), on_unmount)
}

fn serve_mount_root_with_node<F>(
    channel: zx::Channel,
    node: Option<ModernNode>,
    mut on_unmount: F,
) -> Result<(), Error>
where
    F: FnMut() -> zx::Status,
{
    loop {
        let mut message = read_message(&channel)?;
        let action = dispatch(&mut message, node.as_ref(), &mut on_unmount);
        if action.reply {
            write_response(&channel, &mut message)?;
        }
        if action.close_request_channel {
            for handle in message.handles.drain(..) {
                drop(handle);
            }
        }
        if action.done {
            return Ok(());
        }
    }
}

struct Action {
    reply: bool,
    done: bool,
    close_request_channel: bool,
}

enum ModernNode {
    #[cfg(fxfs_mount_root_bridge)]
    Directory(fio::DirectoryProxy),
    #[cfg(fxfs_mount_root_bridge)]
    File(fio::FileProxy),
}

fn read_message(channel: &zx::Channel) -> Result<ZxrioMessage, Error> {
    let (bytes, handles) = loop {
        let mut bytes = Vec::with_capacity(ZXRIO_HDR_SZ + FDIO_CHUNK_SIZE);
        let mut handles = Vec::with_capacity(FDIO_MAX_HANDLES);
        match channel.read_etc_split(&mut bytes, &mut handles) {
            Ok(()) => break (bytes, handles),
            Err(zx::Status::SHOULD_WAIT) => {
                channel
                    .as_handle_ref()
                    .wait(
                        zx::Signals::CHANNEL_READABLE | zx::Signals::CHANNEL_PEER_CLOSED,
                        zx::Time::INFINITE,
                    )
                    .map_err(|status| anyhow!("mount root wait failed: {}", status))?;
            }
            Err(status) => return Err(anyhow!("mount root read failed: {}", status)),
        }
    };
    // Accept 2018 FIDL GetVmo requests from fdio_get_vmo_clone.
    let mut raw_handles = Vec::new();
    for handle_info in handles {
        let handle: zx::Handle = handle_info.handle;
        if !handle.is_invalid() {
            raw_handles.push(handle);
        }
    }
    #[cfg(fxfs_mount_root_bridge)]
    {
        if bytes.len() >= FIDL_HEADER_SIZE && read_u32(&bytes, 12) == ZXFIDL_GET_VMO {
            return Ok(ZxrioMessage {
                txid: read_u32(&bytes, 0),
                flags: read_u32(&bytes, 8),
                op: read_u32(&bytes, 12),
                datalen: (bytes.len() - FIDL_HEADER_SIZE) as u32,
                arg: 0,
                arg2: 0,
                hcount: raw_handles.len() as u32,
                handles: raw_handles,
                data: bytes[FIDL_HEADER_SIZE..].to_vec(),
            });
        }
    }
    if bytes.len() < ZXRIO_HDR_SZ {
        return Err(anyhow!("mount root message too small"));
    }
    let datalen = read_u32(&bytes, 16) as usize;
    if datalen > FDIO_CHUNK_SIZE || bytes.len() < ZXRIO_HDR_SZ + datalen {
        return Err(anyhow!("mount root message has invalid payload length"));
    }
    Ok(ZxrioMessage {
        txid: read_u32(&bytes, 0),
        flags: read_u32(&bytes, 8),
        op: read_u32(&bytes, 12),
        datalen: datalen as u32,
        arg: read_i32(&bytes, 20),
        arg2: read_i64(&bytes, 24),
        hcount: read_u32(&bytes, 36),
        handles: raw_handles,
        data: bytes[ZXRIO_HDR_SZ..ZXRIO_HDR_SZ + datalen].to_vec(),
    })
}

fn dispatch<F>(
    message: &mut ZxrioMessage,
    node: Option<&ModernNode>,
    on_unmount: &mut F,
) -> Action
where
    F: FnMut() -> zx::Status,
{
    let op = message.op;
    let mut action = Action { reply: true, done: false, close_request_channel: false };
    // A zxrio reply carries ZXRIO_STATUS in its op field, not the op it is
    // answering: zxrio_write_response overwrites msg->op with ZXRIO_STATUS
    // before transmitting, and zxrio_txn rejects anything else with ZX_ERR_IO.
    // (ZXRIO_OP is the identity macro, so the check reads as op != ZXRIO_STATUS
    // -- it compares against the constant, not against the request.) The status
    // itself travels in message.arg, which the per-op handlers below set.
    message.op = ZXRIO_STATUS;
    message.datalen = 0;
    message.hcount = 0;

    match op {
        ZXRIO_CLOSE => {
            message.data.clear();
            message.arg = close_node(node).into_raw();
            action.done = true;
        }
        ZXRIO_CLONE | ZXRIO_OPEN => {
            if let Some(node) = node {
                let status = open_or_clone_node(node, op, message);
                if status == zx::Status::OK {
                    action.reply = false;
                } else {
                    message.handles.clear();
                    message.data.clear();
                    message.arg = status.into_raw();
                }
            } else {
                action.reply = false;
                action.close_request_channel = true;
            }
        }
        ZXRIO_STAT => {
            // Return a 2018 zxrio byte count for successful stat replies.
            message.handles.clear();
            if let Some(node) = node {
                let (status, attrs) = stat_node(node);
                if status == zx::Status::OK {
                    message.arg = attrs.len() as i32;
                    message.data = attrs;
                } else {
                    message.arg = status.into_raw();
                    message.data.clear();
                }
            } else {
                message.data = legacy_dir_attr_bytes();
                message.arg = message.data.len() as i32;
            }
            message.datalen = message.data.len() as u32;
        }
        ZXRIO_READDIR => {
            message.handles.clear();
            if let Some(node) = node {
                let (status, dirents) = read_dirents_node(node, message.arg as u64);
                message.arg = if status == zx::Status::OK {
                    dirents.len() as i32
                } else {
                    status.into_raw()
                };
                message.data = dirents;
                message.datalen = message.data.len() as u32;
            } else {
                message.arg = 0;
            }
        }
        ZXRIO_IOCTL => {
            message.handles.clear();
            message.data.clear();
            if message.arg2 as u32 == IOCTL_VFS_UNMOUNT_FS {
                // Reply to the unmount ioctl but keep serving the channel. In the
                // 2018 mount lifecycle the client sends a final ZXRIO_CLOSE after
                // the unmount reply, so tearing the connection down here would drop
                // the channel and make that close fail. The loop terminates on the
                // ZXRIO_CLOSE request or when the peer closes the channel.
                message.arg = on_unmount().into_raw();
            } else {
                message.arg = zx::Status::NOT_SUPPORTED.into_raw();
            }
        }
        #[cfg(fxfs_mount_root_bridge)]
        ZXRIO_UNLINK => {
            message.handles.clear();
            message.arg = node
                .map(|node| unlink_node(node, &message.data))
                .unwrap_or(zx::Status::NOT_SUPPORTED)
                .into_raw();
            message.data.clear();
            message.datalen = 0;
        }
        ZXRIO_SYNC | ZXRIO_REWIND => {
            message.handles.clear();
            message.data.clear();
            message.arg = node
                .map(|node| sync_or_rewind_node(node, op))
                .unwrap_or(zx::Status::OK)
                .into_raw();
        }
        #[cfg(fxfs_mount_root_bridge)]
        ZXRIO_READ | ZXRIO_READ_AT => {
            message.handles.clear();
            if let Some(node) = node {
                let (status, data) = read_file_node(node, op, message.arg as u64, message.arg2);
                message.arg = if status == zx::Status::OK {
                    data.len() as i32
                } else {
                    status.into_raw()
                };
                message.data = data;
                message.datalen = message.data.len() as u32;
            } else {
                message.arg = zx::Status::NOT_SUPPORTED.into_raw();
            }
        }
        #[cfg(fxfs_mount_root_bridge)]
        ZXRIO_WRITE | ZXRIO_WRITE_AT => {
            message.handles.clear();
            if let Some(node) = node {
                let (status, actual) = write_file_node(node, op, &message.data, message.arg2);
                message.arg = if status == zx::Status::OK {
                    actual as i32
                } else {
                    status.into_raw()
                };
                message.data.clear();
                message.datalen = 0;
            } else {
                message.arg = zx::Status::NOT_SUPPORTED.into_raw();
            }
        }
        #[cfg(fxfs_mount_root_bridge)]
        ZXRIO_SEEK => {
            message.handles.clear();
            message.data.clear();
            if let Some(node) = node {
                let (status, offset) = seek_file_node(node, message.arg2, message.arg);
                message.arg = status.into_raw();
                if status == zx::Status::OK {
                    message.arg2 = offset as i64;
                }
            } else {
                message.arg = zx::Status::NOT_SUPPORTED.into_raw();
            }
        }
        #[cfg(fxfs_mount_root_bridge)]
        ZXRIO_TRUNCATE => {
            message.handles.clear();
            message.data.clear();
            message.arg = node
                .map(|node| truncate_file_node(node, message.arg2 as u64))
                .unwrap_or(zx::Status::NOT_SUPPORTED)
                .into_raw();
        }
        #[cfg(fxfs_mount_root_bridge)]
        ZXRIO_MMAP => {
            message.handles.clear();
            if let Some(node) = node {
                let (status, data, handle) = mmap_file_node(node, &message.data);
                message.arg = status.into_raw();
                message.data = data;
                message.datalen = message.data.len() as u32;
                if let Some(handle) = handle {
                    message.handles.push(handle);
                    message.hcount = 1;
                }
            } else {
                message.arg = zx::Status::NOT_SUPPORTED.into_raw();
                message.data.clear();
                message.datalen = 0;
            }
        }
        // Serve 2018 FIDL GetVmo alongside legacy ZXRIO_MMAP.
        #[cfg(fxfs_mount_root_bridge)]
        ZXFIDL_GET_VMO => {
            message.op = ZXFIDL_GET_VMO;
            message.handles.clear();
            if let Some(node) = node {
                let (status, handle) = get_vmo_file_node(node, &message.data);
                message.arg = status.into_raw();
                message.data = get_vmo_response_bytes(message.txid, status, handle.is_some());
                message.datalen = 0;
                if let Some(handle) = handle {
                    message.handles.push(handle);
                    message.hcount = 1;
                }
            } else {
                message.arg = zx::Status::NOT_SUPPORTED.into_raw();
                message.data = get_vmo_response_bytes(message.txid, zx::Status::NOT_SUPPORTED, false);
                message.datalen = 0;
            }
        }
        _ => {
            message.handles.clear();
            message.data.clear();
            message.arg = zx::Status::NOT_SUPPORTED.into_raw();
        }
    }
    action
}

fn write_response(channel: &zx::Channel, message: &mut ZxrioMessage) -> Result<(), Error> {
    // Write 2018 FIDL GetVmo replies without a zxrio envelope.
    #[cfg(fxfs_mount_root_bridge)]
    {
        if message.op == ZXFIDL_GET_VMO {
            let mut handles = message
                .handles
                .drain(..)
                .map(|handle| zx::HandleDisposition {
                    handle_op: zx::HandleOp::Move(handle),
                    object_type: zx::ObjectType::NONE,
                    rights: zx::Rights::SAME_RIGHTS,
                    result: zx::Status::OK,
                })
                .collect::<Vec<_>>();
            return channel
                .write_etc(&message.data, &mut handles)
                .map_err(|status| anyhow!("mount root write failed: {}", status));
        }
    }
    let mut bytes = vec![0u8; ZXRIO_HDR_SZ + message.data.len()];
    write_u32(&mut bytes, 0, message.txid);
    write_u32(&mut bytes, 8, message.flags);
    write_u32(&mut bytes, 12, message.op);
    write_u32(&mut bytes, 16, message.data.len() as u32);
    write_i32(&mut bytes, 20, message.arg);
    write_i64(&mut bytes, 24, message.arg2);
    write_u32(&mut bytes, 36, message.handles.len() as u32);
    bytes[ZXRIO_HDR_SZ..].copy_from_slice(&message.data);
    let mut handles = message
        .handles
        .drain(..)
        .map(|handle| zx::HandleDisposition {
            handle_op: zx::HandleOp::Move(handle),
            object_type: zx::ObjectType::NONE,
            rights: zx::Rights::SAME_RIGHTS,
            result: zx::Status::OK,
        })
        .collect::<Vec<_>>();
    channel
        .write_etc(&bytes, &mut handles)
        .map_err(|status| anyhow!("mount root write failed: {}", status))
}

#[cfg(fxfs_mount_root_bridge)]
fn open_or_clone_node(node: &ModernNode, op: u32, message: &mut ZxrioMessage) -> zx::Status {
    let child_handle = match message.handles.pop() {
        Some(handle) => handle,
        None => return zx::Status::INVALID_ARGS,
    };
    message.handles.clear();
    let child_channel = zx::Channel::from_handle(child_handle);

    let flags = message.arg as u32;
    let mode = message.arg2 as u32;
    let path = match std::str::from_utf8(&message.data) {
        Ok(path) => path.to_string(),
        Err(_) => return zx::Status::BAD_PATH,
    };

    match node {
        ModernNode::Directory(directory) => open_or_clone_directory(
            directory,
            child_channel,
            op,
            flags,
            mode,
            path,
            message.txid,
        ),
        ModernNode::File(file) => open_or_clone_file(file, child_channel, op, flags, message.txid),
    }
}

#[cfg(not(fxfs_mount_root_bridge))]
fn open_or_clone_node(
    _node: &ModernNode,
    _op: u32,
    _message: &mut ZxrioMessage,
) -> zx::Status {
    zx::Status::NOT_SUPPORTED
}

#[cfg(fxfs_mount_root_bridge)]
fn open_or_clone_directory(
    directory: &fio::DirectoryProxy,
    child_channel: zx::Channel,
    op: u32,
    flags: u32,
    mode: u32,
    path: String,
    txid: u32,
) -> zx::Status {
    let (modern_client, modern_server) = match fidl::endpoints::create_endpoints::<fio::NodeMarker>() {
        Ok(endpoints) => endpoints,
        Err(error) => return fidl_error_status(error),
    };
    // Preserve 2018 directory mutation semantics across the legacy zxrio bridge.
    // Translate directory open flags for the legacy bridge.
    let modern_flags = directory_open_flags_for_2018(flags);
    let status = match op {
        ZXRIO_CLONE => directory
            .r#clone(modern_flags, modern_server)
            .map(|()| zx::Status::OK)
            .unwrap_or_else(fidl_error_status),
        ZXRIO_OPEN => directory
            .open(modern_flags, mode, &path, modern_server)
            .map(|()| zx::Status::OK)
            .unwrap_or_else(fidl_error_status),
        _ => zx::Status::NOT_SUPPORTED,
    };
    if status != zx::Status::OK {
        return status;
    }
    let child_mode = if op == ZXRIO_CLONE {
        fio::MODE_TYPE_DIRECTORY
    } else {
        mode
    };
    spawn_child_bridge(child_channel, modern_client.into_channel(), modern_flags, child_mode, txid);
    zx::Status::OK
}

#[cfg(fxfs_mount_root_bridge)]
fn directory_open_flags_for_2018(flags: u32) -> u32 {
    if flags & ZX_FS_FLAG_DIRECTORY != 0 {
        flags | fio::OPEN_RIGHT_WRITABLE
    } else {
        flags
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn open_or_clone_file(
    file: &fio::FileProxy,
    child_channel: zx::Channel,
    op: u32,
    flags: u32,
    txid: u32,
) -> zx::Status {
    if op != ZXRIO_CLONE {
        return zx::Status::NOT_DIR;
    }
    let (modern_client, modern_server) = match fidl::endpoints::create_endpoints::<fio::NodeMarker>() {
        Ok(endpoints) => endpoints,
        Err(error) => return fidl_error_status(error),
    };
    let status = file
        .r#clone(flags, modern_server)
        .map(|()| zx::Status::OK)
        .unwrap_or_else(fidl_error_status);
    if status != zx::Status::OK {
        return status;
    }
    spawn_child_bridge(child_channel, modern_client.into_channel(), flags, fio::MODE_TYPE_FILE, txid);
    zx::Status::OK
}

#[cfg(fxfs_mount_root_bridge)]
fn spawn_child_bridge(
    legacy_channel: zx::Channel,
    modern_channel: zx::Channel,
    flags: u32,
    mode: u32,
    txid: u32,
) {
    thread::spawn(move || {
        // Install this thread's bridge executor before any proxy is built from a
        // channel below.
        ensure_bridge_executor();
        let _bridge_executor_guard = BridgeExecutorGuard;
        if flags & ZX_FS_FLAG_DESCRIBE != 0 {
            let status = read_modern_on_open_status(&modern_channel);
            if status != zx::Status::OK {
                write_open_error_event(&legacy_channel, txid, status);
                return;
            }
        }
        let node = modern_node_from_channel(modern_channel, flags, mode);
        if flags & ZX_FS_FLAG_DESCRIBE != 0 {
            match node {
                Ok(ref node) => write_open_event(&legacy_channel, txid, zx::Status::OK, node),
                Err(status) => {
                    write_open_error_event(&legacy_channel, txid, status);
                    return;
                }
            }
        }
        if let Ok(node) = node {
            let _ = serve_mount_root_with_node(legacy_channel, Some(node), || zx::Status::OK);
        }
    });
}

#[cfg(fxfs_mount_root_bridge)]
fn read_modern_on_open_status(channel: &zx::Channel) -> zx::Status {
    let (bytes, handles) = loop {
        let mut bytes = Vec::new();
        let mut handles = Vec::new();
        match channel.read_etc_split(&mut bytes, &mut handles) {
            Ok(()) => break (bytes, handles),
            Err(zx::Status::SHOULD_WAIT) => {
                if let Err(status) = channel.as_handle_ref().wait(
                    zx::Signals::CHANNEL_READABLE | zx::Signals::CHANNEL_PEER_CLOSED,
                    zx::Time::INFINITE,
                ) {
                    return status;
                }
            }
            Err(status) => return status,
        }
    };
    for handle_info in handles {
        drop(handle_info.handle);
    }
    if bytes.len() < FIDL_STATUS_OFFSET + 4 {
        return zx::Status::IO;
    }
    zx::Status::from_raw(read_i32(&bytes, FIDL_STATUS_OFFSET))
}

#[cfg(fxfs_mount_root_bridge)]
fn modern_node_from_channel(
    modern_channel: zx::Channel,
    flags: u32,
    mode: u32,
) -> Result<ModernNode, zx::Status> {
    let async_channel =
        fidl::AsyncChannel::from_channel(modern_channel).map_err(|_| zx::Status::INTERNAL)?;
    if flags & ZX_FS_FLAG_DIRECTORY != 0 || mode & fio::MODE_TYPE_DIRECTORY != 0 {
        Ok(ModernNode::Directory(fio::DirectoryProxy::new(async_channel)))
    } else {
        Ok(ModernNode::File(fio::FileProxy::new(async_channel)))
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn write_open_event(channel: &zx::Channel, txid: u32, status: zx::Status, node: &ModernNode) {
    let mut bytes = vec![0u8; ZXRIO_DESCRIBE_SIZE];
    write_u32(&mut bytes, 0, txid);
    write_u32(&mut bytes, 12, ZXRIO_ON_OPEN);
    write_i32(&mut bytes, 16, status.into_raw());
    write_u64(&mut bytes, ZXRIO_DESCRIBE_EXTRA_PTR, FIDL_ALLOC_PRESENT);
    write_u32(&mut bytes, ZXRIO_DESCRIBE_EXTRA, fdio_protocol_for_node(node));
    let _ = channel.write_etc(&bytes, &mut []);
}

#[cfg(fxfs_mount_root_bridge)]
fn write_open_error_event(channel: &zx::Channel, txid: u32, status: zx::Status) {
    let mut bytes = vec![0u8; ZXRIO_DESCRIBE_SIZE];
    write_u32(&mut bytes, 0, txid);
    write_u32(&mut bytes, 12, ZXRIO_ON_OPEN);
    write_i32(&mut bytes, 16, status.into_raw());
    let _ = channel.write_etc(&bytes, &mut []);
}

#[cfg(fxfs_mount_root_bridge)]
fn fdio_protocol_for_node(node: &ModernNode) -> u32 {
    match node {
        ModernNode::Directory(_) => FDIO_PROTOCOL_DIRECTORY,
        ModernNode::File(_) => FDIO_PROTOCOL_FILE,
    }
}

/// Closes the modern node behind a legacy ZXRIO_CLOSE, and answers with its status.
///
/// fuchsia.io's Close is where a filesystem finishes a file: fxfs writes the
/// file's cached data back there and replies once it is on disk, and a modern
/// fdio client waits for that reply. Only replying OK and dropping the channel
/// left the write-back to a background task the filesystem cancels on
/// unmount, so a file closed just before an unmount lost what had not been
/// flushed yet -- all of it, for a file closed within the 20 s flush period
/// (OT-268).
fn close_node(node: Option<&ModernNode>) -> zx::Status {
    #[cfg(not(fxfs_mount_root_bridge))]
    {
        let _ = node;
        return zx::Status::OK;
    }
    #[cfg(fxfs_mount_root_bridge)]
    match node {
        Some(ModernNode::File(file)) => match bridge_block_on(file.close()) {
            Ok(status) => zx::Status::from_raw(status),
            Err(error) => fidl_error_status(error),
        },
        Some(ModernNode::Directory(directory)) => match bridge_block_on(directory.close()) {
            Ok(status) => zx::Status::from_raw(status),
            Err(error) => fidl_error_status(error),
        },
        None => zx::Status::OK,
    }
}

fn stat_node(node: &ModernNode) -> (zx::Status, Vec<u8>) {
    #[cfg(not(fxfs_mount_root_bridge))]
    {
        let _ = node;
        return (zx::Status::NOT_SUPPORTED, Vec::new());
    }
    #[cfg(fxfs_mount_root_bridge)]
    match node {
        ModernNode::Directory(directory) => match bridge_block_on(directory.get_attr()) {
            Ok((status, attrs)) => {
                let status = zx::Status::from_raw(status);
                if status == zx::Status::OK {
                    (status, node_attr_bytes(attrs))
                } else {
                    (status, Vec::new())
                }
            }
            Err(error) => (fidl_error_status(error), Vec::new()),
        },
        ModernNode::File(file) => match bridge_block_on(file.get_attr()) {
            Ok((status, attrs)) => {
                let status = zx::Status::from_raw(status);
                if status == zx::Status::OK {
                    (status, node_attr_bytes(attrs))
                } else {
                    (status, Vec::new())
                }
            }
            Err(error) => (fidl_error_status(error), Vec::new()),
        },
    }
}

fn read_dirents_node(node: &ModernNode, max_bytes: u64) -> (zx::Status, Vec<u8>) {
    #[cfg(not(fxfs_mount_root_bridge))]
    {
        let _ = node;
        let _ = max_bytes;
        return (zx::Status::NOT_SUPPORTED, Vec::new());
    }
    #[cfg(fxfs_mount_root_bridge)]
    match node {
        ModernNode::Directory(directory) => {
            match bridge_block_on(directory.read_dirents(max_bytes)) {
                Ok((status, dirents)) => {
                    (zx::Status::from_raw(status), fuchsia_io_dirents_to_zxrio(dirents))
                }
                Err(error) => (fidl_error_status(error), Vec::new()),
            }
        }
        ModernNode::File(_) => (zx::Status::NOT_DIR, Vec::new()),
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn read_file_node(
    node: &ModernNode,
    op: u32,
    count: u64,
    offset: i64,
) -> (zx::Status, Vec<u8>) {
    match node {
        ModernNode::File(file) => {
            let result = match op {
                ZXRIO_READ => bridge_block_on(file.read(count)),
                ZXRIO_READ_AT => bridge_block_on(file.read_at(count, offset as u64)),
                _ => return (zx::Status::NOT_SUPPORTED, Vec::new()),
            };
            match result {
                Ok((status, data)) => {
                    let status = zx::Status::from_raw(status);
                    if status == zx::Status::OK {
                        (status, data)
                    } else {
                        (status, Vec::new())
                    }
                }
                Err(error) => (fidl_error_status(error), Vec::new()),
            }
        }
        ModernNode::Directory(_) => (zx::Status::NOT_FILE, Vec::new()),
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn write_file_node(node: &ModernNode, op: u32, data: &[u8], offset: i64) -> (zx::Status, u64) {
    match node {
        ModernNode::File(file) => {
            let result = match op {
                ZXRIO_WRITE => bridge_block_on(file.write(data)),
                ZXRIO_WRITE_AT => bridge_block_on(file.write_at(data, offset as u64)),
                _ => return (zx::Status::NOT_SUPPORTED, 0),
            };
            match result {
                Ok((status, actual)) => {
                    let status = zx::Status::from_raw(status);
                    if status == zx::Status::OK {
                        (status, actual)
                    } else {
                        (status, 0)
                    }
                }
                Err(error) => (fidl_error_status(error), 0),
            }
        }
        ModernNode::Directory(_) => (zx::Status::NOT_FILE, 0),
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn seek_file_node(node: &ModernNode, offset: i64, whence: i32) -> (zx::Status, u64) {
    match node {
        ModernNode::File(file) => {
            let origin = match whence {
                0 => fio::SeekOrigin::Start,
                1 => fio::SeekOrigin::Current,
                2 => fio::SeekOrigin::End,
                _ => return (zx::Status::INVALID_ARGS, 0),
            };
            match bridge_block_on(file.seek(offset, origin)) {
                Ok((status, new_offset)) => {
                    let status = zx::Status::from_raw(status);
                    if status == zx::Status::OK {
                        (status, new_offset)
                    } else {
                        (status, 0)
                    }
                }
                Err(error) => (fidl_error_status(error), 0),
            }
        }
        ModernNode::Directory(_) => (zx::Status::NOT_FILE, 0),
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn truncate_file_node(node: &ModernNode, length: u64) -> zx::Status {
    match node {
        ModernNode::File(file) => match bridge_block_on(file.truncate(length)) {
            Ok(status) => zx::Status::from_raw(status),
            Err(error) => fidl_error_status(error),
        },
        ModernNode::Directory(_) => zx::Status::NOT_FILE,
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn unlink_node(node: &ModernNode, name: &[u8]) -> zx::Status {
    match node {
        ModernNode::Directory(directory) => {
            let name = match std::str::from_utf8(name) {
                Ok(name) => name,
                Err(_) => return zx::Status::BAD_PATH,
            };
            let options = fidl_fuchsia_io2::UnlinkOptions::EMPTY;
            match bridge_block_on(directory.unlink(name, options)) {
                Ok(Ok(())) => zx::Status::OK,
                Ok(Err(status)) => zx::Status::from_raw(status),
                Err(error) => fidl_error_status(error),
            }
        }
        ModernNode::File(_) => zx::Status::NOT_DIR,
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn mmap_file_node(node: &ModernNode, data: &[u8]) -> (zx::Status, Vec<u8>, Option<zx::Handle>) {
    match node {
        ModernNode::File(file) => {
            if data.len() != ZXRIO_MMAP_DATA_SIZE {
                return (zx::Status::INVALID_ARGS, Vec::new(), None);
            }
            let flags = read_i32(data, 16);
            let vmo_flags = mmap_flags_to_fuchsia_io(flags);
            match bridge_block_on(file.get_buffer(vmo_flags)) {
                Ok((status, buffer)) => {
                    let status = zx::Status::from_raw(status);
                    if status != zx::Status::OK {
                        return (status, Vec::new(), None);
                    }
                    match buffer {
                        Some(buffer) => {
                            let mut response = data.to_vec();
                            write_u64(&mut response, 8, buffer.size);
                            (status, response, Some(buffer.vmo.into_handle()))
                        }
                        None => (zx::Status::IO, Vec::new(), None),
                    }
                }
                Err(error) => (fidl_error_status(error), Vec::new(), None),
            }
        }
        ModernNode::Directory(_) => (zx::Status::NOT_FILE, Vec::new(), None),
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn get_vmo_file_node(node: &ModernNode, data: &[u8]) -> (zx::Status, Option<zx::Handle>) {
    match node {
        ModernNode::File(file) => {
            if data.len() < 4 {
                return (zx::Status::INVALID_ARGS, None);
            }
            let flags = read_u32(data, 0) as i32;
            let vmo_flags = mmap_flags_to_fuchsia_io(flags);
            match bridge_block_on(file.get_buffer(vmo_flags)) {
                Ok((status, buffer)) => {
                    let status = zx::Status::from_raw(status);
                    if status != zx::Status::OK {
                        return (status, None);
                    }
                    match buffer {
                        Some(buffer) => (status, Some(buffer.vmo.into_handle())),
                        None => (zx::Status::IO, None),
                    }
                }
                Err(error) => (fidl_error_status(error), None),
            }
        }
        ModernNode::Directory(_) => (zx::Status::NOT_FILE, None),
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn get_vmo_response_bytes(txid: u32, status: zx::Status, present: bool) -> Vec<u8> {
    let mut bytes = vec![0u8; 24];
    write_u32(&mut bytes, 0, txid);
    write_u32(&mut bytes, 12, ZXFIDL_GET_VMO);
    write_i32(&mut bytes, 16, status.into_raw());
    write_u32(&mut bytes, 20, if present { u32::MAX } else { 0 });
    bytes
}

#[cfg(fxfs_mount_root_bridge)]
fn mmap_flags_to_fuchsia_io(flags: i32) -> u32 {
    let mut vmo_flags = 0;
    if flags & FDIO_MMAP_FLAG_READ != 0 {
        vmo_flags |= fio::VMO_FLAG_READ;
    }
    if flags & FDIO_MMAP_FLAG_WRITE != 0 {
        vmo_flags |= fio::VMO_FLAG_WRITE;
    }
    // 2018 fdio_get_vmo_clone requests EXEC by default even for non-executable data files.
    // Do not propagate implicit EXEC to fuchsia.io.
    if flags & FDIO_MMAP_FLAG_PRIVATE != 0 {
        vmo_flags |= fio::VMO_FLAG_PRIVATE;
    }
    if flags & FDIO_MMAP_FLAG_EXACT != 0 {
        vmo_flags |= fio::VMO_FLAG_EXACT;
    }
    vmo_flags
}

fn sync_or_rewind_node(node: &ModernNode, op: u32) -> zx::Status {
    #[cfg(not(fxfs_mount_root_bridge))]
    {
        let _ = node;
        let _ = op;
        return zx::Status::NOT_SUPPORTED;
    }
    #[cfg(fxfs_mount_root_bridge)]
    match node {
        ModernNode::Directory(directory) => match op {
            ZXRIO_SYNC => match bridge_block_on(directory.sync()) {
                Ok(status) => zx::Status::from_raw(status),
                Err(error) => fidl_error_status(error),
            },
            ZXRIO_REWIND => match bridge_block_on(directory.rewind()) {
                Ok(status) => zx::Status::from_raw(status),
                Err(error) => fidl_error_status(error),
            },
            _ => zx::Status::NOT_SUPPORTED,
        },
        ModernNode::File(file) => match op {
            ZXRIO_SYNC => match bridge_block_on(file.sync()) {
                Ok(status) => zx::Status::from_raw(status),
                Err(error) => fidl_error_status(error),
            },
            ZXRIO_REWIND => match bridge_block_on(file.seek(0, fio::SeekOrigin::Start)) {
                Ok((status, _)) => zx::Status::from_raw(status),
                Err(error) => fidl_error_status(error),
            },
            _ => zx::Status::NOT_SUPPORTED,
        },
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn fidl_error_status(error: fidl::Error) -> zx::Status {
    // The real (v2) fidl::Error carries the full transport/encoding variant set,
    // so map every status-bearing variant to its zx::Status and treat the rest as
    // FIDL wire-integrity failures.
    match error {
        fidl::Error::ClientChannelClosed { status, .. }
        | fidl::Error::ClientWrite(status)
        | fidl::Error::ClientRead(status)
        | fidl::Error::ClientCall(status)
        | fidl::Error::ClientEvent(status)
        | fidl::Error::ServerResponseWrite(status)
        | fidl::Error::ServerRequestRead(status)
        | fidl::Error::ServerEpitaphWrite(status)
        | fidl::Error::HandleReplace(status)
        | fidl::Error::ChannelPairCreate(status)
        | fidl::Error::AsyncChannel(status) => zx::Status::from_raw(status.into_raw()),
        fidl::Error::PollAfterCompletion => zx::Status::BAD_STATE,
        // All remaining variants are FIDL encoding/decoding/protocol errors.
        _ => zx::Status::IO_DATA_INTEGRITY,
    }
}

#[cfg(fxfs_mount_root_bridge)]
fn node_attr_bytes(attrs: fio::NodeAttributes) -> Vec<u8> {
    // Encode attributes in the 2018 vnattr_t layout.
    let mut bytes = vec![0u8; 64];
    let mode = if attrs.mode == 0 {
        V_TYPE_DIR | V_IRUSR
    } else {
        attrs.mode
    };
    write_u32(&mut bytes, 4, mode);
    write_u64(&mut bytes, 8, attrs.id);
    write_u64(&mut bytes, 16, attrs.content_size);
    write_u64(&mut bytes, 24, VNATTR_BLKSIZE);
    write_u64(&mut bytes, 32, attrs.storage_size / VNATTR_BLKSIZE);
    write_u64(&mut bytes, 40, attrs.link_count);
    write_u64(&mut bytes, 48, attrs.creation_time);
    write_u64(&mut bytes, 56, attrs.modification_time);
    bytes
}

fn legacy_dir_attr_bytes() -> Vec<u8> {
    // Encode attributes in the 2018 vnattr_t layout.
    let mut bytes = vec![0u8; 64];
    write_u32(&mut bytes, 4, V_TYPE_DIR | V_IRUSR);
    write_u64(&mut bytes, 8, 1);
    write_u64(&mut bytes, 16, 512);
    write_u64(&mut bytes, 24, VNATTR_BLKSIZE);
    write_u64(&mut bytes, 32, 0);
    write_u64(&mut bytes, 40, 1);
    bytes
}

#[cfg(fxfs_mount_root_bridge)]
fn fuchsia_io_dirents_to_zxrio(dirents: Vec<u8>) -> Vec<u8> {
    let mut output = Vec::new();
    let mut offset = 0;
    while offset + 10 <= dirents.len() {
        let inode = read_u64(&dirents, offset);
        let name_len = dirents[offset + 8] as usize;
        let type_ = dirents[offset + 9];
        offset += 10;
        if offset + name_len > dirents.len() {
            break;
        }
        let name = &dirents[offset..offset + name_len];
        offset += name_len;

        let entry_size = align4(8 + name.len() + 1);
        let start = output.len();
        output.resize(start + entry_size, 0);
        write_u32(&mut output, start, entry_size as u32);
        write_u32(&mut output, start + 4, fuchsia_io_type_to_zxrio_type(type_));
        output[start + 8..start + 8 + name.len()].copy_from_slice(name);
        output[start + 8 + name.len()] = 0;
        let _ = inode;
    }
    output
}

#[cfg(fxfs_mount_root_bridge)]
fn fuchsia_io_type_to_zxrio_type(type_: u8) -> u32 {
    let mode = match type_ {
        fio::DIRENT_TYPE_DIRECTORY => V_TYPE_DIR,
        fio::DIRENT_TYPE_FILE => V_TYPE_FILE,
        _ => 0,
    };
    (mode & 0o170000) >> 12
}

#[cfg(fxfs_mount_root_bridge)]
fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[cfg(fxfs_mount_root_bridge)]
fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn read_i32(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_i64(bytes: &[u8], offset: usize) -> i64 {
    i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_i32(bytes: &mut [u8], offset: usize, value: i32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_i64(bytes: &mut [u8], offset: usize, value: i64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}
