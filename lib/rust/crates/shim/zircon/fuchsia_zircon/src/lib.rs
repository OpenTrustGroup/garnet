// SPDX-License-Identifier: BSD-3-Clause

use std::fmt;
use std::marker::PhantomData;
use std::mem::{self, ManuallyDrop, MaybeUninit};
use std::ops;
use std::ptr;
use std::sync::Mutex;
use std::time as stdtime;

pub mod sys {
    pub use fuchsia_zircon_sys::*;
}

pub use fuchsia_zircon_status::*;

macro_rules! zircon_flags {
    (
        $(#[$attr:meta])*
        pub struct $name:ident: $ty:ty {
            $(
                $(#[$const_attr:meta])*
                const $const_name:ident = $const_value:expr;
            )*
        }
    ) => {
        $(#[$attr])*
        #[derive(Default, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
        #[repr(transparent)]
        pub struct $name($ty);

        impl $name {
            $(
                $(#[$const_attr])*
                pub const $const_name: $name = $name($const_value);
            )*

            pub const fn empty() -> $name {
                $name(0)
            }

            pub const fn bits(self) -> $ty {
                self.0
            }

            pub const fn from_bits_truncate(bits: $ty) -> $name {
                $name(bits)
            }

            pub const fn from_bits_const(bits: $ty) -> Option<$name> {
                Some($name(bits))
            }

            pub const fn contains(self, other: $name) -> bool {
                (self.0 & other.0) == other.0
            }

            pub fn remove(&mut self, other: $name) {
                self.0 &= !other.0;
            }

            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({:#x})"), self.0)
            }
        }

        impl ops::BitOr for $name {
            type Output = $name;

            fn bitor(self, rhs: $name) -> $name {
                $name(self.0 | rhs.0)
            }
        }

        impl ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: $name) {
                self.0 |= rhs.0;
            }
        }

        impl ops::BitAnd for $name {
            type Output = $name;

            fn bitand(self, rhs: $name) -> $name {
                $name(self.0 & rhs.0)
            }
        }

        impl ops::Sub for $name {
            type Output = $name;

            fn sub(self, rhs: $name) -> $name {
                $name(self.0 & !rhs.0)
            }
        }
    };
}

macro_rules! impl_handle_based {
    ($type_name:ident) => {
        impl AsHandleRef for $type_name {
            fn as_handle_ref(&self) -> HandleRef<'_> {
                self.0.as_handle_ref()
            }
        }

        impl From<Handle> for $type_name {
            fn from(handle: Handle) -> $type_name {
                $type_name(handle)
            }
        }

        impl From<$type_name> for Handle {
            fn from(handle: $type_name) -> Handle {
                handle.0
            }
        }

        impl HandleBased for $type_name {}
    };
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Koid(sys::zx_koid_t);

impl Koid {
    pub fn from_raw(raw: sys::zx_koid_t) -> Koid {
        Koid(raw)
    }

    pub fn raw_koid(&self) -> sys::zx_koid_t {
        self.0
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Handle(sys::zx_handle_t);

impl Handle {
    #[inline(always)]
    pub const fn invalid() -> Handle {
        Handle(sys::ZX_HANDLE_INVALID)
    }

    pub const unsafe fn from_raw(raw: sys::zx_handle_t) -> Handle {
        Handle(raw)
    }

    pub fn is_invalid(&self) -> bool {
        self.0 == sys::ZX_HANDLE_INVALID
    }

    pub fn into_raw(self) -> sys::zx_handle_t {
        let raw = self.0;
        mem::forget(self);
        raw
    }

    pub fn replace(self, rights: Rights) -> Result<Handle, Status> {
        let handle = self.0;
        let mut out = 0;
        let status = unsafe { sys::zx_handle_replace(handle, rights.bits(), &mut out) };
        ok(status).map(|()| Handle(out))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.0 != sys::ZX_HANDLE_INVALID {
            unsafe {
                sys::zx_handle_close(self.0);
            }
        }
    }
}

impl AsHandleRef for Handle {
    fn as_handle_ref(&self) -> HandleRef<'_> {
        Unowned { inner: ManuallyDrop::new(Handle(self.0)), marker: PhantomData }
    }
}

impl HandleBased for Handle {}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Unowned<'a, T> {
    inner: ManuallyDrop<T>,
    marker: PhantomData<&'a T>,
}

impl<'a, T> ops::Deref for Unowned<'a, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &*self.inner
    }
}

pub type HandleRef<'a> = Unowned<'a, Handle>;

impl<'a, T: HandleBased> Unowned<'a, T> {
    pub unsafe fn from_raw_handle(handle: sys::zx_handle_t) -> Self {
        Unowned { inner: ManuallyDrop::new(T::from(Handle::from_raw(handle))), marker: PhantomData }
    }

    pub fn raw_handle(&self) -> sys::zx_handle_t {
        self.inner.raw_handle()
    }

    pub fn is_invalid(&self) -> bool {
        self.raw_handle() == sys::ZX_HANDLE_INVALID
    }

    pub fn duplicate(&self, rights: Rights) -> Result<T, Status> {
        let mut out = 0;
        let status =
            unsafe { sys::zx_handle_duplicate(self.raw_handle(), rights.bits(), &mut out) };
        ok(status).map(|()| T::from(Handle(out)))
    }

    pub fn signal(&self, clear_mask: Signals, set_mask: Signals) -> Result<(), Status> {
        let status =
            unsafe { sys::zx_object_signal(self.raw_handle(), clear_mask.bits(), set_mask.bits()) };
        ok(status)
    }

    pub fn wait(&self, signals: Signals, deadline: Time) -> Result<Signals, Status> {
        // The 2018 kernel's zx_time_t is unsigned
        // (zircon/system/public/zircon/types.h), so a negative deadline — which
        // modern callers use to mean "already past", ZX_TIME_INFINITE_PAST being
        // i64::MIN — arrives as a huge positive instant roughly 292 years out
        // and blocks forever. Only exactly 0 gives an immediate
        // ZX_ERR_TIMED_OUT, so map the unrepresentable past to 0. That makes
        // `wait_one(sig, INFINITE_PAST)` the non-blocking signal probe modern
        // code expects, which is what the virtio_vsock RX path needs.
        //
        // Deliberately narrower than Port::wait, which additionally clamps
        // positive-but-elapsed deadlines. That is safe for the reactor, its only
        // caller, but not here: Handle::wait is general purpose, and turning a
        // just-expired deadline into an immediate timeout makes any caller that
        // retries on TIMED_OUT spin instead of block.
        let deadline_nanos = deadline.into_nanos();
        let deadline_nanos = if deadline_nanos < 0 { 0 } else { deadline_nanos };
        let mut pending = Signals::empty().bits();
        let status = unsafe {
            sys::zx_object_wait_one(self.raw_handle(), signals.bits(), deadline_nanos, &mut pending)
        };
        ok(status).map(|()| Signals::from_bits_truncate(pending))
    }

    /// Modern spelling of `wait`; blocks until one of `signals` is asserted or
    /// `deadline` passes.
    pub fn wait_one(&self, signals: Signals, deadline: Time) -> Result<Signals, Status> {
        self.wait(signals, deadline)
    }

    pub fn wait_async(
        &self,
        port: &Port,
        key: u64,
        signals: Signals,
        options: WaitAsyncOpts,
    ) -> Result<(), Status> {
        let status = unsafe {
            sys::zx_object_wait_async(
                self.raw_handle(),
                port.raw_handle(),
                key,
                signals.bits(),
                options.bits(),
            )
        };
        ok(status)
    }
}

impl<'a, T: HandleBased> AsHandleRef for Unowned<'a, T> {
    fn as_handle_ref(&self) -> HandleRef<'_> {
        Unowned { inner: ManuallyDrop::new(Handle(self.raw_handle())), marker: PhantomData }
    }
}

pub trait AsHandleRef {
    fn as_handle_ref(&self) -> HandleRef<'_>;

    fn raw_handle(&self) -> sys::zx_handle_t {
        self.as_handle_ref().inner.0
    }

    fn signal_handle(&self, clear_mask: Signals, set_mask: Signals) -> Result<(), Status> {
        self.as_handle_ref().signal(clear_mask, set_mask)
    }

    fn wait_handle(&self, signals: Signals, deadline: Time) -> Result<Signals, Status> {
        self.as_handle_ref().wait(signals, deadline)
    }

    fn wait_async_handle(
        &self,
        port: &Port,
        key: u64,
        signals: Signals,
        options: WaitAsyncOpts,
    ) -> Result<(), Status> {
        self.as_handle_ref().wait_async(port, key, signals, options)
    }

    fn basic_info(&self) -> Result<HandleBasicInfo, Status> {
        let mut info = sys::zx_info_handle_basic_t::default();
        let mut actual = 0;
        let mut avail = 0;
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_info_handle_basic_t
            sys::zx_object_get_info(
                self.raw_handle(),
                sys::ZX_INFO_HANDLE_BASIC,
                &mut info as *mut sys::zx_info_handle_basic_t as *mut u8,
                mem::size_of::<sys::zx_info_handle_basic_t>(),
                &mut actual,
                &mut avail,
            )
        };
        ok(status).map(|()| HandleBasicInfo::from(info))
    }

    fn get_koid(&self) -> Result<Koid, Status> {
        self.basic_info().map(|info| info.koid)
    }
}

pub trait HandleBased: AsHandleRef + From<Handle> + Into<Handle> {
    fn duplicate_handle(&self, rights: Rights) -> Result<Self, Status> {
        self.as_handle_ref().duplicate(rights).map(|handle| Self::from(handle))
    }

    fn replace_handle(self, rights: Rights) -> Result<Self, Status> {
        <Self as Into<Handle>>::into(self).replace(rights).map(|handle| Self::from(handle))
    }

