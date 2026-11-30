// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![no_std]
// The linkage feature is only needed for the #[linkage = "weak"] fallback below,
// which is itself #[cfg(rust_coverage)]; gate the feature the same way so a
// non-coverage build does not declare an unused feature.
#![cfg_attr(rust_coverage, feature(linkage))]

type ZxFutex = i32;
type ZxHandle = u32;
type ZxStatus = i32;
type ZxTime = i64;

#[repr(C)]
pub struct Launchpad {
    _private: [u8; 0],
}

// The LLVM profile runtime's startup constructor references
// __llvm_profile_counter_bias. The compiler emits a definition for a crate that
// has instrumentable counters, but a crate with none (e.g. a trivial shim test)
// does not, so provide a weak fallback that keeps every coverage-instrumented
// test linking; it is overridden when the compiler emits the real one.
#[cfg(rust_coverage)]
#[no_mangle]
#[linkage = "weak"]
pub static mut __llvm_profile_counter_bias: isize = 0;

// LLVM source-based coverage, using Fuchsia's native delivery: the profile
// runtime relocates the live counters into a VMO it maps and publishes from a
// startup constructor, then updates them in place, so coverage survives a test
// that aborts without a clean exit. The runtime issues modern zircon syscalls,
// so shim the one this kernel spells differently and rename each published VMO
// so per-process profiles do not collide. Wired via -Wl,--wrap in
// build/config/rust:coverage.
#[cfg(rust_coverage)]
extern "C" {
    #[link_name = "__real__zx_vmo_create"]
    fn real_zx_vmo_create(size: u64, options: u32, out: *mut ZxHandle) -> ZxStatus;
    #[link_name = "__real___sanitizer_publish_data"]
    fn real_sanitizer_publish_data(sink_name: *const u8, vmo: ZxHandle);
    fn _zx_object_set_property(handle: ZxHandle, property: u32, value: *const u8, size: usize)
        -> ZxStatus;
}

#[cfg(rust_coverage)]
const ZX_PROP_NAME: u32 = 3;

// The runtime creates its counter VMO with ZX_VMO_RESIZABLE, but the 2018
// kernel's zx_vmo_create rejects any non-zero options; a 2018 VMO is resizable
// without a flag. Drop the options so the create succeeds.
#[cfg(rust_coverage)]
#[no_mangle]
pub unsafe extern "C" fn __wrap__zx_vmo_create(
    size: u64,
    options: u32,
    out: *mut ZxHandle,
) -> ZxStatus {
    let _ = options;
    real_zx_vmo_create(size, 0, out)
}

// zx_vmar_map needs no shim: this kernel already takes the modern argument
// order (vmar, map_flags, vmar_offset, vmo, vmo_offset, len, out), and its
// ZX_VM_FLAG_PERM_{READ,WRITE} bits are what the modern ZX_VM_PERM_{READ,WRITE}
// names alias in types.h.

// The runtime names its profile VMO by module signature, identical across every
// process, so the loader would collide them into a single sink file. Clear the
// name; the loader then files each as unnamed.<koid>, unique per process. A
// harvest merges all files in the sink for the test binary under test.
#[cfg(rust_coverage)]
#[no_mangle]
pub unsafe extern "C" fn __wrap___sanitizer_publish_data(sink_name: *const u8, vmo: ZxHandle) {
    let nul: [u8; 1] = [0];
    _zx_object_set_property(vmo, ZX_PROP_NAME, nul.as_ptr(), 1);
    real_sanitizer_publish_data(sink_name, vmo);
}

#[repr(C)]
#[derive(Default)]
pub struct ModernZxInfoProcess {
    return_code: i64,
    start_time: i64,
    flags: u32,
    reserved1: u32,
}

// This must mirror `zx_info_process_t` as this tree's kernel defines it in
// //zircon/system/public/zircon/syscalls/object.h, where the return code is a
// 32-bit `int` rather than the `int64_t` modern Fuchsia uses.  Widening it here
// would make the three flag bytes read as the return code's high bits, and the
// modern std turns a return code that does not fit in an i32 into
// `ExitStatus::code() == None`.  NORA's zircon already has the 64-bit return
// code; the kernel rejects a buffer smaller than its record.
#[cfg(not(zircon_nora))]
#[repr(C)]
#[derive(Default)]
pub struct LegacyZxInfoProcess {
    return_code: i32,
    started: bool,
    exited: bool,
    debugger_attached: bool,
}

