// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A minimal safe wrapper over the Zircon `launchpad` C library.
//!
//! The 2018 tree has no Rust `fuchsia.sys` launcher, so a modern-world Rust
//! component cannot launch a CFv1 component with custom arguments. `launchpad`
//! is the low-level process-launch library that appmgr itself uses; this crate
//! exposes just enough of it to spawn a process that (a) inherits the calling
//! component's fdio namespace and stdio and (b) receives extra startup handles.
//!
//! The vmm_lifecycle_shim uses this to launch the C++ Machina vmm: cloning the
//! namespace hands the vmm `/dev` (its hypervisor resource comes from
//! `/dev/misc/sysinfo`) and `/svc` (sysmem, and the launcher it uses for its own
//! virtio children), while `PA_DIRECTORY_REQUEST` gives the shim the vmm's
//! outgoing directory so it can reach `GuestController`.

use fuchsia_zircon::{self as zx, Handle, Process, Status};
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};

/// Processargs id for a process's outgoing directory request handle. Defined in
/// `zircon/system/public/zircon/processargs.h`.
pub const PA_DIRECTORY_REQUEST: u32 = 0x3B;

// LP_CLONE_* flags from
// `zircon/system/ulib/launchpad/include/launchpad/launchpad.h`.
const LP_CLONE_FDIO_STDIO: u32 = 0x0004;

// `PA_NS_DIR` from `zircon/system/public/zircon/processargs.h`: a namespace
// directory startup handle, matched to the launchpad nametable by its `PA_HND`
// arg (the entry's index in that table).
const PA_NS_DIR: u32 = 0x20;

/// Packs a processargs handle-info word, mirroring the C `PA_HND(type, arg)` macro.
fn pa_hnd(kind: u32, arg: u32) -> u32 {
    (kind & 0xFF) | ((arg & 0xFFFF) << 16)
}

#[repr(C)]
struct Launchpad {
    _private: [u8; 0],
}

// Mirrors `fdio_flat_namespace_t` from `fdio/namespace.h`: a process's namespace
// flattened into parallel handle/type/path arrays over a single allocation.
#[repr(C)]
struct FdioFlatNamespace {
    count: usize,
    handle: *mut zx::sys::zx_handle_t,
    typ: *mut u32,
    path: *const *const c_char,
}

extern "C" {
    fn launchpad_create(
        job: zx::sys::zx_handle_t,
        name: *const c_char,
        lp: *mut *mut Launchpad,
    ) -> zx::sys::zx_status_t;
    fn launchpad_load_from_file(lp: *mut Launchpad, path: *const c_char) -> zx::sys::zx_status_t;
    fn launchpad_set_args(
        lp: *mut Launchpad,
        argc: c_int,
        argv: *const *const c_char,
    ) -> zx::sys::zx_status_t;
    fn launchpad_clone(lp: *mut Launchpad, what: u32) -> zx::sys::zx_status_t;
    fn launchpad_add_handle(
        lp: *mut Launchpad,
        h: zx::sys::zx_handle_t,
        id: u32,
    ) -> zx::sys::zx_status_t;
    fn launchpad_go(
        lp: *mut Launchpad,
        proc_out: *mut zx::sys::zx_handle_t,
        errmsg: *mut *const c_char,
    ) -> zx::sys::zx_status_t;
    fn launchpad_destroy(lp: *mut Launchpad);
    fn launchpad_use_loader_service(
        lp: *mut Launchpad,
        svc: zx::sys::zx_handle_t,
    ) -> zx::sys::zx_handle_t;

    // Builds a loader service rooted at |package_dir| (a package directory with
    // a lib/ subdir); see loader_helper.c.
    fn fuchsia_launch_package_loader(
        package_dir: *const c_char,
        out: *mut zx::sys::zx_handle_t,
    ) -> zx::sys::zx_status_t;

    // Flattens this process's installed namespace, cloning each mounted remote.
    fn fdio_ns_export_root(out: *mut *mut FdioFlatNamespace) -> zx::sys::zx_status_t;
    // Sets the child's namespace path table (copies the strings).
    fn launchpad_set_nametable(
        lp: *mut Launchpad,
        count: usize,
        names: *const *const c_char,
    ) -> zx::sys::zx_status_t;
    // Appends handles to the bootstrap message, taking ownership of them.
    fn launchpad_add_handles(
        lp: *mut Launchpad,
        n: usize,
        handles: *const zx::sys::zx_handle_t,
        ids: *const u32,
    ) -> zx::sys::zx_status_t;
    // libc free, to release the fdio_ns_export_root allocation.
    fn free(ptr: *mut c_void);
}

