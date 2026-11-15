#![allow(non_camel_case_types)]

pub use fuchsia_zircon_types::*;

pub const ZX_INFO_VMO: zx_object_info_topic_t = 22;
pub const ZX_INFO_STREAM: zx_object_info_topic_t = 26;
pub const ZX_OBJ_TYPE_NONE: zx_obj_type_t = 0;
pub const ZX_OBJ_TYPE_CHANNEL: zx_obj_type_t = 4;
pub const ZX_OBJ_TYPE_EVENT: zx_obj_type_t = 5;
pub const ZX_OBJ_TYPE_SOCKET: zx_obj_type_t = 14;
// zx-abi: kernel name ZX_OBJ_TYPE_EVENT_PAIR
pub const ZX_OBJ_TYPE_EVENTPAIR: zx_obj_type_t = 16;
// The object type numbers below are this tree's kernel's, which differ
// from modern Fuchsia's for log, stream and pager objects, and in NORA's
// zircon from Nebula's for stream and pager objects.
pub const ZX_OBJ_TYPE_LOG: zx_obj_type_t = 12;
pub const ZX_OBJ_TYPE_GUEST: zx_obj_type_t = 20;
#[cfg(not(zircon_nora))]
pub const ZX_OBJ_TYPE_STREAM: zx_obj_type_t = 34;
#[cfg(not(zircon_nora))]
pub const ZX_OBJ_TYPE_PAGER: zx_obj_type_t = 33;
#[cfg(zircon_nora)]
pub const ZX_OBJ_TYPE_STREAM: zx_obj_type_t = 29;
#[cfg(zircon_nora)]
pub const ZX_OBJ_TYPE_PAGER: zx_obj_type_t = 28;

pub const ZX_CHANNEL_MAX_MSG_BYTES: u32 = 65536;
pub const ZX_CHANNEL_MAX_MSG_HANDLES: u32 = 64;
// Returned by the second (read) phase of zx_channel_call; the underlying error
// is delivered via the call's read_status out-param.
pub const ZX_ERR_CALL_FAILED: zx_status_t = -5;
// This kernel has no zx_channel_write_etc or zx_channel_call_etc.
// HandleDisposition::into_raw builds these operations, and Channel::write_etc
// and call_etc reject any but a move, passing the moved handles to
// zx_channel_write or zx_channel_call.
// zx-abi: translated by fuchsia_zircon::Channel::write_etc
// zx-abi: translated by fuchsia_zircon::Channel::call_etc
pub const ZX_HANDLE_OP_MOVE: u32 = 0;
// zx-abi: translated by fuchsia_zircon::HandleDisposition::into_raw
pub const ZX_HANDLE_OP_DUPLICATE: u32 = 1;
#[cfg(not(zircon_nora))]
pub const ZX_DEFAULT_CHANNEL_RIGHTS: zx_rights_t =
    ZX_RIGHT_TRANSFER | ZX_RIGHT_WAIT | ZX_RIGHT_INSPECT | ZX_RIGHT_READ | ZX_RIGHT_WRITE |
        ZX_RIGHT_SIGNAL | ZX_RIGHT_SIGNAL_PEER;
// NORA's zircon also gives a channel its property rights.
#[cfg(zircon_nora)]
pub const ZX_DEFAULT_CHANNEL_RIGHTS: zx_rights_t =
    ZX_RIGHT_TRANSFER | ZX_RIGHT_WAIT | ZX_RIGHT_INSPECT | ZX_RIGHT_READ | ZX_RIGHT_WRITE |
        ZX_RIGHT_SIGNAL | ZX_RIGHT_SIGNAL_PEER | ZX_RIGHT_GET_PROPERTY |
        ZX_RIGHT_SET_PROPERTY;