#[cfg(zircon_nora)]
#[repr(C)]
#[derive(Default)]
pub struct LegacyZxInfoProcess {
    return_code: i64,
    started: bool,
    exited: bool,
    debugger_attached: bool,
}

#[repr(C)]
pub struct FdioSpawnAction {
    action: u32,
    reserved0: u32,
    local_fd: i32,
    target_fd: i32,
    reserved1: u64,
}

const FDIO_MAX_HANDLES: usize = 3;
const FDIO_SPAWN_CLONE_JOB: u32 = 0x0001;
// The prebuilt std also passes FDIO_SPAWN_CLONE_LDSVC and
// FDIO_SPAWN_CLONE_UTC_CLOCK, which need no work here: launchpad gives a
// dynamically linked child, which every std-spawned binary is, this process's
// loader service, and this kernel has no UTC clock object to clone. They are
// defined so zx_abi_layout_check.py can compare std's values with them.
#[allow(dead_code)]
const FDIO_SPAWN_CLONE_LDSVC: u32 = 0x0002;
const FDIO_SPAWN_CLONE_NAMESPACE: u32 = 0x0004;
const FDIO_SPAWN_CLONE_STDIO: u32 = 0x0008;
const FDIO_SPAWN_CLONE_ENVIRON: u32 = 0x0010;
#[allow(dead_code)]
const FDIO_SPAWN_CLONE_UTC_CLOCK: u32 = 0x0020;
const FDIO_SPAWN_ERR_MSG_MAX_LENGTH: usize = 1024;
const FDIO_SPAWN_ACTION_CLONE_FD: u32 = 0x0001;
const FDIO_SPAWN_ACTION_TRANSFER_FD: u32 = 0x0002;
const LP_CLONE_FDIO_NAMESPACE: u32 = 0x0001;
const LP_CLONE_FDIO_STDIO: u32 = 0x0004;
const LP_CLONE_ENVIRON: u32 = 0x0100;
const ZX_CLOCK_MONOTONIC: u32 = 0;
const ZX_HANDLE_INVALID: ZxHandle = 0;
const ZX_INFO_PROCESS: u32 = 3;
const ZX_INFO_TOPIC_MASK: u32 = 0x0fffffff;
const ZX_INFO_PROCESS_FLAG_STARTED: u32 = 1;
const ZX_INFO_PROCESS_FLAG_EXITED: u32 = 2;
const ZX_INFO_PROCESS_FLAG_DEBUGGER_ATTACHED: u32 = 4;
const ZX_RIGHT_SAME_RIGHTS: u32 = 1u32 << 31;
const ZX_ERR_BUFFER_TOO_SMALL: ZxStatus = -15;
const ZX_ERR_INVALID_ARGS: ZxStatus = -10;
const ZX_ERR_NOT_SUPPORTED: ZxStatus = -2;
const ZX_OK: ZxStatus = 0;
const PA_FDIO_REMOTE: u32 = 0x32;
const PA_HND_TYPE_MASK: u32 = 0xff;