/// A startup handle to install in the spawned process, identified by its
/// processargs id (for example `PA_DIRECTORY_REQUEST`). Ownership of `handle` is
/// transferred to the child on a successful `spawn`.
pub struct StartupHandle {
    pub id: u32,
    pub handle: Handle,
}

/// A directory to mount in the spawned process's namespace at `path`, on top of
/// a clone of this process's own namespace. Because the child sees only the
/// cloned entries plus these, each child can be handed a private directory (for
/// example its own `/guest/data`) that its siblings cannot observe. Ownership of
/// `directory` transfers to the child on a successful `spawn`.
pub struct NamespaceEntry {
    pub path: String,
    pub directory: Handle,
}

/// Spawns `path` as a new process named `name`, passing `argv` verbatim as the
/// argument vector (so `argv[0]` should be the program name), cloning the
/// calling component's fdio namespace and stdio into the child, mounting each of
/// `namespace_entries` on top of that cloned namespace, and installing each of
/// `handles` as a startup handle.
///
/// If `loader_package_dir` is `Some`, the child is given a loader service scoped
/// to that package directory (which must contain `lib/`) so its shared libraries
/// resolve from its own package rather than from a clone of this component's
/// loader.
///
/// On success the child owns every handle in `handles` and every
/// `NamespaceEntry.directory`, and the returned `Process` is the running child.
/// On failure the launchpad is destroyed; handles already handed to the
/// launchpad are released with it.
pub fn spawn(
    name: &str,
    path: &str,
    argv: &[&str],
    handles: Vec<StartupHandle>,
    namespace_entries: Vec<NamespaceEntry>,
    loader_package_dir: Option<&str>,
) -> Result<Process, Status> {
    let c_name = CString::new(name).map_err(|_| Status::INVALID_ARGS)?;
    let c_path = CString::new(path).map_err(|_| Status::INVALID_ARGS)?;
    let c_argv = argv
        .iter()
        .map(|arg| CString::new(*arg).map_err(|_| Status::INVALID_ARGS))
        .collect::<Result<Vec<CString>, Status>>()?;
    let argv_ptrs: Vec<*const c_char> = c_argv.iter().map(|arg| arg.as_ptr()).collect();
    let c_loader_dir = loader_package_dir
        .map(|dir| CString::new(dir).map_err(|_| Status::INVALID_ARGS))
        .transpose()?;

    // SAFETY: each launchpad_* call receives a launchpad created by
    // launchpad_create; on any error before launchpad_go we destroy it, and
    // launchpad_go destroys it on both success and failure.
    unsafe {
        let mut lp: *mut Launchpad = std::ptr::null_mut();
        let job = fuchsia_runtime::job_default();
        zx::ok(launchpad_create(job.raw_handle(), c_name.as_ptr(), &mut lp))?;

        if let Err(status) = (|| -> Result<(), Status> {
            // Give the child a loader service scoped to its own package so its
            // shared libraries resolve from that package's lib/ rather than from
            // a clone of this component's (the shim's) loader.
            if let Some(dir) = &c_loader_dir {
                let mut loader: zx::sys::zx_handle_t = zx::sys::ZX_HANDLE_INVALID;
                zx::ok(fuchsia_launch_package_loader(dir.as_ptr(), &mut loader))?;
                let previous = launchpad_use_loader_service(lp, loader);
                if previous != zx::sys::ZX_HANDLE_INVALID {
                    // launchpad returns the loader it previously held; drop it so
                    // the handle is not leaked.
                    drop(Handle::from_raw(previous));
                }
            }
            zx::ok(launchpad_load_from_file(lp, c_path.as_ptr()))?;
            zx::ok(launchpad_set_args(lp, argv_ptrs.len() as c_int, argv_ptrs.as_ptr()))?;
            // Clone only stdio here; the namespace is built explicitly below so
            // per-child private entries can be merged in.
            zx::ok(launchpad_clone(lp, LP_CLONE_FDIO_STDIO))?;
            Ok(())
        })() {
            launchpad_destroy(lp);
            return Err(status);
        }

        if let Err(status) = install_namespace(lp, namespace_entries) {
            launchpad_destroy(lp);
            return Err(status);
        }

        for handle in handles {
            // launchpad_add_handle takes ownership of the raw handle, so consume
            // the Rust Handle first to avoid a double close.
            let raw = handle.handle.into_raw();
            let status = launchpad_add_handle(lp, raw, handle.id);
            if status != zx::sys::ZX_OK {
                launchpad_destroy(lp);
                return Err(Status::from_raw(status));
            }
        }

        let mut proc_raw: zx::sys::zx_handle_t = zx::sys::ZX_HANDLE_INVALID;
        let mut errmsg: *const c_char = std::ptr::null();
        zx::ok(launchpad_go(lp, &mut proc_raw, &mut errmsg))?;
        Ok(Process::from(Handle::from_raw(proc_raw)))
    }
}