pub const ZX_VMO_RESIZABLE: u32 = 1 << 1;
// These match the ZX_INFO_VMO_* flag bits now populated by the 2018 kernel's
// ZX_INFO_VMO topic (see zircon/system/public/zircon/syscalls/object.h).
pub const ZX_INFO_VMO_PAGER_BACKED: u32 = 1 << 5;
pub const ZX_VMO_CLONE_COPY_ON_WRITE: u32 = 1;
// Vmo::create_child copies a snapshot child itself and drops the options this
// kernel's zx_vmo_clone lacks; Vmo::op_range writes zeroes for ZERO.
// zx-abi: translated by fuchsia_zircon::Vmo::create_child
pub const ZX_VMO_CHILD_SNAPSHOT: u32 = ZX_VMO_CLONE_COPY_ON_WRITE;
// zx-abi: translated by fuchsia_zircon::Vmo::create_child
pub const ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE: u32 = ZX_VMO_CLONE_COPY_ON_WRITE;
// zx-abi: translated by fuchsia_zircon::Vmo::create_child
pub const ZX_VMO_CHILD_RESIZABLE: u32 = 0;
// zx-abi: translated by fuchsia_zircon::Vmo::create_child
pub const ZX_VMO_CHILD_SLICE: u32 = 0;
// zx-abi: translated by fuchsia_zircon::Vmo::create_child
pub const ZX_VMO_CHILD_NO_WRITE: u32 = 0;
// zx-abi: translated by fuchsia_zircon::Vmo::op_range
pub const ZX_VMO_OP_ZERO: u32 = 0;
pub const ZX_VMO_OP_DONT_NEED: u32 = 11;
pub const ZX_WAIT_ASYNC_ONCE: u32 = 0;
pub const ZX_WAIT_ASYNC_REPEATING: u32 = 1;
pub const ZX_FIFO_READABLE: zx_signals_t = ZX_OBJECT_READABLE;
pub const ZX_FIFO_WRITABLE: zx_signals_t = ZX_OBJECT_WRITABLE;
pub const ZX_FIFO_PEER_CLOSED: zx_signals_t = ZX_OBJECT_PEER_CLOSED;
pub const ZX_SOCKET_SHUTDOWN_WRITE: u32 = 1 << 0;
pub const ZX_SOCKET_SHUTDOWN_READ: u32 = 1 << 1;
// The 2018 kernel exposes socket buffer accounting through object properties,
// not a ZX_INFO_SOCKET topic (which does not exist in this kernel).
pub const ZX_PROP_SOCKET_RX_BUF_MAX: u32 = 8;
pub const ZX_PROP_SOCKET_RX_BUF_SIZE: u32 = 9;
pub const ZX_PROP_SOCKET_TX_BUF_MAX: u32 = 10;
pub const ZX_PROP_SOCKET_TX_BUF_SIZE: u32 = 11;
pub const ZX_STREAM_MODE_READ: u32 = 1 << 0;
pub const ZX_STREAM_MODE_WRITE: u32 = 1 << 1;
pub const ZX_STREAM_APPEND: u32 = 1 << 0;
pub const ZX_STREAM_SEEK_ORIGIN_START: zx_stream_seek_origin_t = 0;
pub const ZX_STREAM_SEEK_ORIGIN_CURRENT: zx_stream_seek_origin_t = 1;
pub const ZX_STREAM_SEEK_ORIGIN_END: zx_stream_seek_origin_t = 2;

#[repr(C)]
#[derive(Default, Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_info_vmo_t {
    pub koid: zx_koid_t,
    pub name: [u8; ZX_MAX_NAME_LEN],
    pub size_bytes: u64,
    pub parent_koid: zx_koid_t,
    pub num_children: usize,
    pub num_mappings: usize,
    pub share_count: usize,
    pub flags: u32,
    pub committed_bytes: u64,
    pub handle_rights: zx_rights_t,
}

#[repr(C)]
#[derive(Default, Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_info_stream_t {
    pub options: u32,
    pub padding1: [u8; 4],
    pub seek: zx_off_t,
    pub content_size: u64,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_iovec_t {
    pub buffer: *const u8,
    pub capacity: usize,
}

// zx-abi: translated by fuchsia_zircon::HandleDisposition::into_raw
#[repr(C)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_handle_disposition_t {
    pub operation: u32,
    pub handle: zx_handle_t,
    pub type_: zx_obj_type_t,
    pub rights: zx_rights_t,
    pub result: zx_status_t,
}

#[repr(u32)]
#[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
pub enum zx_packet_type_t {
    #[default]
    ZX_PKT_TYPE_USER = 0,
    ZX_PKT_TYPE_SIGNAL_ONE = 1,
    ZX_PKT_TYPE_GUEST_BELL = 3,
    ZX_PKT_TYPE_GUEST_MEM = 4,
    ZX_PKT_TYPE_GUEST_IO = 5,
    ZX_PKT_TYPE_GUEST_VCPU = 6,
    ZX_PKT_TYPE_INTERRUPT = 7,
    ZX_PKT_TYPE_PAGE_REQUEST = 9,
    #[doc(hidden)]
    __Nonexhaustive,
}