extern "C" {
    fn fdio_clone_fd(
        fd: i32,
        newfd: i32,
        handles: *mut ZxHandle,
        types: *mut u32,
    ) -> ZxStatus;
    fn fdio_create_fd(
        handles: *mut ZxHandle,
        types: *mut u32,
        hcount: usize,
        fd_out: *mut i32,
    ) -> ZxStatus;
    fn launchpad_clone(lp: *mut Launchpad, what: u32) -> ZxStatus;
    fn launchpad_clone_fd(lp: *mut Launchpad, fd: i32, target_fd: i32) -> ZxStatus;
    fn launchpad_create_with_jobs(
        creation_job: ZxHandle,
        transferred_job: ZxHandle,
        name: *const u8,
        result: *mut *mut Launchpad,
    ) -> ZxStatus;
    fn launchpad_destroy(lp: *mut Launchpad);
    fn launchpad_go(
        lp: *mut Launchpad,
        proc: *mut ZxHandle,
        errmsg: *mut *const u8,
    ) -> ZxStatus;
    fn launchpad_load_from_file(lp: *mut Launchpad, path: *const u8) -> ZxStatus;
    fn launchpad_set_args(lp: *mut Launchpad, argc: i32, argv: *const *const u8)
        -> ZxStatus;
    fn launchpad_set_environ(lp: *mut Launchpad, envp: *const *const u8) -> ZxStatus;
    fn launchpad_transfer_fd(lp: *mut Launchpad, fd: i32, target_fd: i32) -> ZxStatus;
    #[link_name = "zx_clock_get"]
    fn legacy_zx_clock_get(clock_id: u32) -> ZxTime;
    #[link_name = "__real_zx_cprng_draw"]
    fn real_zx_cprng_draw(buffer: *mut u8, len: usize, actual: *mut usize) -> ZxStatus;
    #[link_name = "__real_zx_futex_wait"]
    fn real_zx_futex_wait(value_ptr: *const ZxFutex, current_value: i32, deadline: ZxTime)
        -> ZxStatus;
    #[link_name = "__real_zx_deadline_after"]
    fn real_zx_deadline_after(nanoseconds: i64) -> ZxTime;
    #[link_name = "__real_zx_object_wait_one"]
    fn real_zx_object_wait_one(handle: ZxHandle, waitfor: u32, deadline: ZxTime, observed: *mut u32)
        -> ZxStatus;
    #[link_name = "__real_zx_object_wait_many"]
    fn real_zx_object_wait_many(items: *mut u8, count: u32, deadline: ZxTime) -> ZxStatus;
    #[link_name = "__real_zx_port_wait"]
    fn real_zx_port_wait(handle: ZxHandle, deadline: ZxTime, packet: *mut u8, count: usize)
        -> ZxStatus;
    #[link_name = "__real_zx_channel_call"]
    fn real_zx_channel_call(
        handle: ZxHandle,
        options: u32,
        deadline: ZxTime,
        args: *const u8,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
        read_status: *mut ZxStatus,
    ) -> ZxStatus;
    #[link_name = "__real_zx_object_get_info"]
    fn real_zx_object_get_info(
        handle: ZxHandle,
        topic: u32,
        buffer: *mut u8,
        buffer_size: usize,
        actual: *mut usize,
        avail: *mut usize,
    ) -> ZxStatus;
    fn zx_handle_close(handle: ZxHandle) -> ZxStatus;
    fn zx_handle_duplicate(handle: ZxHandle, rights: u32, out: *mut ZxHandle) -> ZxStatus;
    fn zx_futex_wake(value_ptr: *const ZxFutex, wake_count: u32) -> ZxStatus;
    fn zx_job_default() -> ZxHandle;
}

// std seeds every HashMap through the modern two-argument
// zx_cprng_draw(buffer, len). The 2018 kernel takes a third argument,
// `size_t* actual`, and stores the drawn length through it, so std's call
// left the kernel writing through whatever stale value was in the third
// argument register: a wild eight-byte store once per thread. Draw through
// the real three-argument syscall into a local instead. Callers that already
// pass `actual` bind to the vDSO's _zx_cprng_draw alias, which this wrap
// does not intercept.
const ZX_CPRNG_DRAW_MAX_LEN: usize = 256;

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_cprng_draw(buffer: *mut u8, len: usize) {
    let mut filled = 0;
    while filled < len {
        let chunk = core::cmp::min(len - filled, ZX_CPRNG_DRAW_MAX_LEN);
        let mut actual: usize = 0;
        let status = real_zx_cprng_draw(buffer.add(filled), chunk, &mut actual);
        // The modern call cannot report failure, so a short draw must not
        // return as though the buffer were random.
        assert!(status == ZX_OK && actual != 0, "zx_cprng_draw failed: status {}", status);
        filled += actual;
    }
}

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_futex_wait(
    value_ptr: *const ZxFutex,
    // std passes its `zx_futex_t`, an `Atomic<u32>`, by value. On arm64 LLVM
    // lowers that one-field struct to an i64, though the value travels in the
    // same register as an `i32` would; taking the same type keeps this
    // signature identical to std's in the IR zx_abi_ir_check.py compares.
    current_value: core::sync::atomic::AtomicU32,
    new_futex_owner: ZxHandle,
    deadline: ZxTime,
) -> ZxStatus {
    let _ = new_futex_owner;
    real_zx_futex_wait(value_ptr, current_value.into_inner() as i32, kernel_deadline(deadline))
}

