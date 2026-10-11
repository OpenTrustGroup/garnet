// SPDX-License-Identifier: BSD-3-Clause

use fuchsia_zircon as zx;

pub const PA_DIRECTORY_REQUEST: u32 = 0x3b;
pub const PA_USER0: u32 = 0xf0;

extern "C" {
    fn zx_get_startup_handle(hnd_info: u32) -> zx::sys::zx_handle_t;
    fn zx_job_default() -> zx::sys::zx_handle_t;
    fn zx_vmar_root_self() -> zx::sys::zx_handle_t;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandleType {
    DirectoryRequest,
    User0,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HandleInfo {
    handle_type: HandleType,
    arg: u16,
}

impl HandleInfo {
    pub fn new(handle_type: HandleType, arg: u16) -> Self {
        Self { handle_type, arg }
    }

    pub fn as_raw(self) -> u32 {
        match self.handle_type {
            HandleType::DirectoryRequest => PA_DIRECTORY_REQUEST,
            HandleType::User0 => pa_hnd(PA_USER0, self.arg),
        }
    }
}

impl From<HandleType> for HandleInfo {
    fn from(handle_type: HandleType) -> Self {
        Self::new(handle_type, 0)
    }
}

pub fn pa_hnd(handle_type: u32, arg: u16) -> u32 {
    (handle_type & 0xff) | ((arg as u32) << 16)
}

pub fn take_startup_handle(handle_info: impl Into<HandleInfo>) -> Option<zx::Handle> {
    let raw = unsafe { zx_get_startup_handle(handle_info.into().as_raw()) };
    if raw == zx::sys::ZX_HANDLE_INVALID {
        None
    } else {
        Some(unsafe { zx::Handle::from_raw(raw) })
    }
}

// Root VMAR accessor for machina-virtio-device; superseded by the real
// fuchsia_runtime.
pub fn vmar_root_self() -> zx::Unowned<'static, zx::Vmar> {
    unsafe { zx::Unowned::from_raw_handle(zx_vmar_root_self()) }
}

/// Get a reference to the default `Job` provided to the process on startup.
///
/// This typically refers to the `Job` that is the immediate parent of the current
/// process.
///
/// If the current process was launched as a Fuchsia Component, this `Job`
/// will begin with no child processes other than the current process.
pub fn job_default() -> zx::Unowned<'static, zx::Job> {
    unsafe {
        let handle = zx_job_default();
        zx::Unowned::from_raw_handle(handle)
    }
}
