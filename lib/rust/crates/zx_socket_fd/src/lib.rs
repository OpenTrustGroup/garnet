// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Wraps a `zx::socket` in a POSIX fd so it can be driven by an fd-based
//! reactor.
//!
//! Fuchsia hands out every vsock connection as a `zx::socket`
//! (`fuchsia.virtualization.HostVsockEndpoint`), but reactors built on
//! `poll(2)` — mio's Fuchsia selector, and therefore tokio — only see file
//! descriptors. `fdio_create_fd()` bridges the two: given a socket handle typed
//! `PA_FDIO_PIPE` it produces an fdio pipe, whose ops supply `read`/`write`
//! along with `wait_begin`/`wait_end`, which is what fdio's `poll()` is built
//! on.
//!
//! This exists so the vsock link and its tests share one implementation of that
//! conversion rather than each re-deriving the handle-type and non-blocking
//! details.

use fuchsia_zircon as zx;
use fuchsia_zircon::HandleBased;
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};

// From <zircon/processargs.h>. Types a handle handed to fdio_create_fd as a
// pipe, i.e. a zx::socket carrying a byte stream.
const PA_FDIO_PIPE: u32 = 0x33;

extern "C" {
    // Declared in <fdio/util.h>; documented to create fds around "Pipes" and
    // "Connected sockets". The modern shim fdio crate exposes only constants,
    // so bind it directly. Binaries link -lfdio via rustc_binary.
    fn fdio_create_fd(
        handles: *mut zx::sys::zx_handle_t,
        types: *mut u32,
        hcount: usize,
        fd_out: *mut libc::c_int,
    ) -> zx::sys::zx_status_t;
}

/// An owned file descriptor, closed on drop.
///
/// `tokio::io::unix::AsyncFd` borrows rather than owns its fd, so something has
/// to hold the fd for the reactor's lifetime and close it afterwards.
#[derive(Debug)]
pub struct OwnedFd(RawFd);

impl OwnedFd {
    /// Takes ownership of an already-open descriptor.
    ///
    /// # Safety
    ///
    /// `fd` must be open and not owned by anything else.
    pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
        OwnedFd(fd)
    }

    /// Releases the descriptor without closing it.
    pub fn into_raw_fd(self) -> RawFd {
        let fd = self.0;
        std::mem::forget(self);
        fd
    }
}

impl AsRawFd for OwnedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

/// Converts a `zx::socket` into a non-blocking fd.
///
/// Consumes the socket: `fdio_create_fd` takes ownership of the handle and
/// closes it if it fails.
pub fn socket_into_fd(socket: zx::Socket) -> io::Result<OwnedFd> {
    let mut handle = socket.into_raw();
    let mut ty = PA_FDIO_PIPE;
    let mut fd: libc::c_int = -1;
    let status = unsafe { fdio_create_fd(&mut handle, &mut ty, 1, &mut fd) };
    if status != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("fdio_create_fd returned {}", status),
        ));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    // The reactor needs EWOULDBLOCK rather than a blocking read, otherwise a
    // read on an idle connection stalls a worker thread instead of parking.
    set_nonblocking(&owned)?;
    Ok(owned)
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL, 0) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads from the descriptor, returning `Ok(0)` at end of stream.
pub fn read_fd(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Writes to the descriptor.
pub fn write_fd(fd: &OwnedFd, buf: &[u8]) -> io::Result<usize> {
    let n = unsafe { libc::write(fd.as_raw_fd(), buf.as_ptr() as *const libc::c_void, buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}