// Modern Fuchsia's ZX_TIME_INFINITE is INT64_MAX, and std, the shim and the
// FIDL runtime pass that for "no deadline". This kernel's zx_time_t is
// unsigned and its infinity is UINT64_MAX: INT64_MAX is to it a deadline 292
// years away, for which every wait arms, and later cancels, a real timer.
// OTG's kernels map it in the waiting syscalls ("Treat INT64_MAX deadlines
// as infinite": object_wait_one, object_wait_many with items, port_wait,
// futex_wait, channel_call). Nebula's release kernel is used as it is, so
// every Rust link wraps the same syscalls (build/rust/rustc_*.gni) and maps
// the deadline here. Like OTG's kernels, zx_nanosleep, zx_timer_set and a
// zero-count zx_object_wait_many keep theirs: they have no infinite path and
// arm a timer at whatever deadline they get, so mapping would only change
// the value that reaches the platform timer.
// zx_abi_layout_check.py reads these definitions to accept INT64_MAX.
const ZX_TIME_INFINITE_MODERN: ZxTime = i64::MAX;
const ZX_TIME_INFINITE: u64 = u64::MAX;

fn kernel_deadline(deadline: ZxTime) -> ZxTime {
    if deadline == ZX_TIME_INFINITE_MODERN { ZX_TIME_INFINITE as ZxTime } else { deadline }
}

// This kernel's vDSO saturates at UINT64_MAX, not INT64_MAX, so a long
// enough duration comes back past INT64_MAX, which a modern caller reads as a
// time before boot. Nothing in this tree asks for one; saturate at INT64_MAX,
// as modern Fuchsia's zx_deadline_after does, as a safeguard. OTG's kernels
// do not, as their vDSO is the same.
#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_deadline_after(nanoseconds: i64) -> ZxTime {
    let deadline = real_zx_deadline_after(nanoseconds);
    if nanoseconds > 0 && deadline < 0 { ZX_TIME_INFINITE_MODERN } else { deadline }
}

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_object_wait_one(
    handle: ZxHandle,
    waitfor: u32,
    deadline: ZxTime,
    observed: *mut u32,
) -> ZxStatus {
    real_zx_object_wait_one(handle, waitfor, kernel_deadline(deadline), observed)
}

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_object_wait_many(
    items: *mut u8,
    count: u32,
    deadline: ZxTime,
) -> ZxStatus {
    // With no items the call is a sleep, which keeps its deadline (above).
    let deadline = if count > 0 { kernel_deadline(deadline) } else { deadline };
    real_zx_object_wait_many(items, count, deadline)
}

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_port_wait(
    handle: ZxHandle,
    deadline: ZxTime,
    packet: *mut u8,
    count: usize,
) -> ZxStatus {
    real_zx_port_wait(handle, kernel_deadline(deadline), packet, count)
}

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_channel_call(
    handle: ZxHandle,
    options: u32,
    deadline: ZxTime,
    args: *const u8,
    actual_bytes: *mut u32,
    actual_handles: *mut u32,
    read_status: *mut ZxStatus,
) -> ZxStatus {
    real_zx_channel_call(
        handle,
        options,
        kernel_deadline(deadline),
        args,
        actual_bytes,
        actual_handles,
        read_status,
    )
}

#[no_mangle]
pub unsafe extern "C" fn zx_futex_wake_single_owner(value_ptr: *const ZxFutex) -> ZxStatus {
    zx_futex_wake(value_ptr, 1)
}

#[no_mangle]
pub unsafe extern "C" fn zx_clock_get_monotonic() -> ZxTime {
    legacy_zx_clock_get(ZX_CLOCK_MONOTONIC)
}

