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

    // zx_status_t fdio_clone_root(zx_handle_t* handles, uint32_t* types);
    fn fdio_clone_root(
        handles: *mut zx::sys::zx_handle_t,
        types: *mut u32,
    ) -> zx::sys::zx_status_t;
    // zx_status_t fdio_open_at(zx_handle_t dir, const char* path, uint32_t flags,
    //                          zx_handle_t request);
    fn fdio_open_at(
        dir: zx::sys::zx_handle_t,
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
    ///
    /// The rights-carrying open is `fdio_ns_connect`, which needs the process's
    /// root namespace, and this tree's fdio has no way to hand that out: it
    /// predates `fdio_ns_get_installed`. So the root is reached the other way
    /// available here, as a cloned directory handle, and the open is done
    /// against it.
    pub fn open_readonly_in_namespace<M: ProtocolMarker>(
        path: &str,
        request: ServerEnd<M>,
    ) -> Result<(), anyhow::Error> {
        // ZX_FS_RIGHT_READABLE from zircon/system/public/zircon/device/vfs.h.
        const ZX_FS_RIGHT_READABLE: u32 = 0x0000_0001;
        // FDIO_MAX_HANDLES from zircon/system/ulib/fdio/include/fdio/limits.h.
        const FDIO_MAX_HANDLES: usize = 3;

        // The path is resolved against a directory rather than against the
        // namespace, so the leading separator has to go.
        let c_path = std::ffi::CString::new(path.trim_start_matches('/'))?;
        let raw = request.into_channel().into_raw();
        let mut handles = [zx::sys::ZX_HANDLE_INVALID; FDIO_MAX_HANDLES];
        let mut types = [0u32; FDIO_MAX_HANDLES];
        // SAFETY: fdio_clone_root writes at most FDIO_MAX_HANDLES entries and
        // returns how many, and those handles become ours to close. fdio_open_at
        // borrows the directory and consumes `raw` on both success and failure,
        // so `raw` is only reclaimed on the earlier error.
        let status = unsafe {
            let got = fdio_clone_root(handles.as_mut_ptr(), types.as_mut_ptr());
            if got <= 0 {
                drop(zx::Handle::from_raw(raw));
                return Err(anyhow::anyhow!("fdio_clone_root failed: {}", got));
            }
            let status = fdio_open_at(handles[0], c_path.as_ptr(), ZX_FS_RIGHT_READABLE, raw);
            for handle in handles.iter().take(got as usize) {
                drop(zx::Handle::from_raw(*handle));
            }
            status
        };
        zx::Status::ok(status).map_err(|s| anyhow::anyhow!("fdio_open_at({}) failed: {}", path, s))
    }
}