/// Builds the child's namespace: a clone of this process's own namespace (so the
/// child keeps `/svc`, `/dev`, `/pkgfs`) with `entries` appended as fresh
/// `PA_NS_DIR` slots. Consumes each `entries` handle.
///
/// `launchpad_set_nametable` copies the path strings and `launchpad_add_handles`
/// copies the handle table and takes ownership of the handles, so the flattened
/// namespace and the temporary vectors can be released as soon as both calls
/// return.
///
/// # Safety
/// `lp` must be a live launchpad. Called only from `spawn`.
unsafe fn install_namespace(lp: *mut Launchpad, entries: Vec<NamespaceEntry>) -> Result<(), Status> {
    let mut flat: *mut FdioFlatNamespace = std::ptr::null_mut();
    zx::ok(fdio_ns_export_root(&mut flat))?;
    let count = (*flat).count;
    let flat_handle = (*flat).handle;
    let flat_path = (*flat).path;

    // Validate the entry paths before taking any handle, so a bad path leaves
    // the entry handles to be closed by `entries` dropping normally.
    let mut cstrs: Vec<CString> = Vec::with_capacity(entries.len());
    for entry in &entries {
        match CString::new(entry.path.as_str()) {
            Ok(c) => cstrs.push(c),
            Err(_) => {
                for i in 0..count {
                    drop(Handle::from_raw(*flat_handle.add(i)));
                }
                free(flat as *mut c_void);
                return Err(Status::INVALID_ARGS);
            }
        }
    }
    let entry_raws: Vec<zx::sys::zx_handle_t> =
        entries.into_iter().map(|entry| entry.directory.into_raw()).collect();

    let capacity = count + entry_raws.len();
    let mut names: Vec<*const c_char> = Vec::with_capacity(capacity);
    let mut handles: Vec<zx::sys::zx_handle_t> = Vec::with_capacity(capacity);
    let mut types: Vec<u32> = Vec::with_capacity(capacity);
    // Exported entries, minus any whose path a caller entry overrides (so a
    // caller can replace, e.g., /pkg). Every entry is a namespace directory, so
    // the PA_NS_DIR arg is recomputed from the final table position -- skipping
    // an entry would otherwise misalign the flat namespace's baked-in indices.
    for i in 0..count {
        let exported = std::ffi::CStr::from_ptr(*flat_path.add(i));
        if cstrs.iter().any(|c| c.as_c_str() == exported) {
            drop(Handle::from_raw(*flat_handle.add(i)));
            continue;
        }
        names.push(*flat_path.add(i));
        handles.push(*flat_handle.add(i));
        types.push(pa_hnd(PA_NS_DIR, (names.len() - 1) as u32));
    }
    for (k, raw) in entry_raws.iter().enumerate() {
        names.push(cstrs[k].as_ptr());
        handles.push(*raw);
        types.push(pa_hnd(PA_NS_DIR, (names.len() - 1) as u32));
    }
    let total = names.len();

    let status = launchpad_set_nametable(lp, total, names.as_ptr());
    if status != zx::sys::ZX_OK {
        // The nametable was rejected before any handle was transferred; close
        // every handle we still own.
        for h in &handles {
            drop(Handle::from_raw(*h));
        }
        free(flat as *mut c_void);
        return Err(Status::from_raw(status));
    }
    // On success or failure launchpad_add_handles now owns (and, on failure, has
    // closed) every handle in the table.
    let status = launchpad_add_handles(lp, total, handles.as_ptr(), types.as_ptr());
    free(flat as *mut c_void);
    zx::ok(status)
}