#[no_mangle]
pub unsafe extern "C" fn fdio_fd_clone(fd: i32, out_handle: *mut ZxHandle) -> ZxStatus {
    if out_handle.is_null() {
        return ZX_ERR_INVALID_ARGS;
    }

    let mut handles = [0; FDIO_MAX_HANDLES];
    let mut types = [0; FDIO_MAX_HANDLES];
    let status = fdio_clone_fd(fd, 0, handles.as_mut_ptr(), types.as_mut_ptr());
    if status < ZX_OK {
        return status;
    }
    if status != 1 {
        for handle in handles.iter().take(status as usize) {
            zx_handle_close(*handle);
        }
        return ZX_ERR_NOT_SUPPORTED;
    }
    if types[0] & PA_HND_TYPE_MASK != PA_FDIO_REMOTE {
        zx_handle_close(handles[0]);
        return ZX_ERR_NOT_SUPPORTED;
    }

    *out_handle = handles[0];
    ZX_OK
}

#[no_mangle]
pub unsafe extern "C" fn fdio_fd_create(handle: ZxHandle, fd_out: *mut i32) -> ZxStatus {
    if fd_out.is_null() {
        return ZX_ERR_INVALID_ARGS;
    }

    let mut handles = [handle, 0, 0];
    let mut types = [PA_FDIO_REMOTE, 0, 0];
    fdio_create_fd(handles.as_mut_ptr(), types.as_mut_ptr(), 1, fd_out)
}

#[no_mangle]
pub unsafe extern "C" fn __wrap_zx_object_get_info(
    handle: ZxHandle,
    topic: u32,
    buffer: *mut u8,
    buffer_size: usize,
    actual: *mut usize,
    avail: *mut usize,
) -> ZxStatus {
    if topic & ZX_INFO_TOPIC_MASK != ZX_INFO_PROCESS {
        return real_zx_object_get_info(handle, topic, buffer, buffer_size, actual, avail);
    }
    if buffer.is_null() {
        return ZX_ERR_INVALID_ARGS;
    }
    if buffer_size < core::mem::size_of::<ModernZxInfoProcess>() {
        return ZX_ERR_BUFFER_TOO_SMALL;
    }

    let mut legacy = LegacyZxInfoProcess::default();
    let status = real_zx_object_get_info(
        handle,
        ZX_INFO_PROCESS,
        &mut legacy as *mut LegacyZxInfoProcess as *mut u8,
        core::mem::size_of::<LegacyZxInfoProcess>(),
        actual,
        avail,
    );
    if status != ZX_OK {
        return status;
    }

    let mut flags = 0;
    if legacy.started {
        flags |= ZX_INFO_PROCESS_FLAG_STARTED;
    }
    if legacy.exited {
        flags |= ZX_INFO_PROCESS_FLAG_EXITED;
    }
    if legacy.debugger_attached {
        flags |= ZX_INFO_PROCESS_FLAG_DEBUGGER_ATTACHED;
    }

    *(buffer as *mut ModernZxInfoProcess) = ModernZxInfoProcess {
        return_code: legacy.return_code as i64,
        start_time: 0,
        flags,
        reserved1: 0,
    };
    ZX_OK
}

