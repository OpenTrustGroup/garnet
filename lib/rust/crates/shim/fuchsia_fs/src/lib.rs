// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal shim of the modern `fuchsia_fs` crate for the 2018 tree.
//!
//! Only the surface the ported `guest_manager_rs` uses in production is
//! provided: [`PERM_READABLE`] and [`file::open_channel_in_namespace`]. The
//! real crate opens a namespace path via `fdio::Namespace::installed().open`;
//! the 2018 tree has no such Rust binding, so this routes through the fdio C
//! library's `fdio_service_connect`, which resolves the path in the process's
//! root namespace.

use fidl::endpoints::{ProtocolMarker, ServerEnd};
use fuchsia_zircon::{self as zx, HandleBased};

/// Read permission. The modern crate re-exports this from `fuchsia.io`; the
/// 2018 open path derives its rights from fdio, so the value is passed through
/// unused and exists only for source compatibility.
pub const PERM_READABLE: u32 = 0;

extern "C" {
    // zx_status_t fdio_service_connect(const char* path, zx_handle_t request);
    fn fdio_service_connect(
        path: *const std::os::raw::c_char,
        request: zx::sys::zx_handle_t,
    ) -> zx::sys::zx_status_t;

    // zx_status_t fdio_ns_get_installed(fdio_ns_t** ns);
    fn fdio_ns_get_installed(out: *mut *mut std::os::raw::c_void) -> zx::sys::zx_status_t;
    // zx_status_t fdio_ns_connect(fdio_ns_t* ns, const char* path, uint32_t flags,
    //                             zx_handle_t request);
    fn fdio_ns_connect(
        ns: *mut std::os::raw::c_void,
        path: *const std::os::raw::c_char,
        flags: u32,
        request: zx::sys::zx_handle_t,
    ) -> zx::sys::zx_status_t;
}

pub mod file {
    use super::*;

    /// Open `path` in the current namespace, delivering the server end on
    /// `request`. Mirrors `fuchsia_fs::file::open_channel_in_namespace`. On the
    /// 2018 tree the `flags` argument is accepted for signature compatibility;
    /// the rights are applied by fdio.
    pub fn open_channel_in_namespace<M: ProtocolMarker>(
        path: &str,
        _flags: u32,
        request: ServerEnd<M>,
    ) -> Result<(), anyhow::Error> {
        let c_path = std::ffi::CString::new(path)?;
        // fdio_service_connect consumes the handle, so hand it the raw value.
        let raw = request.into_channel().into_raw();
        let status = unsafe { fdio_service_connect(c_path.as_ptr(), raw) };
        zx::Status::ok(status)
            .map_err(|s| anyhow::anyhow!("fdio_service_connect({}) failed: {}", path, s))
    }

    /// Opens `path` in the current namespace with read-only rights, delivering
    /// the server end on `request`.
    ///
    /// Unlike [`open_channel_in_namespace`] (which routes through
    /// `fdio_service_connect` and so requests `READABLE | WRITABLE`), this
    /// requests only `ZX_FS_RIGHT_READABLE`. A read-only backing node -- for
    /// example a pkgfs blob -- rejects a writable open by closing the channel,
    /// which surfaces later as a broken pipe on the first read; opening
    /// read-only avoids that.
    pub fn open_readonly_in_namespace<M: ProtocolMarker>(
        path: &str,
        request: ServerEnd<M>,
    ) -> Result<(), anyhow::Error> {
        // ZX_FS_RIGHT_READABLE from zircon/system/public/zircon/device/vfs.h.
        const ZX_FS_RIGHT_READABLE: u32 = 0x0000_0001;
        let c_path = std::ffi::CString::new(path)?;
        let raw = request.into_channel().into_raw();
        // SAFETY: fdio_ns_get_installed yields the process-global namespace and
        // does not take the handle; fdio_ns_connect consumes `raw` on both
        // success and failure, so it is only reclaimed on the earlier error.
        let status = unsafe {
            let mut ns: *mut std::os::raw::c_void = std::ptr::null_mut();
            let got = fdio_ns_get_installed(&mut ns);
            if got != zx::sys::ZX_OK {
                drop(zx::Handle::from_raw(raw));
                return Err(anyhow::anyhow!("fdio_ns_get_installed failed: {}", got));
            }
            fdio_ns_connect(ns, c_path.as_ptr(), ZX_FS_RIGHT_READABLE, raw)
        };
        zx::Status::ok(status)
            .map_err(|s| anyhow::anyhow!("fdio_ns_connect({}) failed: {}", path, s))
    }
}
