// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Finds the user VMs a test started through `/dev/acrn_hsm`.
//!
//! A user VM is nebula's `uos` vmm, created by a device model in the SOS
//! guest. It runs in the SOS vmm's nested environment, so stopping the SOS
//! guest also ends any user VM still running in it.

use anyhow::{anyhow, Error};
use fuchsia_async as fasync;
use fuchsia_zircon as zx;
use std::os::raw::{c_int, c_void};
use std::time::{Duration, Instant};

/// The process name of nebula's user-VM vmm.
const USER_VM_PROCESS: &[u8] = b"uos";

/// `ZX_MAX_NAME_LEN`: a task name and its NUL.
const MAX_NAME_LEN: usize = 32;

/// How often [`wait_for_no_user_vm`] looks again.
const USER_VM_POLL_INTERVAL: Duration = Duration::from_millis(200);

type TaskCallback = extern "C" fn(
    context: *mut c_void,
    depth: c_int,
    task: zx::sys::zx_handle_t,
    koid: zx::sys::zx_koid_t,
    parent_koid: zx::sys::zx_koid_t,
) -> zx::sys::zx_status_t;

// zircon's task-utils, as ps uses it: system/ulib/task-utils/include/
// task-utils/walker.h, the same in both zircons.
extern "C" {
    fn walk_root_job_tree(
        job_callback: Option<TaskCallback>,
        process_callback: Option<TaskCallback>,
        thread_callback: Option<TaskCallback>,
        context: *mut c_void,
    ) -> zx::sys::zx_status_t;
}

/// Counts, into the `usize` behind `context`, the processes named `uos`.
extern "C" fn count_user_vm(
    context: *mut c_void,
    _depth: c_int,
    process: zx::sys::zx_handle_t,
    _koid: zx::sys::zx_koid_t,
    _parent_koid: zx::sys::zx_koid_t,
) -> zx::sys::zx_status_t {
    let mut name = [0u8; MAX_NAME_LEN];
    // SAFETY: `name` is a live, writable buffer of the size passed, and the
    // walker keeps `process` open for the duration of this call.
    let status = unsafe {
        // zx-abi: passes bytes
        zx::sys::zx_object_get_property(
            process,
            zx::sys::ZX_PROP_NAME,
            name.as_mut_ptr(),
            name.len(),
        )
    };
    // A process that died since the walker listed it has no name to read.
    if status != zx::sys::ZX_OK {
        return zx::sys::ZX_OK;
    }
    let name_len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    if &name[..name_len] == USER_VM_PROCESS {
        // SAFETY: `user_vms_running` passes a `usize` it holds across the walk.
        unsafe { *(context as *mut usize) += 1 };
    }
    zx::sys::ZX_OK
}

/// Returns how many user VMs -- `uos` processes -- the system is running.
pub fn user_vms_running() -> Result<usize, Error> {
    let mut count = 0usize;
    // SAFETY: the callback writes only the `usize` passed, which outlives the
    // walk; the walker returns only when it has visited every task.
    let status = unsafe {
        walk_root_job_tree(None, Some(count_user_vm), None, &mut count as *mut usize as *mut c_void)
    };
    zx::ok(status).map_err(|status| anyhow!("walking the job tree: {:?}", status))?;
    Ok(count)
}

/// Waits until no user VM is running, or fails after `timeout`.
pub async fn wait_for_no_user_vm(timeout: Duration) -> Result<(), Error> {
    let deadline = Instant::now() + timeout;
    loop {
        let running = user_vms_running()?;
        if running == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("{} user VM(s) still running after {:?}", running, timeout));
        }
        fasync::Timer::new(Instant::now() + USER_VM_POLL_INTERVAL).await;
    }
}