pub type zx_packet_user_t = [u8; 32];

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct zx_packet_signal_t {
    pub trigger: zx_signals_t,
    pub observed: zx_signals_t,
    pub count: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_packet_guest_bell_t {
    pub addr: zx_vaddr_t,
    pub reserved0: u64,
    pub reserved1: u64,
    pub reserved2: u64,
}

#[repr(C)]
#[cfg(target_arch = "aarch64")]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_packet_guest_mem_t {
    pub addr: zx_vaddr_t,
    pub access_size: u8,
    pub sign_extend: bool,
    pub xt: u8,
    pub read: bool,
    pub data: u64,
    pub reserved: u64,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_packet_guest_io_t {
    pub port: u16,
    pub access_size: u8,
    pub input: bool,
    pub data: [u8; 4],
    pub reserved0: u64,
    pub reserved1: u64,
    pub reserved2: u64,
}

#[repr(u16)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum zx_page_request_command_t {
    ZX_PAGER_VMO_READ = 1,
    ZX_PAGER_VMO_DIRTY = 2,
    ZX_PAGER_VMO_COMPLETE = 3,
    #[doc(hidden)]
    __Nonexhaustive,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct zx_packet_page_request_t {
    pub command: zx_page_request_command_t,
    pub flags: u16,
    pub reserved0: u32,
    pub offset: u64,
    pub length: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
pub struct zx_port_packet_t {
    pub key: u64,
    pub packet_type: zx_packet_type_t,
    pub status: i32,
    pub union: [u8; 32],
}

/// Arguments for `zx_channel_call`. Mirrors the kernel's `zx_channel_call_args_t`.
#[repr(C)]
pub struct zx_channel_call_args_t {
    pub wr_bytes: *const u8,
    pub wr_handles: *const zx_handle_t,
    pub rd_bytes: *mut u8,
    pub rd_handles: *mut zx_handle_t,
    pub wr_num_bytes: u32,
    pub wr_num_handles: u32,
    pub rd_num_bytes: u32,
    pub rd_num_handles: u32,
}

#[link(name = "zircon")]
extern "C" {
    pub fn zx_channel_create(
        options: u32,
        out0: *mut zx_handle_t,
        out1: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_channel_read(
        handle: zx_handle_t,
        options: u32,
        bytes: *mut u8,
        handles: *mut zx_handle_t,
        num_bytes: u32,
        num_handles: u32,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
    ) -> zx_status_t;
    pub fn zx_channel_read_etc(
        handle: zx_handle_t,
        options: u32,
        bytes: *mut u8,
        handles: *mut zx_handle_info_t,
        num_bytes: u32,
        num_handles: u32,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
    ) -> zx_status_t;
    pub fn zx_channel_write(
        handle: zx_handle_t,
        options: u32,
        bytes: *const u8,
        num_bytes: u32,
        handles: *const zx_handle_t,
        num_handles: u32,
    ) -> zx_status_t;
    pub fn zx_channel_call(
        handle: zx_handle_t,
        options: u32,
        deadline: zx_time_t,
        args: *const zx_channel_call_args_t,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
        // The 2018 kernel's zx_channel_call carries a trailing read_status
        // out-param (optional, may be null). Omitting it is an ABI/arity
        // mismatch against the linked vDSO, so it must be declared.
        read_status: *mut zx_status_t,
    ) -> zx_status_t;
    // Bound to the vDSO's _zx_cprng_draw alias: binaries wrap zx_cprng_draw
    // for std's two-argument call, and that wrap must not intercept a caller
    // that already passes `actual`.
    #[link_name = "_zx_cprng_draw"]
    pub fn zx_cprng_draw(
        buffer: *mut u8,
        buffer_size: usize,
        // Same ABI/arity story as zx_channel_call above: the 2018 kernel
        // reports the number of bytes drawn through a trailing out-param,
        // and caps each call at ZX_CPRNG_DRAW_MAX_LEN. The modern
        // two-argument form leaves this as whatever is in x2, which the
        // kernel then stores through.
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_deadline_after(nanoseconds: zx_duration_t) -> zx_time_t;
    // This tree's kernel takes the length as a uint32_t; zx_debug_write below
    // keeps the modern usize signature for its callers. NORA's zircon takes a
    // size_t.
    #[cfg(not(zircon_nora))]
    #[link_name = "zx_debug_write"]
    fn zx_debug_write_syscall(buffer: *const u8, length: u32) -> zx_status_t;
    #[cfg(zircon_nora)]
    #[link_name = "zx_debug_write"]
    fn zx_debug_write_syscall(buffer: *const u8, length: usize) -> zx_status_t;
    pub fn zx_event_create(options: u32, out: *mut zx_handle_t) -> zx_status_t;
    pub fn zx_fifo_create(
        count: u32,
        elemsize: u32,
        options: u32,
        out0: *mut zx_handle_t,
        out1: *mut zx_handle_t,
    ) -> zx_status_t;
    // This kernel's fifo transfer takes a byte length and reports the number of
    // elements moved; there is no (handle, elem_size, data, count) spelling of
    // it.  The _old names are that same call without the deprecation attribute,
    // and are what every in-tree caller uses, block-client/client.c among them.
    pub fn zx_fifo_read_old(
        handle: zx_handle_t,
        entries: *mut u8,
        len: usize,
        actual: *mut u32,
    ) -> zx_status_t;
    pub fn zx_fifo_write_old(
        handle: zx_handle_t,
        entries: *const u8,
        len: usize,
        actual: *mut u32,
    ) -> zx_status_t;
    pub fn zx_handle_close(handle: zx_handle_t) -> zx_status_t;
    pub fn zx_handle_duplicate(
        handle: zx_handle_t,
        rights: zx_rights_t,
        out: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_handle_replace(
        handle: zx_handle_t,
        rights: zx_rights_t,
        out: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_nanosleep(deadline: zx_time_t) -> zx_status_t;
    pub fn zx_object_get_info(
        handle: zx_handle_t,
        topic: u32,
        buffer: *mut u8,
        buffer_size: usize,
        actual_count: *mut usize,
        avail_count: *mut usize,
    ) -> zx_status_t;
    pub fn zx_object_get_property(
        handle: zx_handle_t,
        property: u32,
        value: *mut u8,
        size: usize,
    ) -> zx_status_t;
    pub fn zx_object_set_property(
        handle: zx_handle_t,
        property: u32,
        value: *const u8,
        size: usize,
    ) -> zx_status_t;
    pub fn zx_object_signal(
        handle: zx_handle_t,
        clear_mask: zx_signals_t,
        set_mask: zx_signals_t,
    ) -> zx_status_t;
    pub fn zx_object_signal_peer(
        handle: zx_handle_t,
        clear_mask: zx_signals_t,
        set_mask: zx_signals_t,
    ) -> zx_status_t;
    pub fn zx_object_wait_async(
        handle: zx_handle_t,
        port_handle: zx_handle_t,
        key: u64,
        signals: zx_signals_t,
        options: u32,
    ) -> zx_status_t;
    pub fn zx_object_wait_one(
        handle: zx_handle_t,
        waitfor: zx_signals_t,
        deadline: zx_time_t,
        observed: *mut zx_signals_t,
    ) -> zx_status_t;
    pub fn zx_pager_create(options: u32, out: *mut zx_handle_t) -> zx_status_t;
    pub fn zx_pager_create_vmo(
        pager: zx_handle_t,
        options: u32,
        port: zx_handle_t,
        key: u64,
        size: u64,
        out: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_pager_detach_vmo(pager: zx_handle_t, vmo: zx_handle_t) -> zx_status_t;
    pub fn zx_pager_op_range(
        pager: zx_handle_t,
        op: u32,
        pager_vmo: zx_handle_t,
        offset: u64,
        length: u64,
        data: u64,
    ) -> zx_status_t;
    pub fn zx_pager_supply_pages(
        pager: zx_handle_t,
        pager_vmo: zx_handle_t,
        offset: u64,
        length: u64,
        aux_vmo: zx_handle_t,
        aux_offset: u64,
    ) -> zx_status_t;
    pub fn zx_port_create(options: u32, out: *mut zx_handle_t) -> zx_status_t;
    pub fn zx_port_queue(
        handle: zx_handle_t,
        packet: *const zx_port_packet_t,
        count: usize,
    ) -> zx_status_t;
    pub fn zx_port_wait(
        handle: zx_handle_t,
        deadline: zx_time_t,
        packet: *mut zx_port_packet_t,
        count: usize,
    ) -> zx_status_t;
    pub fn zx_socket_create(
        options: u32,
        out0: *mut zx_handle_t,
        out1: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_socket_read(
        handle: zx_handle_t,
        options: u32,
        buffer: *mut u8,
        buffer_size: usize,
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_socket_write(
        handle: zx_handle_t,
        options: u32,
        buffer: *const u8,
        buffer_size: usize,
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_stream_create(
        options: u32,
        vmo: zx_handle_t,
        seek: zx_off_t,
        out: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_stream_readv(
        handle: zx_handle_t,
        options: u32,
        vector: *const zx_iovec_t,
        vector_count: usize,
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_stream_readv_at(
        handle: zx_handle_t,
        options: u32,
        offset: zx_off_t,
        vector: *const zx_iovec_t,
        vector_count: usize,
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_stream_seek(
        handle: zx_handle_t,
        whence: zx_stream_seek_origin_t,
        offset: i64,
        out_seek: *mut zx_off_t,
    ) -> zx_status_t;
    pub fn zx_stream_writev(
        handle: zx_handle_t,
        options: u32,
        vector: *const zx_iovec_t,
        vector_count: usize,
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_stream_writev_at(
        handle: zx_handle_t,
        options: u32,
        offset: zx_off_t,
        vector: *const zx_iovec_t,
        vector_count: usize,
        actual: *mut usize,
    ) -> zx_status_t;
    pub fn zx_system_get_num_cpus() -> u32;
    pub fn zx_system_get_physmem() -> u64;
    pub fn zx_task_kill(handle: zx_handle_t) -> zx_status_t;
    pub fn zx_ticks_get() -> zx_ticks_t;
    pub fn zx_vmo_clone(
        handle: zx_handle_t,
        options: u32,
        offset: u64,
        size: u64,
        out: *mut zx_handle_t,
    ) -> zx_status_t;
    pub fn zx_vmo_create(size: u64, options: u32, out: *mut zx_handle_t) -> zx_status_t;
    pub fn zx_vmo_get_size(handle: zx_handle_t, size: *mut u64) -> zx_status_t;
    pub fn zx_vmo_op_range(
        handle: zx_handle_t,
        op: u32,
        offset: u64,
        size: u64,
        buffer: *mut u8,
        buffer_size: usize,
    ) -> zx_status_t;
    pub fn zx_vmo_read(
        handle: zx_handle_t,
        data: *mut u8,
        offset: u64,
        len: usize,
    ) -> zx_status_t;
    pub fn zx_vmo_set_size(handle: zx_handle_t, size: u64) -> zx_status_t;
    pub fn zx_vmo_write(
        handle: zx_handle_t,
        data: *const u8,
        offset: u64,
        len: usize,
    ) -> zx_status_t;

    // Guest-trap + vmar syscalls for machina-virtio-device; superseded by the
    // real fuchsia_zircon.
    pub fn zx_guest_set_trap(
        handle: zx_handle_t,
        kind: u32,
        addr: usize,
        size: usize,
        port_handle: zx_handle_t,
        key: u64,
    ) -> zx_status_t;
    #[cfg(not(zircon_nora))]
    pub fn zx_vmar_map(
        handle: zx_handle_t,
        map_flags: u32,
        vmar_offset: usize,
        vmo: zx_handle_t,
        vmo_offset: u64,
        len: usize,
        mapped_addr: *mut usize,
    ) -> zx_status_t;
    // NORA's zircon takes the flags after the length; zx_vmar_map below keeps
    // the flags-second signature for its callers.
    #[cfg(zircon_nora)]
    #[link_name = "zx_vmar_map"]
    fn zx_vmar_map_syscall(
        handle: zx_handle_t,
        vmar_offset: usize,
        vmo: zx_handle_t,
        vmo_offset: u64,
        len: usize,
        map_flags: u32,
        mapped_addr: *mut usize,
    ) -> zx_status_t;
    pub fn zx_vmar_unmap(handle: zx_handle_t, addr: usize, len: usize) -> zx_status_t;
}

/// Writes `buffer` to the kernel debug log. The kernel reads a 32-bit length,
/// so a longer buffer is cut at `u32::MAX` bytes.
#[cfg(not(zircon_nora))]
pub unsafe fn zx_debug_write(buffer: *const u8, buffer_size: usize) -> zx_status_t {
    zx_debug_write_syscall(buffer, core::cmp::min(buffer_size, u32::MAX as usize) as u32)
}

/// Writes `buffer` to the kernel debug log.
#[cfg(zircon_nora)]
pub unsafe fn zx_debug_write(buffer: *const u8, buffer_size: usize) -> zx_status_t {
    zx_debug_write_syscall(buffer, buffer_size)
}

/// Maps `len` bytes of `vmo` from `vmo_offset` into `handle`, flags second as
/// in Nebula's interface.
#[cfg(zircon_nora)]
pub unsafe fn zx_vmar_map(
    handle: zx_handle_t,
    map_flags: u32,
    vmar_offset: usize,
    vmo: zx_handle_t,
    vmo_offset: u64,
    len: usize,
    mapped_addr: *mut usize,
) -> zx_status_t {
    zx_vmar_map_syscall(handle, vmar_offset, vmo, vmo_offset, len, map_flags, mapped_addr)
}

// Guest-trap kind + vmar permission options.
pub const ZX_GUEST_TRAP_BELL: u32 = 0;
pub const ZX_VM_PERM_READ: u32 = 1 << 0;
pub const ZX_VM_PERM_WRITE: u32 = 1 << 1;