    fn into_handle(self) -> Handle {
        self.into()
    }

    fn into_raw(self) -> sys::zx_handle_t {
        let handle = self.into_handle();
        let raw = handle.0;
        mem::forget(handle);
        raw
    }

    fn from_handle(handle: Handle) -> Self {
        Self::from(handle)
    }

    fn into_handle_based<H: HandleBased>(self) -> H {
        H::from_handle(self.into_handle())
    }

    fn from_handle_based<H: HandleBased>(handle: H) -> Self {
        Self::from_handle(handle.into_handle())
    }

    fn is_invalid_handle(&self) -> bool {
        self.as_handle_ref().is_invalid()
    }
}

pub trait Peered: HandleBased {
    fn signal_peer(&self, clear_mask: Signals, set_mask: Signals) -> Result<(), Status> {
        let status = unsafe {
            sys::zx_object_signal_peer(self.raw_handle(), clear_mask.bits(), set_mask.bits())
        };
        ok(status)
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum HandleOp<'a> {
    Move(Handle),
    Duplicate(HandleRef<'a>),
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct HandleDisposition<'a> {
    pub handle_op: HandleOp<'a>,
    pub object_type: ObjectType,
    pub rights: Rights,
    pub result: Status,
}

impl HandleDisposition<'_> {
    fn invalid<'a>() -> HandleDisposition<'a> {
        HandleDisposition {
            handle_op: HandleOp::Move(Handle::invalid()),
            object_type: ObjectType::NONE,
            rights: Rights::NONE,
            result: Status::OK,
        }
    }

    unsafe fn into_raw<'a>(self) -> sys::zx_handle_disposition_t {
        match self.handle_op {
            HandleOp::Move(handle) => sys::zx_handle_disposition_t {
                operation: sys::ZX_HANDLE_OP_MOVE,
                handle: handle.into_raw(),
                type_: self.object_type.into_raw(),
                rights: self.rights.bits(),
                result: self.result.into_raw(),
            },
            HandleOp::Duplicate(handle_ref) => sys::zx_handle_disposition_t {
                operation: sys::ZX_HANDLE_OP_DUPLICATE,
                handle: handle_ref.raw_handle(),
                type_: self.object_type.into_raw(),
                rights: self.rights.bits(),
                result: self.result.into_raw(),
            },
        }
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(C)]
pub struct HandleInfo {
    pub handle: Handle,
    pub object_type: ObjectType,
    pub rights: Rights,
}

impl HandleInfo {
    pub const unsafe fn from_raw(raw: sys::zx_handle_info_t) -> HandleInfo {
        HandleInfo {
            handle: Handle::from_raw(raw.handle),
            object_type: ObjectType(raw.ty),
            rights: Rights::from_bits_truncate(raw.rights),
        }
    }
}

pub fn object_get_info_vmo(handle: HandleRef<'_>) -> Result<VmoInfo, Status> {
    let mut info = sys::zx_info_vmo_t::default();
    let mut actual = 0;
    let mut avail = 0;
    let status = unsafe {
        // zx-abi: passes fuchsia_zircon_sys::zx_info_vmo_t
        sys::zx_object_get_info(
            handle.raw_handle(),
            sys::ZX_INFO_VMO,
            &mut info as *mut sys::zx_info_vmo_t as *mut u8,
            mem::size_of::<sys::zx_info_vmo_t>(),
            &mut actual,
            &mut avail,
        )
    };
    ok(status).map(|()| VmoInfo::from(info))
}

pub fn object_get_vmo_content_size(handle: HandleRef<'_>) -> Result<u64, Status> {
    let mut content_size = 0u64;
    let status = unsafe {
        // zx-abi: passes bytes
        sys::zx_object_get_property(
            handle.raw_handle(),
            sys::ZX_PROP_VMO_CONTENT_SIZE,
            &mut content_size as *mut u64 as *mut u8,
            mem::size_of::<u64>(),
        )
    };
    ok(status).map(|()| content_size)
}

pub fn object_set_vmo_content_size(handle: HandleRef<'_>, content_size: &u64) -> Result<(), Status> {
    let status = unsafe {
        // zx-abi: passes bytes
        sys::zx_object_set_property(
            handle.raw_handle(),
            sys::ZX_PROP_VMO_CONTENT_SIZE,
            content_size as *const u64 as *const u8,
            mem::size_of::<u64>(),
        )
    };
    ok(status)
}

static VMO_CONTENT_SIZE_SHIM: Mutex<Vec<(sys::zx_koid_t, u64)>> = Mutex::new(Vec::new());

fn handle_koid(handle: HandleRef<'_>) -> Result<sys::zx_koid_t, Status> {
    let mut info = sys::zx_info_handle_basic_t::default();
    let mut actual = 0;
    let mut avail = 0;
    let status = unsafe {
        // zx-abi: passes fuchsia_zircon_sys::zx_info_handle_basic_t
        sys::zx_object_get_info(
            handle.raw_handle(),
            sys::ZX_INFO_HANDLE_BASIC,
            &mut info as *mut sys::zx_info_handle_basic_t as *mut u8,
            mem::size_of::<sys::zx_info_handle_basic_t>(),
            &mut actual,
            &mut avail,
        )
    };
    ok(status).map(|()| info.koid)
}

fn get_vmo_content_size_shim(handle: HandleRef<'_>) -> Result<Option<u64>, Status> {
    let koid = handle_koid(handle)?;
    let entries = VMO_CONTENT_SIZE_SHIM.lock().map_err(|_| Status::BAD_STATE)?;
    Ok(entries.iter().find(|entry| entry.0 == koid).map(|entry| entry.1))
}

fn set_vmo_content_size_shim(handle: HandleRef<'_>, content_size: u64) -> Result<(), Status> {
    let koid = handle_koid(handle)?;
    let mut entries = VMO_CONTENT_SIZE_SHIM.lock().map_err(|_| Status::BAD_STATE)?;
    if let Some(entry) = entries.iter_mut().find(|entry| entry.0 == koid) {
        entry.1 = content_size;
    } else {
        entries.push((koid, content_size));
    }
    Ok(())
}

#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct ObjectType(sys::zx_obj_type_t);

impl ObjectType {
    pub const NONE: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_NONE);
    pub const CHANNEL: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_CHANNEL);
    pub const EVENT: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_EVENT);
    pub const SOCKET: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_SOCKET);
    pub const VMO: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_VMO);
    pub const EVENTPAIR: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_EVENTPAIR);
    pub const LOG: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_LOG);
    pub const GUEST: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_GUEST);
    pub const JOB: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_JOB);
    pub const FIFO: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_FIFO);
    pub const PORT: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_PORT);
    pub const PAGER: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_PAGER);
    pub const STREAM: ObjectType = ObjectType(sys::ZX_OBJ_TYPE_STREAM);

    pub fn into_raw(self) -> sys::zx_obj_type_t {
        self.0
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct HandleBasicInfo {
    pub koid: Koid,
    pub rights: Rights,
    pub object_type: ObjectType,
    pub related_koid: Koid,
    pub reserved: u32,
}

impl From<sys::zx_info_handle_basic_t> for HandleBasicInfo {
    fn from(info: sys::zx_info_handle_basic_t) -> HandleBasicInfo {
        HandleBasicInfo {
            koid: Koid(info.koid),
            rights: Rights::from_bits_truncate(info.rights),
            object_type: ObjectType(info.type_),
            related_koid: Koid(info.related_koid),
            reserved: info.reserved,
        }
    }
}

zircon_flags! {
    pub struct Rights: sys::zx_rights_t {
        const NONE = sys::ZX_RIGHT_NONE;
        const DUPLICATE = sys::ZX_RIGHT_DUPLICATE;
        const TRANSFER = sys::ZX_RIGHT_TRANSFER;
        const READ = sys::ZX_RIGHT_READ;
        const WRITE = sys::ZX_RIGHT_WRITE;
        const EXECUTE = sys::ZX_RIGHT_EXECUTE;
        const MAP = sys::ZX_RIGHT_MAP;
        const GET_PROPERTY = sys::ZX_RIGHT_GET_PROPERTY;
        const SET_PROPERTY = sys::ZX_RIGHT_SET_PROPERTY;
        const ENUMERATE = sys::ZX_RIGHT_ENUMERATE;
        const DESTROY = sys::ZX_RIGHT_DESTROY;
        const SET_POLICY = sys::ZX_RIGHT_SET_POLICY;
        const GET_POLICY = sys::ZX_RIGHT_GET_POLICY;
        const SIGNAL = sys::ZX_RIGHT_SIGNAL;
        const SIGNAL_PEER = sys::ZX_RIGHT_SIGNAL_PEER;
        const WAIT = sys::ZX_RIGHT_WAIT;
        const INSPECT = sys::ZX_RIGHT_INSPECT;
        const MANAGE_JOB = sys::ZX_RIGHT_MANAGE_JOB;
        const MANAGE_PROCESS = sys::ZX_RIGHT_MANAGE_PROCESS;
        const MANAGE_THREAD = sys::ZX_RIGHT_MANAGE_THREAD;
        const APPLY_PROFILE = sys::ZX_RIGHT_APPLY_PROFILE;
        const SAME_RIGHTS = sys::ZX_RIGHT_SAME_RIGHTS;
        const CHANNEL_DEFAULT = sys::ZX_DEFAULT_CHANNEL_RIGHTS;
        const BASIC = sys::ZX_RIGHT_TRANSFER | sys::ZX_RIGHT_DUPLICATE |
            sys::ZX_RIGHT_WAIT | sys::ZX_RIGHT_INSPECT;
        const IO = sys::ZX_RIGHT_READ | sys::ZX_RIGHT_WRITE;
        const PROPERTY = sys::ZX_RIGHT_GET_PROPERTY | sys::ZX_RIGHT_SET_PROPERTY;
        const POLICY = sys::ZX_RIGHT_GET_POLICY | sys::ZX_RIGHT_SET_POLICY;
    }
}

zircon_flags! {
    pub struct Signals: sys::zx_signals_t {
        const NONE = sys::ZX_SIGNAL_NONE;
        const OBJECT_ALL = sys::ZX_OBJECT_SIGNAL_ALL;
        const USER_ALL = sys::ZX_USER_SIGNAL_ALL;
        const OBJECT_0 = sys::ZX_OBJECT_SIGNAL_0;
        const OBJECT_1 = sys::ZX_OBJECT_SIGNAL_1;
        const OBJECT_2 = sys::ZX_OBJECT_SIGNAL_2;
        const OBJECT_3 = sys::ZX_OBJECT_SIGNAL_3;
        const OBJECT_4 = sys::ZX_OBJECT_SIGNAL_4;
        const OBJECT_5 = sys::ZX_OBJECT_SIGNAL_5;
        const OBJECT_6 = sys::ZX_OBJECT_SIGNAL_6;
        const OBJECT_7 = sys::ZX_OBJECT_SIGNAL_7;
        const OBJECT_8 = sys::ZX_OBJECT_SIGNAL_8;
        const OBJECT_9 = sys::ZX_OBJECT_SIGNAL_9;
        const OBJECT_10 = sys::ZX_OBJECT_SIGNAL_10;
        const OBJECT_11 = sys::ZX_OBJECT_SIGNAL_11;
        const OBJECT_12 = sys::ZX_OBJECT_SIGNAL_12;
        const OBJECT_13 = sys::ZX_OBJECT_SIGNAL_13;
        const OBJECT_14 = sys::ZX_OBJECT_SIGNAL_14;
        const OBJECT_15 = sys::ZX_OBJECT_SIGNAL_15;
        const OBJECT_16 = sys::ZX_OBJECT_SIGNAL_16;
        const OBJECT_17 = sys::ZX_OBJECT_SIGNAL_17;
        const OBJECT_18 = sys::ZX_OBJECT_SIGNAL_18;
        const OBJECT_19 = sys::ZX_OBJECT_SIGNAL_19;
        const OBJECT_20 = sys::ZX_OBJECT_SIGNAL_20;
        const OBJECT_21 = sys::ZX_OBJECT_SIGNAL_21;
        const OBJECT_22 = sys::ZX_OBJECT_SIGNAL_22;
        const OBJECT_HANDLE_CLOSED = sys::ZX_OBJECT_HANDLE_CLOSED;
        const USER_0 = sys::ZX_USER_SIGNAL_0;
        const USER_1 = sys::ZX_USER_SIGNAL_1;
        const USER_2 = sys::ZX_USER_SIGNAL_2;
        const USER_3 = sys::ZX_USER_SIGNAL_3;
        const USER_4 = sys::ZX_USER_SIGNAL_4;
        const USER_5 = sys::ZX_USER_SIGNAL_5;
        const USER_6 = sys::ZX_USER_SIGNAL_6;
        const USER_7 = sys::ZX_USER_SIGNAL_7;
        // ZX_EVENT_SIGNALED is ZX_OBJECT_SIGNAL_3 (matching the kernel/C++ ABI),
        // used by fuchsia_async tests that wait on an Event.
        const EVENT_SIGNALED = sys::ZX_EVENT_SIGNALED;
        const OBJECT_READABLE = sys::ZX_OBJECT_READABLE;
        const OBJECT_WRITABLE = sys::ZX_OBJECT_WRITABLE;
        const OBJECT_PEER_CLOSED = sys::ZX_OBJECT_PEER_CLOSED;
        const HANDLE_CLOSED = sys::ZX_SIGNAL_HANDLE_CLOSED;
        const CHANNEL_READABLE = sys::ZX_CHANNEL_READABLE;
        const CHANNEL_WRITABLE = sys::ZX_CHANNEL_WRITABLE;
        const CHANNEL_PEER_CLOSED = sys::ZX_CHANNEL_PEER_CLOSED;
        const FIFO_READABLE = sys::ZX_FIFO_READABLE;
        const FIFO_WRITABLE = sys::ZX_FIFO_WRITABLE;
        const FIFO_PEER_CLOSED = sys::ZX_FIFO_PEER_CLOSED;
        const VMO_ZERO_CHILDREN = sys::ZX_VMO_ZERO_CHILDREN;
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Channel(Handle);
impl_handle_based!(Channel);
impl Peered for Channel {}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Fifo {
    handle: Handle,
    elem_size: usize,
}

impl AsHandleRef for Fifo {
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.handle.as_handle_ref()
    }
}

impl From<Handle> for Fifo {
    fn from(handle: Handle) -> Fifo {
        Fifo { handle, elem_size: 1 }
    }
}

impl From<Fifo> for Handle {
    fn from(fifo: Fifo) -> Handle {
        fifo.handle
    }
}

impl HandleBased for Fifo {}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Job(Handle);
impl_handle_based!(Job);

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Event(Handle);
impl_handle_based!(Event);

impl Event {
    pub fn create() -> Result<Event, Status> {
        let mut out = 0;
        let status = unsafe { sys::zx_event_create(0, &mut out) };
        ok(status).map(|()| Event(unsafe { Handle::from_raw(out) }))
    }
}

impl Fifo {
    pub fn create(elem_count: usize, elem_size: usize) -> Result<(Fifo, Fifo), Status> {
        let mut out0 = 0;
        let mut out1 = 0;
        let status = unsafe {
            sys::zx_fifo_create(
                elem_count as u32,
                elem_size as u32,
                0,
                &mut out0,
                &mut out1,
            )
        };
        ok(status)?;
        Ok((
            Fifo { handle: unsafe { Handle::from_raw(out0) }, elem_size },
            Fifo { handle: unsafe { Handle::from_raw(out1) }, elem_size },
        ))
    }

    pub fn from_handle_and_elem_size(handle: Handle, elem_size: usize) -> Fifo {
        Fifo { handle, elem_size }
    }

    // The syscall takes the transfer as a byte length and reports back an
    // element count, so both directions convert on the way out.  A slice
    // shorter than one element is a zero-element transfer, which the kernel
    // rejects with ZX_ERR_OUT_OF_RANGE.
    pub fn read_old(&self, bytes: &mut [u8]) -> Result<usize, Status> {
        let mut actual = 0;
        let status = unsafe {
            sys::zx_fifo_read_old(
                self.raw_handle(),
                bytes.as_mut_ptr(),
                bytes.len(),
                &mut actual,
            )
        };
        ok(status).map(|()| actual as usize * self.elem_size)
    }

    pub fn write_old(&self, bytes: &[u8]) -> Result<usize, Status> {
        let mut actual = 0;
        let status = unsafe {
            sys::zx_fifo_write_old(
                self.raw_handle(),
                bytes.as_ptr(),
                bytes.len(),
                &mut actual,
            )
        };
        ok(status).map(|()| actual as usize * self.elem_size)
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct DebugLog(Handle);
impl_handle_based!(DebugLog);

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct EventPair(Handle);
impl_handle_based!(EventPair);
impl Peered for EventPair {}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Socket(Handle);
impl_handle_based!(Socket);
impl Peered for Socket {}

impl Socket {
    /// Create a socket pair. Streaming sockets are used by the async socket
    /// wrapper; the 2018 tree does not exercise datagram sockets.
    pub fn create(opts: SocketOpts) -> Result<(Socket, Socket), Status> {
        let mut out0 = 0;
        let mut out1 = 0;
        let status = unsafe { sys::zx_socket_create(opts.0, &mut out0, &mut out1) };
        ok(status)?;
        Ok((
            Socket(unsafe { Handle::from_raw(out0) }),
            Socket(unsafe { Handle::from_raw(out1) }),
        ))
    }

    /// Create a stream socket pair. Creation with valid options cannot fail, so
    /// this mirrors the modern infallible signature the callers expect.
    pub fn create_stream() -> (Socket, Socket) {
        Socket::create(SocketOpts::STREAM).expect("stream socket creation cannot fail")
    }

    // Reads a socket buffer-accounting property. The 2018 kernel reports these
    // as `size_t` object properties rather than a ZX_INFO_SOCKET topic.
    fn get_buf_property(&self, property: u32) -> Result<usize, Status> {
        let mut value: usize = 0;
        let status = unsafe {
            // zx-abi: passes bytes
            sys::zx_object_get_property(
                self.raw_handle(),
                property,
                &mut value as *mut usize as *mut u8,
                mem::size_of::<usize>(),
            )
        };
        ok(status).map(|()| value)
    }

    /// Returns buffer accounting for the socket, gathered from the 2018 kernel's
    /// `ZX_PROP_SOCKET_*_BUF_*` object properties.
    pub fn info(&self) -> Result<SocketInfo, Status> {
        let rx_buf_size = self.get_buf_property(sys::ZX_PROP_SOCKET_RX_BUF_SIZE)?;
        Ok(SocketInfo {
            options: 0,
            rx_buf_max: self.get_buf_property(sys::ZX_PROP_SOCKET_RX_BUF_MAX)?,
            rx_buf_size,
            // The available bytes to read equal the current RX buffer size.
            rx_buf_available: rx_buf_size,
            tx_buf_max: self.get_buf_property(sys::ZX_PROP_SOCKET_TX_BUF_MAX)?,
            tx_buf_size: self.get_buf_property(sys::ZX_PROP_SOCKET_TX_BUF_SIZE)?,
        })
    }

    /// Returns the number of bytes buffered on the socket available for reading.
    pub fn outstanding_read_bytes(&self) -> Result<usize, Status> {
        self.get_buf_property(sys::ZX_PROP_SOCKET_RX_BUF_SIZE)
    }

    /// Half-closes the receive direction of the socket: shuts down reading on
    /// this endpoint, which makes the peer's writes fail with `BAD_STATE` while
    /// this endpoint can still write and drain buffered data. This matches the
    /// vsock device's SHUTDOWN_RECEIVE handling.
    pub fn half_close(&self) -> Result<(), Status> {
        // The 2018 kernel half-closes a socket direction via zx_socket_write
        // with a ZX_SOCKET_SHUTDOWN_* option and a null buffer; it has no
        // zx_socket_set_disposition syscall.
        let status = unsafe {
            sys::zx_socket_write(
                self.raw_handle(),
                sys::ZX_SOCKET_SHUTDOWN_READ,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
            )
        };
        ok(status)
    }

    /// Read bytes from the socket, returning the number of bytes read. Returns
    /// `Status::SHOULD_WAIT` when no data is available.
    pub fn read(&self, bytes: &mut [u8]) -> Result<usize, Status> {
        let mut actual = 0;
        let status = unsafe {
            sys::zx_socket_read(self.raw_handle(), 0, bytes.as_mut_ptr(), bytes.len(), &mut actual)
        };
        ok(status).map(|()| actual)
    }

    /// Write bytes to the socket, returning the number of bytes written.
    pub fn write(&self, bytes: &[u8]) -> Result<usize, Status> {
        let mut actual = 0;
        let status = unsafe {
            sys::zx_socket_write(self.raw_handle(), 0, bytes.as_ptr(), bytes.len(), &mut actual)
        };
        ok(status).map(|()| actual)
    }
}

impl Channel {
    pub fn create() -> Result<(Channel, Channel), Status> {
        let mut handle0 = 0;
        let mut handle1 = 0;
        let status = unsafe { sys::zx_channel_create(0, &mut handle0, &mut handle1) };
        ok(status).map(|()| {
            (
                Channel::from(unsafe { Handle::from_raw(handle0) }),
                Channel::from(unsafe { Handle::from_raw(handle1) }),
            )
        })
    }

    pub fn read_etc(&self, buf: &mut MessageBufEtc) -> Result<(), Status> {
        let (bytes, handles) = buf.split_mut();
        self.read_etc_split(bytes, handles)
    }

    /// Synchronously write a message and block until the matching reply is
    /// available, reading it into `buf`.
    ///
    /// The 2018 kernel has no `zx_channel_call_etc` (handle-with-rights) syscall,
    /// so this uses the plain `zx_channel_call`, which assigns a transaction id
    /// to the outgoing message and delivers only the reply with the matching id
    /// (leaving unrelated messages, such as events, queued). Outgoing handle
    /// rights metadata is dropped, and read handles are returned without rights.
    pub fn call_etc(
        &self,
        deadline: Time,
        bytes: &[u8],
        handle_dispositions: &mut [HandleDisposition<'_>],
        buf: &mut MessageBufEtc,
    ) -> Result<(), Status> {
        if bytes.len() > sys::ZX_CHANNEL_MAX_MSG_BYTES as usize
            || handle_dispositions.len() > sys::ZX_CHANNEL_MAX_MSG_HANDLES as usize
        {
            return Err(Status::OUT_OF_RANGE);
        }
        let mut wr_handles = Vec::with_capacity(handle_dispositions.len());
        for handle_disposition in handle_dispositions.iter_mut() {
            let handle_disposition =
                mem::replace(handle_disposition, HandleDisposition::invalid());
            let raw = unsafe { handle_disposition.into_raw() };
            if raw.operation != sys::ZX_HANDLE_OP_MOVE {
                return Err(Status::INVALID_ARGS);
            }
            wr_handles.push(raw.handle);
        }

        let (rd_bytes, rd_handle_infos) = buf.split_mut();
        let byte_capacity = rd_bytes.capacity().max(sys::ZX_CHANNEL_MAX_MSG_BYTES as usize);
        if rd_bytes.capacity() < byte_capacity {
            rd_bytes.reserve(byte_capacity - rd_bytes.len());
        }
        unsafe {
            rd_bytes.set_len(byte_capacity);
        }
        let mut rd_raw_handles =
            [0 as sys::zx_handle_t; sys::ZX_CHANNEL_MAX_MSG_HANDLES as usize];

        let args = sys::zx_channel_call_args_t {
            wr_bytes: bytes.as_ptr(),
            wr_handles: wr_handles.as_ptr(),
            rd_bytes: rd_bytes.as_mut_ptr(),
            rd_handles: rd_raw_handles.as_mut_ptr(),
            wr_num_bytes: bytes.len() as u32,
            wr_num_handles: wr_handles.len() as u32,
            rd_num_bytes: rd_bytes.len() as u32,
            rd_num_handles: rd_raw_handles.len() as u32,
        };
        let mut actual_bytes = 0;
        let mut actual_handles = 0;
        // The 2018 kernel returns ZX_ERR_CALL_FAILED when the second (read)
        // phase fails and reports the underlying error via read_status.
        let mut read_status = Status::OK.into_raw();
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_channel_call_args_t
            sys::zx_channel_call(
                self.raw_handle(),
                0,
                deadline.into_nanos(),
                &args,
                &mut actual_bytes,
                &mut actual_handles,
                &mut read_status,
            )
        };
        let status = if status == sys::ZX_ERR_CALL_FAILED { read_status } else { status };
        unsafe {
            rd_bytes.set_len(if status == Status::OK.into_raw() { actual_bytes as usize } else { 0 });
        }
        ok(status)?;
        rd_handle_infos.clear();
        for i in 0..actual_handles as usize {
            rd_handle_infos.push(HandleInfo {
                handle: unsafe { Handle::from_raw(rd_raw_handles[i]) },
                object_type: ObjectType::NONE,
                rights: Rights::empty(),
            });
        }
        Ok(())
    }

    pub fn read(&self, buf: &mut MessageBuf) -> Result<(), Status> {
        let (bytes, handles) = buf.split_mut();
        self.read_split(bytes, handles)
    }

    pub fn read_split(
        &self,
        bytes: &mut Vec<u8>,
        handles: &mut Vec<Handle>,
    ) -> Result<(), Status> {
        let mut buf = MessageBufEtc::new();
        self.read_etc(&mut buf)?;
        let (read_bytes, handle_infos) = buf.split();
        bytes.clear();
        bytes.extend_from_slice(&read_bytes);
        handles.clear();
        handles.extend(handle_infos.into_iter().map(|handle_info| handle_info.handle));
        Ok(())
    }

    pub fn read_etc_split(
        &self,
        bytes: &mut Vec<u8>,
        handle_infos: &mut Vec<HandleInfo>,
    ) -> Result<(), Status> {
        loop {
            let mut zx_handle_infos: [MaybeUninit<sys::zx_handle_info_t>;
                sys::ZX_CHANNEL_MAX_MSG_HANDLES as usize] =
                unsafe { MaybeUninit::uninit().assume_init() };
            let byte_capacity = bytes.capacity().max(64);
            if bytes.capacity() < byte_capacity {
                bytes.reserve(byte_capacity - bytes.capacity());
            }
            unsafe {
                bytes.set_len(byte_capacity);
            }
            let mut actual_bytes = 0;
            let mut actual_handles = 0;
            let status = unsafe {
                // zx-abi: passes fuchsia_zircon_sys::zx_handle_info_t
                sys::zx_channel_read_etc(
                    self.raw_handle(),
                    0,
                    bytes.as_mut_ptr(),
                    zx_handle_infos.as_mut_ptr() as *mut sys::zx_handle_info_t,
                    bytes.len() as u32,
                    zx_handle_infos.len() as u32,
                    &mut actual_bytes,
                    &mut actual_handles,
                )
            };
            if status == Status::BUFFER_TOO_SMALL.into_raw() {
                unsafe {
                    bytes.set_len(0);
                }
                bytes.reserve(actual_bytes as usize);
                handle_infos.reserve(actual_handles as usize);
                continue;
            }
            unsafe {
                bytes.set_len(actual_bytes as usize);
            }
            ok(status)?;
            handle_infos.clear();
            for i in 0..actual_handles as usize {
                handle_infos.push(unsafe { HandleInfo::from_raw(zx_handle_infos[i].assume_init()) });
            }
            return Ok(());
        }
    }

    pub fn write_etc(
        &self,
        bytes: &[u8],
        handle_dispositions: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        if bytes.len() > sys::ZX_CHANNEL_MAX_MSG_BYTES as usize ||
            handle_dispositions.len() > sys::ZX_CHANNEL_MAX_MSG_HANDLES as usize
        {
            return Err(Status::OUT_OF_RANGE);
        }
        let mut handles = Vec::with_capacity(handle_dispositions.len());
        for handle_disposition in handle_dispositions {
            let handle_disposition =
                mem::replace(handle_disposition, HandleDisposition::invalid());
            let raw = unsafe { handle_disposition.into_raw() };
            if raw.operation != sys::ZX_HANDLE_OP_MOVE {
                return Err(Status::INVALID_ARGS);
            }
            handles.push(raw.handle);
        }
        let status = unsafe {
            sys::zx_channel_write(
                self.raw_handle(),
                0,
                bytes.as_ptr(),
                bytes.len() as u32,
                handles.as_ptr(),
                handles.len() as u32,
            )
        };
        ok(status)
    }

    pub fn write(&self, bytes: &[u8], handles: &mut [Handle]) -> Result<(), Status> {
        let mut dispositions: Vec<HandleDisposition<'_>> = handles
            .iter_mut()
            .map(|handle| HandleDisposition {
                handle_op: HandleOp::Move(mem::replace(handle, Handle::invalid())),
                object_type: ObjectType::NONE,
                rights: Rights::SAME_RIGHTS,
                result: Status::OK,
            })
            .collect();
        self.write_etc(bytes, &mut dispositions)
    }
}

#[derive(Debug, Default)]
pub struct MessageBuf {
    bytes: Vec<u8>,
    handles: Vec<Handle>,
}

impl MessageBuf {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn new_with(bytes: Vec<u8>, handles: Vec<Handle>) -> Self {
        MessageBuf { bytes, handles }
    }

    pub fn split_mut(&mut self) -> (&mut Vec<u8>, &mut Vec<Handle>) {
        (&mut self.bytes, &mut self.handles)
    }

    pub fn split(self) -> (Vec<u8>, Vec<Handle>) {
        (self.bytes, self.handles)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn n_handles(&self) -> usize {
        self.handles.len()
    }

    pub fn take_handle(&mut self, index: usize) -> Option<Handle> {
        self.handles.get_mut(index).and_then(|handle| {
            if handle.is_invalid() {
                None
            } else {
                Some(mem::replace(handle, Handle::invalid()))
            }
        })
    }
}

#[derive(Debug, Default)]
pub struct MessageBufEtc {
    bytes: Vec<u8>,
    handle_infos: Vec<HandleInfo>,
}

impl MessageBufEtc {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn new_with(bytes: Vec<u8>, handle_infos: Vec<HandleInfo>) -> Self {
        MessageBufEtc { bytes, handle_infos }
    }

    /// Ensure that the byte buffer has capacity for at least `n` bytes, so a
    /// subsequent channel read can fill it without reallocating.
    pub fn ensure_capacity_bytes(&mut self, n: usize) {
        if self.bytes.capacity() < n {
            self.bytes.reserve(n - self.bytes.len());
        }
    }

    /// Ensure that the handle-info buffer has capacity for at least `n` entries.
    pub fn ensure_capacity_handle_infos(&mut self, n: usize) {
        if self.handle_infos.capacity() < n {
            self.handle_infos.reserve(n - self.handle_infos.len());
        }
    }

    pub fn split_mut(&mut self) -> (&mut Vec<u8>, &mut Vec<HandleInfo>) {
        (&mut self.bytes, &mut self.handle_infos)
    }

    pub fn split(self) -> (Vec<u8>, Vec<HandleInfo>) {
        (self.bytes, self.handle_infos)
    }

    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    pub fn n_handle_infos(&self) -> usize {
        self.handle_infos.len()
    }

    pub fn take_handle_info(&mut self, index: usize) -> Option<HandleInfo> {
        self.handle_infos.get_mut(index).and_then(|handle_info| {
            if handle_info.handle.is_invalid() {
                None
            } else {
                Some(mem::replace(
                    handle_info,
                    HandleInfo {
                        handle: Handle::invalid(),
                        object_type: ObjectType::NONE,
                        rights: Rights::NONE,
                    },
                ))
            }
        })
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
        self.handle_infos.clear();
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Stream(Handle);
impl_handle_based!(Stream);

// Thin handle wrappers for the remaining Zircon object types. The real (F6) FIDL
// runtime's handle.rs re-exports every zircon handle type via
// invoke_for_handle_types!; these are otherwise unused by the 2018 tree but must
// exist so that expansion (`pub use zx::$Type`) resolves. Each is a transparent
// Handle newtype with the standard HandleBased/AsHandleRef impls.
macro_rules! declare_handle_type {
    ($type_name:ident) => {
        #[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
        #[repr(transparent)]
        pub struct $type_name(Handle);
        impl_handle_based!($type_name);
    };
}

declare_handle_type!(Process);
declare_handle_type!(Thread);
declare_handle_type!(Vmar);
declare_handle_type!(Interrupt);
declare_handle_type!(Resource);
declare_handle_type!(Guest);
declare_handle_type!(Timer);
declare_handle_type!(Profile);
declare_handle_type!(Clock);

/// Upstream's `zx::Task`, with only the operations this tree uses.
pub trait Task: AsHandleRef {
    /// Kill the given task (job, process, or thread).
    ///
    /// Wraps the
    /// [zx_task_kill](https://fuchsia.dev/fuchsia-src/reference/syscalls/task_kill.md)
    /// syscall.
    fn kill(&self) -> Result<(), Status> {
        ok(unsafe { sys::zx_task_kill(self.raw_handle()) })
    }
}

impl Task for Job {}
impl Task for Process {}
impl Task for Thread {}

/// Buffer accounting returned by `Socket::info` (the `ZX_INFO_SOCKET` topic).
#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
pub struct SocketInfo {
    pub options: u32,
    pub rx_buf_max: usize,
    pub rx_buf_size: usize,
    pub rx_buf_available: usize,
    pub tx_buf_max: usize,
    pub tx_buf_size: usize,
}

/// Options for creating a `Socket`. Minimal placeholder for the real FIDL
/// runtime's `handle.rs` re-export; the 2018 tree does not create sockets with
/// non-default options.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct SocketOpts(u32);

impl SocketOpts {
    /// A streaming socket (the default).
    pub const STREAM: SocketOpts = SocketOpts(0);
    /// A datagram socket.
    pub const DATAGRAM: SocketOpts = SocketOpts(1);
}

impl Default for SocketOpts {
    fn default() -> Self {
        SocketOpts::STREAM
    }
}

zircon_flags! {
    pub struct StreamOptions: u32 {
        const MODE_READ = sys::ZX_STREAM_MODE_READ;
        const MODE_WRITE = sys::ZX_STREAM_MODE_WRITE;
    }
}

zircon_flags! {
    pub struct StreamReadOptions: u32 {
        const _RESERVED = 0;
    }
}

zircon_flags! {
    pub struct StreamWriteOptions: u32 {
        const APPEND = sys::ZX_STREAM_APPEND;
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum StreamSeekOrigin {
    Start,
    Current,
    End,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct StreamInfo {
    pub options: StreamOptions,
    pub seek: u64,
    pub content_size: u64,
}

impl From<sys::zx_info_stream_t> for StreamInfo {
    fn from(info: sys::zx_info_stream_t) -> StreamInfo {
        StreamInfo {
            options: StreamOptions::from_bits_truncate(info.options),
            seek: info.seek,
            content_size: info.content_size,
        }
    }
}

impl Stream {
    pub fn create(options: StreamOptions, vmo: &Vmo, offset: u64) -> Result<Stream, Status> {
        let mut handle = 0;
        let status =
            unsafe { sys::zx_stream_create(options.bits(), vmo.raw_handle(), offset, &mut handle) };
        ok(status).map(|()| Stream::from(unsafe { Handle::from_raw(handle) }))
    }

    pub fn readv(
        &self,
        options: StreamReadOptions,
        buffers: &[&mut [u8]],
    ) -> Result<usize, Status> {
        let iovec: Vec<_> = buffers
            .iter()
            .map(|buffer| sys::zx_iovec_t { buffer: buffer.as_ptr(), capacity: buffer.len() })
            .collect();
        let mut actual = 0;
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_iovec_t
            sys::zx_stream_readv(
                self.raw_handle(),
                options.bits(),
                iovec.as_ptr(),
                iovec.len(),
                &mut actual,
            )
        };
        ok(status).map(|()| actual)
    }

    pub fn readv_at(
        &self,
        options: StreamReadOptions,
        offset: u64,
        buffers: &[&mut [u8]],
    ) -> Result<usize, Status> {
        let iovec: Vec<_> = buffers
            .iter()
            .map(|buffer| sys::zx_iovec_t { buffer: buffer.as_ptr(), capacity: buffer.len() })
            .collect();
        let mut actual = 0;
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_iovec_t
            sys::zx_stream_readv_at(
                self.raw_handle(),
                options.bits(),
                offset,
                iovec.as_ptr(),
                iovec.len(),
                &mut actual,
            )
        };
        ok(status).map(|()| actual)
    }

    pub fn writev(&self, options: StreamWriteOptions, buffers: &[&[u8]]) -> Result<usize, Status> {
        let iovec: Vec<_> = buffers
            .iter()
            .map(|buffer| sys::zx_iovec_t { buffer: buffer.as_ptr(), capacity: buffer.len() })
            .collect();
        let mut actual = 0;
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_iovec_t
            sys::zx_stream_writev(
                self.raw_handle(),
                options.bits(),
                iovec.as_ptr(),
                iovec.len(),
                &mut actual,
            )
        };
        ok(status).map(|()| actual)
    }

    pub fn writev_at(
        &self,
        options: StreamWriteOptions,
        offset: u64,
        buffers: &[&[u8]],
    ) -> Result<usize, Status> {
        let iovec: Vec<_> = buffers
            .iter()
            .map(|buffer| sys::zx_iovec_t { buffer: buffer.as_ptr(), capacity: buffer.len() })
            .collect();
        let mut actual = 0;
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_iovec_t
            sys::zx_stream_writev_at(
                self.raw_handle(),
                options.bits(),
                offset,
                iovec.as_ptr(),
                iovec.len(),
                &mut actual,
            )
        };
        ok(status).map(|()| actual)
    }

    pub fn seek(&self, whence: StreamSeekOrigin, offset: i64) -> Result<u64, Status> {
        let raw_whence = match whence {
            StreamSeekOrigin::Start => sys::ZX_STREAM_SEEK_ORIGIN_START,
            StreamSeekOrigin::Current => sys::ZX_STREAM_SEEK_ORIGIN_CURRENT,
            StreamSeekOrigin::End => sys::ZX_STREAM_SEEK_ORIGIN_END,
        };
        let mut seek = 0;
        let status = unsafe { sys::zx_stream_seek(self.raw_handle(), raw_whence, offset, &mut seek) };
        ok(status).map(|()| seek)
    }

    pub fn info(&self) -> Result<StreamInfo, Status> {
        let mut info = sys::zx_info_stream_t::default();
        let mut actual = 0;
        let mut avail = 0;
        let status = unsafe {
            // zx-abi: passes fuchsia_zircon_sys::zx_info_stream_t
            sys::zx_object_get_info(
                self.raw_handle(),
                sys::ZX_INFO_STREAM,
                &mut info as *mut sys::zx_info_stream_t as *mut u8,
                mem::size_of::<sys::zx_info_stream_t>(),
                &mut actual,
                &mut avail,
            )
        };
        ok(status).map(|()| StreamInfo::from(info))
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Vmo(Handle);
impl_handle_based!(Vmo);

#[repr(C)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct VmoInfo {
    pub koid: Koid,
    pub size_bytes: u64,
    pub parent_koid: Koid,
    pub num_children: usize,
    pub num_mappings: usize,
    pub share_count: usize,
    pub flags: VmoInfoFlags,
    pub committed_bytes: u64,
    pub handle_rights: Rights,
}

impl Default for VmoInfo {
    fn default() -> VmoInfo {
        Self::from(sys::zx_info_vmo_t::default())
    }
}

impl From<sys::zx_info_vmo_t> for VmoInfo {
    fn from(info: sys::zx_info_vmo_t) -> VmoInfo {
        VmoInfo {
            koid: Koid::from_raw(info.koid),
            size_bytes: info.size_bytes,
            parent_koid: Koid::from_raw(info.parent_koid),
            num_children: info.num_children,
            num_mappings: info.num_mappings,
            share_count: info.share_count,
            flags: VmoInfoFlags::from_bits_truncate(info.flags),
            committed_bytes: info.committed_bytes,
            handle_rights: Rights::from_bits_truncate(info.handle_rights),
        }
    }
}

impl Vmo {
    pub fn create(size: u64) -> Result<Vmo, Status> {
        Vmo::create_with_opts(VmoOptions::from_bits_truncate(0), size)
    }

    pub fn create_with_opts(opts: VmoOptions, size: u64) -> Result<Vmo, Status> {
        let mut handle = 0;
        let mut raw_options = opts.bits();
        raw_options &= !sys::ZX_VMO_RESIZABLE;
        let status = unsafe { sys::zx_vmo_create(size, raw_options, &mut handle) };
        ok(status)?;
        let vmo = unsafe { Vmo::from(Handle::from_raw(handle)) };
        vmo.set_content_size(&size)?;
        Ok(vmo)
    }

    pub fn read(&self, data: &mut [u8], offset: u64) -> Result<(), Status> {
        unsafe {
            let status = sys::zx_vmo_read(self.raw_handle(), data.as_mut_ptr(), offset, data.len());
            ok(status)
        }
    }

    pub fn write(&self, data: &[u8], offset: u64) -> Result<(), Status> {
        unsafe {
            let status = sys::zx_vmo_write(self.raw_handle(), data.as_ptr(), offset, data.len());
            ok(status)
        }
    }

    pub fn get_size(&self) -> Result<u64, Status> {
        let mut size = 0;
        let status = unsafe { sys::zx_vmo_get_size(self.raw_handle(), &mut size) };
        ok(status).map(|()| size)
    }

    pub fn set_size(&self, size: u64) -> Result<(), Status> {
        let status = unsafe { sys::zx_vmo_set_size(self.raw_handle(), size) };
        ok(status)?;
        set_vmo_content_size_shim(self.as_handle_ref(), size)
    }

    pub fn op_range(&self, op: VmoOp, offset: u64, size: u64) -> Result<(), Status> {
        if op == VmoOp::ZERO {
            let zeroes = [0u8; 4096];
            let mut written = 0;
            while written < size {
                let len = std::cmp::min((size - written) as usize, zeroes.len());
                self.write(&zeroes[..len], offset + written)?;
                written += len as u64;
            }
            return Ok(());
        }

        let status = unsafe {
            sys::zx_vmo_op_range(self.raw_handle(), op.into_raw(), offset, size, ptr::null_mut(), 0)
        };
        ok(status)
    }

    pub fn info(&self) -> Result<VmoInfo, Status> {
        object_get_info_vmo(self.as_handle_ref())
    }

    pub fn create_child(
        &self,
        opts: VmoChildOptions,
        offset: u64,
        size: u64,
    ) -> Result<Vmo, Status> {
        let mut out = 0;
        let mut raw_options = opts.bits();
        if raw_options & sys::ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE != 0 {
            raw_options &= !sys::ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE;
            raw_options |= sys::ZX_VMO_CHILD_SNAPSHOT;
        }
        raw_options &=
            !(sys::ZX_VMO_CHILD_RESIZABLE | sys::ZX_VMO_CHILD_SLICE | sys::ZX_VMO_CHILD_NO_WRITE);
        // Fuchsia 2018 COW clones observe later parent writes, so materialize snapshot children as
        // independent VMOs for modern snapshot semantics.
        // Materialize COW child VMOs for snapshot semantics.
        if raw_options & sys::ZX_VMO_CHILD_SNAPSHOT != 0 {
            return self.create_snapshot_child_copy(offset, size);
        }
        let status = unsafe { sys::zx_vmo_clone(self.raw_handle(), raw_options, offset, size, &mut out) };
        ok(status)?;
        let vmo = unsafe { Vmo::from(Handle::from_raw(out)) };
        vmo.set_content_size(&size)?;
        Ok(vmo)
    }

    fn create_snapshot_child_copy(&self, offset: u64, size: u64) -> Result<Vmo, Status> {
        let vmo = Vmo::create(size)?;
        let mut copied = 0;
        let mut buf = [0u8; 4096];
        while copied < size {
            let remaining = size - copied;
            let len = if remaining > buf.len() as u64 {
                buf.len()
            } else {
                remaining as usize
            };
            self.read(&mut buf[..len], offset + copied)?;
            vmo.write(&buf[..len], copied)?;
            copied += len as u64;
        }
        vmo.set_content_size(&size)?;
        Ok(vmo)
    }

    pub fn get_content_size(&self) -> Result<u64, Status> {
        object_get_vmo_content_size(self.as_handle_ref()).or_else(|status| {
            if status == Status::INVALID_ARGS || status == Status::WRONG_TYPE {
                match get_vmo_content_size_shim(self.as_handle_ref())? {
                    Some(content_size) => Ok(content_size),
                    None => self.get_size(),
                }
            } else {
                Err(status)
            }
        })
    }

    pub fn set_content_size(&self, content_size: &u64) -> Result<(), Status> {
        object_set_vmo_content_size(self.as_handle_ref(), content_size).or_else(|status| {
            if status == Status::INVALID_ARGS || status == Status::WRONG_TYPE {
                set_vmo_content_size_shim(self.as_handle_ref(), *content_size)
            } else {
                Err(status)
            }
        })
    }
}

zircon_flags! {
    pub struct VmoOptions: u32 {
        const RESIZABLE = sys::ZX_VMO_RESIZABLE;
    }
}

zircon_flags! {
    // This kernel's zx_info_vmo_t never reports a resizable VMO: bit 1 of
    // its flags is unassigned, so the flag is left out rather than always
    // reading false.
    pub struct VmoInfoFlags: u32 {
        const IS_COW_CLONE = sys::ZX_INFO_VMO_IS_COW_CLONE;
        const PAGER_BACKED = sys::ZX_INFO_VMO_PAGER_BACKED;
    }
}

zircon_flags! {
    pub struct VmoChildOptions: u32 {
        const SNAPSHOT = sys::ZX_VMO_CHILD_SNAPSHOT;
        const SNAPSHOT_AT_LEAST_ON_WRITE = sys::ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE;
        const RESIZABLE = sys::ZX_VMO_CHILD_RESIZABLE;
        const SLICE = sys::ZX_VMO_CHILD_SLICE;
        const NO_WRITE = sys::ZX_VMO_CHILD_NO_WRITE;
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct VmoOp(u32);

impl VmoOp {
    pub fn from_raw(raw: u32) -> VmoOp {
        VmoOp(raw)
    }

    pub fn into_raw(self) -> u32 {
        self.0
    }

    pub const COMMIT: VmoOp = VmoOp(sys::ZX_VMO_OP_COMMIT);
    pub const DECOMMIT: VmoOp = VmoOp(sys::ZX_VMO_OP_DECOMMIT);
    pub const LOCK: VmoOp = VmoOp(sys::ZX_VMO_OP_LOCK);
    pub const UNLOCK: VmoOp = VmoOp(sys::ZX_VMO_OP_UNLOCK);
    pub const CACHE_SYNC: VmoOp = VmoOp(sys::ZX_VMO_OP_CACHE_SYNC);
    pub const CACHE_INVALIDATE: VmoOp = VmoOp(sys::ZX_VMO_OP_CACHE_INVALIDATE);
    pub const CACHE_CLEAN: VmoOp = VmoOp(sys::ZX_VMO_OP_CACHE_CLEAN);
    pub const CACHE_CLEAN_INVALIDATE: VmoOp = VmoOp(sys::ZX_VMO_OP_CACHE_CLEAN_INVALIDATE);
    pub const ZERO: VmoOp = VmoOp(sys::ZX_VMO_OP_ZERO);
    pub const TRY_LOCK: VmoOp = VmoOp(sys::ZX_VMO_OP_DONT_NEED);
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Pager(Handle);
impl_handle_based!(Pager);

zircon_flags! {
    pub struct PagerOptions: u32 {
        const _RESERVED = 0;
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Port(Handle);
impl_handle_based!(Port);

#[derive(PartialEq, Eq, Debug)]
pub struct Packet(sys::zx_port_packet_t);

#[derive(Debug, Copy, Clone)]
pub enum PacketContents {
    User(UserPacket),
    SignalOne(SignalPacket),
    Pager(PagerPacket),
    // Guest bell trap packet; superseded by the real fuchsia_zircon.
    GuestBell(GuestBellPacket),
    #[doc(hidden)]
    __Nonexhaustive,
}

#[derive(Debug, Copy, Clone)]
pub struct UserPacket(sys::zx_packet_user_t);

#[derive(Debug, Copy, Clone)]
pub struct SignalPacket(sys::zx_packet_signal_t);

#[derive(Debug, Copy, Clone)]
pub struct PagerPacket(sys::zx_packet_page_request_t);

// Guest bell packet accessor; superseded by the real fuchsia_zircon.
#[derive(Debug, Copy, Clone)]
pub struct GuestBellPacket(sys::zx_packet_guest_bell_t);

impl GuestBellPacket {
    /// The guest physical address that triggered the bell trap.
    pub fn addr(&self) -> GPAddr {
        GPAddr(self.0.addr as usize)
    }
}

impl Packet {
    pub fn from_user_packet(key: u64, status: i32, user: UserPacket) -> Packet {
        Packet(sys::zx_port_packet_t {
            key,
            packet_type: sys::zx_packet_type_t::ZX_PKT_TYPE_USER,
            status,
            union: user.0,
        })
    }

    pub fn key(&self) -> u64 {
        self.0.key
    }

    pub fn status(&self) -> i32 {
        self.0.status
    }

    pub fn contents(&self) -> PacketContents {
        match self.0.packet_type {
            sys::zx_packet_type_t::ZX_PKT_TYPE_USER => {
                PacketContents::User(UserPacket(self.0.union))
            }
            sys::zx_packet_type_t::ZX_PKT_TYPE_SIGNAL_ONE => {
                PacketContents::SignalOne(SignalPacket(unsafe {
                    mem::transmute_copy(&self.0.union)
                }))
            }
            sys::zx_packet_type_t::ZX_PKT_TYPE_PAGE_REQUEST => {
                PacketContents::Pager(PagerPacket(unsafe { mem::transmute_copy(&self.0.union) }))
            }
            // Guest bell trap; superseded by the real fuchsia_zircon.
            sys::zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL => {
                PacketContents::GuestBell(GuestBellPacket(unsafe {
                    mem::transmute_copy(&self.0.union)
                }))
            }
            _ => panic!("unexpected packet type"),
        }
    }
}

impl UserPacket {
    pub fn from_u8_array(val: [u8; 32]) -> UserPacket {
        UserPacket(val)
    }

    pub fn as_u8_array(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn as_mut_u8_array(&mut self) -> &mut [u8; 32] {
        &mut self.0
    }
}

impl SignalPacket {
    pub fn trigger(&self) -> Signals {
        Signals::from_bits_truncate(self.0.trigger)
    }

    pub fn observed(&self) -> Signals {
        Signals::from_bits_truncate(self.0.observed)
    }

    pub fn count(&self) -> u64 {
        self.0.count
    }

    pub fn raw_packet(&self) -> &sys::zx_packet_signal_t {
        &self.0
    }
}

impl PagerPacket {
    pub fn command(&self) -> sys::zx_page_request_command_t {
        self.0.command
    }

    pub fn range(&self) -> ops::Range<u64> {
        self.0.offset..self.0.offset + self.0.length
    }
}

impl Port {
    pub fn create() -> Result<Port, Status> {
        unsafe {
            let mut handle = 0;
            let status = sys::zx_port_create(0, &mut handle);
            ok(status)?;
            Ok(Handle::from_raw(handle).into())
        }
    }

    pub fn queue(&self, packet: &Packet) -> Result<(), Status> {
        let raw: &sys::zx_port_packet_t = &packet.0;
        // zx-abi: passes fuchsia_zircon_sys::zx_port_packet_t
        let status = unsafe { sys::zx_port_queue(self.raw_handle(), raw, 0) };
        ok(status)
    }

    pub fn wait(&self, deadline: Time) -> Result<Packet, Status> {
        // The 2018 kernel's wait_queue_block (zircon/kernel/kernel/wait.cpp)
        // only treats a deadline of exactly 0 as an immediate ZX_ERR_TIMED_OUT;
        // any other value schedules a timer for that absolute instant, and a
        // past instant never fires, so the wait blocks forever. A past instant
        // includes both ZX_TIME_INFINITE_PAST (run_until_stalled's non-blocking
        // poll) and a positive but already-elapsed monotonic time: the reactor
        // passes the next timer's absolute deadline, which may have expired
        // while tasks were polled, and relies on TIMED_OUT to pop it. Clamp any
        // deadline at or before the current monotonic time to 0 so the kernel
        // returns ZX_ERR_TIMED_OUT immediately.
        let deadline_nanos = deadline.into_nanos();
        let now_nanos = Time::get_monotonic().into_nanos();
        let deadline_nanos = if deadline_nanos <= now_nanos { 0 } else { deadline_nanos };
        let mut packet: sys::zx_port_packet_t = Default::default();
        let handle = self.raw_handle();
        // zx-abi: passes fuchsia_zircon_sys::zx_port_packet_t
        let status = unsafe { sys::zx_port_wait(handle, deadline_nanos, &mut packet, 0) };
        ok(status)?;
        Ok(Packet(packet))
    }
}

zircon_flags! {
    pub struct WaitAsyncOpts: u32 {
        const ONCE = sys::ZX_WAIT_ASYNC_ONCE;
        const REPEATING = sys::ZX_WAIT_ASYNC_REPEATING;
    }
}

// GPAddr, Vmar map/unmap, and Guest bell trap for machina-virtio-device, ported
// from F6 src/lib/zircon/rust/src/{guest,vmar}.rs. Superseded by the real
// fuchsia_zircon.

/// Wrapper type for guest physical addresses.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct GPAddr(pub usize);

zircon_flags! {
    pub struct VmarFlags: u32 {
        const PERM_READ = sys::ZX_VM_PERM_READ;
        const PERM_WRITE = sys::ZX_VM_PERM_WRITE;
    }
}

impl Vmar {
    pub fn map(
        &self,
        vmar_offset: usize,
        vmo: &Vmo,
        vmo_offset: u64,
        len: usize,
        flags: VmarFlags,
    ) -> Result<usize, Status> {
        let mut mapped = 0;
        let status = unsafe {
            sys::zx_vmar_map(
                self.raw_handle(),
                flags.bits(),
                vmar_offset,
                vmo.raw_handle(),
                vmo_offset,
                len,
                &mut mapped,
            )
        };
        ok(status).map(|_| mapped)
    }

    pub unsafe fn unmap(&self, addr: usize, len: usize) -> Result<(), Status> {
        ok(sys::zx_vmar_unmap(self.raw_handle(), addr, len))
    }
}

impl Guest {
    /// Set a bell trap for the given guest physical address range, delivered on
    /// the specified `Port`.
    pub fn set_trap_bell(
        &self,
        addr: GPAddr,
        size: usize,
        port: &Port,
        key: u64,
    ) -> Result<(), Status> {
        ok(unsafe {
            sys::zx_guest_set_trap(
                self.raw_handle(),
                sys::ZX_GUEST_TRAP_BELL,
                addr.0,
                size,
                port.raw_handle(),
                key,
            )
        })
    }
}

pub enum PagerOp {
    Fail(Status),
}

impl Pager {
    pub fn create(options: PagerOptions) -> Result<Pager, Status> {
        let mut out = 0;
        let status = unsafe { sys::zx_pager_create(options.bits(), &mut out) };
        ok(status)?;
        Ok(Pager::from(unsafe { Handle::from_raw(out) }))
    }

    pub fn create_vmo(
        &self,
        options: VmoOptions,
        port: &Port,
        key: u64,
        size: u64,
    ) -> Result<Vmo, Status> {
        let mut out = 0;
        // The 2018 kernel now honors ZX_VMO_RESIZABLE for pager-backed VMOs, so pass the
        // options through unchanged; callers (e.g. Fxfs) rely on RESIZABLE to grow and
        // shrink file-backing VMOs.
        let status = unsafe {
            sys::zx_pager_create_vmo(
                self.raw_handle(),
                options.bits(),
                port.raw_handle(),
                key,
                size,
                &mut out,
            )
        };
        ok(status)?;
        let vmo = Vmo::from(unsafe { Handle::from_raw(out) });
        vmo.set_content_size(&size)?;
        Ok(vmo)
    }

    pub fn detach_vmo(&self, vmo: &Vmo) -> Result<(), Status> {
        let status = unsafe { sys::zx_pager_detach_vmo(self.raw_handle(), vmo.raw_handle()) };
        ok(status)
    }

    pub fn supply_pages(
        &self,
        vmo: &Vmo,
        range: ops::Range<u64>,
        aux_vmo: &Vmo,
        aux_offset: u64,
    ) -> Result<(), Status> {
        let status = unsafe {
            sys::zx_pager_supply_pages(
                self.raw_handle(),
                vmo.raw_handle(),
                range.start,
                range.end - range.start,
                aux_vmo.raw_handle(),
                aux_offset,
            )
        };
        ok(status)
    }

    pub fn op_range(
        &self,
        op: PagerOp,
        pager_vmo: &Vmo,
        range: ops::Range<u64>,
    ) -> Result<(), Status> {
        let (op, data) = match op {
            PagerOp::Fail(status) => (sys::ZX_PAGER_OP_FAIL, status.into_raw() as u64),
        };
        let status = unsafe {
            sys::zx_pager_op_range(
                self.raw_handle(),
                op,
                pager_vmo.raw_handle(),
                range.start,
                range.end - range.start,
                data,
            )
        };
        ok(status)
    }
}

#[derive(Debug, Default, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Duration(sys::zx_duration_t);

#[derive(Debug, Default, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Time(sys::zx_time_t);

// The 2018 kernel exposes a single monotonic clock, so the modern
// MonotonicInstant/MonotonicDuration types are aliases of Time/Duration. These
// let ported code keep upstream's monotonic type names.
pub type MonotonicInstant = Time;
pub type MonotonicDuration = Duration;

impl From<stdtime::Duration> for Duration {
    fn from(dur: stdtime::Duration) -> Self {
        Duration::from_seconds(dur.as_secs() as i64)
            + Duration::from_nanos(dur.subsec_nanos() as i64)
    }
}

impl ops::Add<Duration> for Time {
    type Output = Time;

    fn add(self, dur: Duration) -> Time {
        Time::from_nanos(dur.into_nanos() + self.into_nanos())
    }
}

impl ops::Add<Time> for Duration {
    type Output = Time;

    fn add(self, time: Time) -> Time {
        Time::from_nanos(self.into_nanos() + time.into_nanos())
    }
}

impl ops::Add for Duration {
    type Output = Duration;

    fn add(self, dur: Duration) -> Duration {
        Duration::from_nanos(self.into_nanos() + dur.into_nanos())
    }
}

impl ops::Sub for Duration {
    type Output = Duration;

    fn sub(self, dur: Duration) -> Duration {
        Duration::from_nanos(self.into_nanos() - dur.into_nanos())
    }
}

impl ops::Sub<Duration> for Time {
    type Output = Time;

    fn sub(self, dur: Duration) -> Time {
        Time::from_nanos(self.into_nanos() - dur.into_nanos())
    }
}

impl ops::Sub<Time> for Time {
    type Output = Duration;

    fn sub(self, other: Time) -> Duration {
        Duration::from_nanos(self.into_nanos() - other.into_nanos())
    }
}

impl ops::AddAssign for Duration {
    fn add_assign(&mut self, dur: Duration) {
        self.0 += dur.into_nanos()
    }
}

impl ops::SubAssign for Duration {
    fn sub_assign(&mut self, dur: Duration) {
        self.0 -= dur.into_nanos()
    }
}

impl ops::AddAssign<Duration> for Time {
    fn add_assign(&mut self, dur: Duration) {
        self.0 += dur.into_nanos()
    }
}

impl ops::SubAssign<Duration> for Time {
    fn sub_assign(&mut self, dur: Duration) {
        self.0 -= dur.into_nanos()
    }
}

impl<T> ops::Mul<T> for Duration
where
    T: Into<i64>,
{
    type Output = Self;

    fn mul(self, mul: T) -> Self {
        Duration::from_nanos(self.0 * mul.into())
    }
}

impl<T> ops::Div<T> for Duration
where
    T: Into<i64>,
{
    type Output = Self;

    fn div(self, div: T) -> Self {
        Duration::from_nanos(self.0 / div.into())
    }
}

impl ops::Neg for Duration {
    type Output = Self;

    fn neg(self) -> Self::Output {
        Self(-self.0)
    }
}

impl Duration {
    pub fn sleep(self) {
        Time::after(self).sleep()
    }

    pub const fn into_nanos(self) -> i64 {
        self.0
    }

    pub const fn into_micros(self) -> i64 {
        self.0 / 1_000
    }

    pub const fn into_millis(self) -> i64 {
        self.into_micros() / 1_000
    }

    pub const fn into_seconds(self) -> i64 {
        self.into_millis() / 1_000
    }

    pub const fn into_minutes(self) -> i64 {
        self.into_seconds() / 60
    }

    pub const fn into_hours(self) -> i64 {
        self.into_minutes() / 60
    }

    pub const fn from_nanos(nanos: i64) -> Self {
        Duration(nanos)
    }

    pub const fn from_micros(micros: i64) -> Self {
        Duration(micros * 1_000)
    }

    pub const fn from_millis(millis: i64) -> Self {
        Duration::from_micros(millis * 1_000)
    }

    pub const fn from_seconds(secs: i64) -> Self {
        Duration::from_millis(secs * 1_000)
    }

    pub const fn from_minutes(min: i64) -> Self {
        Duration::from_seconds(min * 60)
    }

    pub const fn from_hours(hours: i64) -> Self {
        Duration::from_minutes(hours * 60)
    }
}

pub trait DurationNum: Sized {
    fn nanos(self) -> Duration;
    fn micros(self) -> Duration;
    fn millis(self) -> Duration;
    fn seconds(self) -> Duration;
    fn minutes(self) -> Duration;
    fn hours(self) -> Duration;

    fn micro(self) -> Duration {
        self.micros()
    }

    fn milli(self) -> Duration {
        self.millis()
    }

    fn second(self) -> Duration {
        self.seconds()
    }

    fn minute(self) -> Duration {
        self.minutes()
    }

    fn hour(self) -> Duration {
        self.hours()
    }
}

impl DurationNum for i64 {
    fn nanos(self) -> Duration {
        Duration::from_nanos(self)
    }

    fn micros(self) -> Duration {
        Duration::from_micros(self)
    }

    fn millis(self) -> Duration {
        Duration::from_millis(self)
    }

    fn seconds(self) -> Duration {
        Duration::from_seconds(self)
    }

    fn minutes(self) -> Duration {
        Duration::from_minutes(self)
    }

    fn hours(self) -> Duration {
        Duration::from_hours(self)
    }
}

/// Returns the current value of the kernel's high-precision ticks counter.
/// Used by the ported `fuchsia_async` executor instrumentation to measure
/// awake/asleep intervals.
pub fn ticks_get() -> i64 {
    unsafe { sys::zx_ticks_get() }
}

impl Time {
    pub const INFINITE: Time = Time(sys::ZX_TIME_INFINITE);
    pub const INFINITE_PAST: Time = Time(sys::ZX_TIME_INFINITE_PAST);
    pub const ZERO: Time = Time(0);

    pub fn get_monotonic() -> Time {
        // Return the current monotonic time in nanoseconds, consistent with
        // `Time::after` (which uses zx_deadline_after) and the absolute deadlines
        // passed to `Port::wait`. `zx_ticks_get` returns a higher-frequency tick
        // counter in different units, so it must not be used for absolute times;
        // `zx_deadline_after(0)` yields "now" on the monotonic clock in ns.
        unsafe { Time(sys::zx_deadline_after(0)) }
    }

    pub fn after(duration: Duration) -> Time {
        unsafe { Time(sys::zx_deadline_after(duration.0)) }
    }

    pub fn sleep(self) {
        unsafe {
            sys::zx_nanosleep(self.0);
        }
    }

    pub const fn into_nanos(self) -> i64 {
        self.0
    }

    pub const fn from_nanos(nanos: i64) -> Self {
        Time(nanos)
    }

    pub fn saturating_add(self, rhs: Duration) -> Self {
        Time::from_nanos(rhs.into_nanos().saturating_add(self.into_nanos()))
    }
}

pub fn system_get_page_size() -> u32 {
    // Uses the fixed 2018 Zircon page size without a newer syscall.
    sys::ZX_PAGE_SIZE
}

/// Get the amount of physical memory on the system, in bytes.
///
/// Wraps the
/// [zx_system_get_physmem](https://fuchsia.dev/fuchsia-src/reference/syscalls/system_get_physmem)
/// syscall.
pub fn system_get_physmem() -> u64 {
    unsafe { sys::zx_system_get_physmem() }
}

/// Get number of logical processors on the system.
///
/// Wraps the
/// [zx_system_get_num_cpus](https://fuchsia.dev/fuchsia-src/reference/syscalls/system_get_num_cpus)
/// syscall.
pub fn system_get_num_cpus() -> u32 {
    unsafe { sys::zx_system_get_num_cpus() }
}

pub mod prelude {
    pub use crate::DurationNum;
}

pub fn ok(raw: sys::zx_status_t) -> Result<(), Status> {
    Status::ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sys::zx_page_request_command_t::ZX_PAGER_VMO_READ;

    #[test]
    fn pager_packet_decoding_uses_local_abi() {
        let page_request = sys::zx_packet_page_request_t {
            command: ZX_PAGER_VMO_READ,
            flags: 0,
            reserved0: 0,
            offset: 4096,
            length: 8192,
            reserved1: 0,
        };
        let packet = Packet(sys::zx_port_packet_t {
            key: 42,
            packet_type: sys::zx_packet_type_t::ZX_PKT_TYPE_PAGE_REQUEST,
            status: sys::ZX_OK,
            union: unsafe { mem::transmute_copy(&page_request) },
        });

        assert_eq!(packet.key(), 42);
        match packet.contents() {
            PacketContents::Pager(contents) => {
                assert_eq!(contents.command(), ZX_PAGER_VMO_READ);
                assert_eq!(contents.range(), 4096..12288);
            }
            _ => panic!("wrong packet type"),
        }
    }

    #[test]
    fn signal_packet_decoding_preserves_vmo_zero_children() {
        let signal = sys::zx_packet_signal_t {
            trigger: sys::ZX_VMO_ZERO_CHILDREN,
            observed: sys::ZX_VMO_ZERO_CHILDREN,
            count: 1,
            reserved0: 0,
            reserved1: 0,
        };
        let packet = Packet(sys::zx_port_packet_t {
            key: 7,
            packet_type: sys::zx_packet_type_t::ZX_PKT_TYPE_SIGNAL_ONE,
            status: sys::ZX_OK,
            union: unsafe { mem::transmute_copy(&signal) },
        });

        match packet.contents() {
            PacketContents::SignalOne(signals) => {
                assert!(signals.observed().contains(Signals::VMO_ZERO_CHILDREN));
                assert_eq!(signals.count(), 1);
            }
            _ => panic!("wrong packet type"),
        }
    }
}