#[no_mangle]
pub unsafe extern "C" fn fdio_spawn_etc(
    job: ZxHandle,
    flags: u32,
    path: *const u8,
    argv: *const *const u8,
    environ: *const *const u8,
    action_count: usize,
    actions: *const FdioSpawnAction,
    process_out: *mut ZxHandle,
    err_msg_out: *mut u8,
) -> ZxStatus {
    if path.is_null() || argv.is_null() || process_out.is_null() {
        copy_spawn_error(err_msg_out, b"fdio_spawn_etc received invalid arguments\0");
        return ZX_ERR_INVALID_ARGS;
    }
    if action_count != 0 && actions.is_null() {
        copy_spawn_error(err_msg_out, b"fdio_spawn_etc received invalid actions\0");
        return ZX_ERR_INVALID_ARGS;
    }

    *process_out = ZX_HANDLE_INVALID;

    let creation_job = if job == ZX_HANDLE_INVALID {
        zx_job_default()
    } else {
        job
    };
    let mut transferred_job = ZX_HANDLE_INVALID;
    if flags & FDIO_SPAWN_CLONE_JOB != 0 {
        let status = zx_handle_duplicate(
            creation_job,
            ZX_RIGHT_SAME_RIGHTS,
            &mut transferred_job,
        );
        if status < ZX_OK {
            copy_spawn_error(err_msg_out, b"zx_handle_duplicate failed\0");
            return status;
        }
    }

    let mut lp: *mut Launchpad = core::ptr::null_mut();
    let status = launchpad_create_with_jobs(creation_job, transferred_job, path, &mut lp);
    if status < ZX_OK {
        copy_spawn_error(err_msg_out, b"launchpad_create_with_jobs failed\0");
        if !lp.is_null() {
            launchpad_destroy(lp);
        } else if transferred_job != ZX_HANDLE_INVALID {
            zx_handle_close(transferred_job);
        }
        return status;
    }

    let mut status = launchpad_load_from_file(lp, path);
    if status >= ZX_OK {
        status = launchpad_set_args(lp, cstr_array_len(argv), argv);
    }
    if status >= ZX_OK {
        let clone_flags = launchpad_clone_flags(flags, environ.is_null());
        if clone_flags != 0 {
            status = launchpad_clone(lp, clone_flags);
        }
    }
    if status >= ZX_OK && !environ.is_null() {
        status = launchpad_set_environ(lp, environ);
    }
    if status >= ZX_OK {
        status = apply_spawn_actions(lp, action_count, actions);
    }
    if status < ZX_OK {
        copy_spawn_error(err_msg_out, b"launchpad setup failed\0");
        launchpad_destroy(lp);
        return status;
    }

    let mut errmsg: *const u8 = core::ptr::null();
    status = launchpad_go(lp, process_out, &mut errmsg);
    if status < ZX_OK {
        copy_cstr_message(err_msg_out, errmsg);
    }
    status
}

fn copy_spawn_error(err_msg_out: *mut u8, message: &[u8]) {
    if err_msg_out.is_null() {
        return;
    }

    let count = message.len().min(FDIO_SPAWN_ERR_MSG_MAX_LENGTH);
    unsafe {
        core::ptr::copy_nonoverlapping(message.as_ptr(), err_msg_out, count);
        *err_msg_out.add(count - 1) = 0;
    }
}

unsafe fn copy_cstr_message(err_msg_out: *mut u8, message: *const u8) {
    if err_msg_out.is_null() {
        return;
    }
    if message.is_null() {
        copy_spawn_error(err_msg_out, b"launchpad_go failed\0");
        return;
    }

    let mut index = 0;
    while index + 1 < FDIO_SPAWN_ERR_MSG_MAX_LENGTH {
        let byte = *message.add(index);
        *err_msg_out.add(index) = byte;
        if byte == 0 {
            return;
        }
        index += 1;
    }
    *err_msg_out.add(FDIO_SPAWN_ERR_MSG_MAX_LENGTH - 1) = 0;
}

unsafe fn cstr_array_len(mut item: *const *const u8) -> i32 {
    let mut count = 0;
    while !(*item).is_null() {
        count += 1;
        item = item.add(1);
    }
    count
}

fn launchpad_clone_flags(flags: u32, clone_environ: bool) -> u32 {
    let mut clone_flags = 0;
    if flags & FDIO_SPAWN_CLONE_NAMESPACE != 0 {
        clone_flags |= LP_CLONE_FDIO_NAMESPACE;
    }
    if flags & FDIO_SPAWN_CLONE_STDIO != 0 {
        clone_flags |= LP_CLONE_FDIO_STDIO;
    }
    if clone_environ && flags & FDIO_SPAWN_CLONE_ENVIRON != 0 {
        clone_flags |= LP_CLONE_ENVIRON;
    }
    clone_flags
}

unsafe fn apply_spawn_actions(
    lp: *mut Launchpad,
    action_count: usize,
    actions: *const FdioSpawnAction,
) -> ZxStatus {
    for i in 0..action_count {
        let action = &*actions.add(i);
        let status = match action.action {
            0 => ZX_OK,
            FDIO_SPAWN_ACTION_CLONE_FD => {
                launchpad_clone_fd(lp, action.local_fd, action.target_fd)
            }
            FDIO_SPAWN_ACTION_TRANSFER_FD => {
                launchpad_transfer_fd(lp, action.local_fd, action.target_fd)
            }
            _ => ZX_OK,
        };
        if status < ZX_OK {
            return status;
        }
    }
    ZX_OK
}
