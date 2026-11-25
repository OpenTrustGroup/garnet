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
// __llvm_profile_counter_bias. The compiler emits a definition only for a crate
// that has instrumentable counters and is built with counter relocation, which
// build/config/rust:coverage turns off, so provide a weak fallback that keeps
// every coverage-instrumented test linking; it is overridden if the compiler
// does emit one.
#[cfg(rust_coverage)]
#[no_mangle]
#[linkage = "weak"]
pub static mut __llvm_profile_counter_bias: isize = 0;

// LLVM source-based coverage. The profile runtime creates a VMO from a startup
// constructor and publishes it to the loader's data sink, issuing modern zircon
// syscalls to do it, so shim the ones this kernel spells differently and rename
// each published VMO so per-process profiles do not collide. Wired via
// -Wl,--wrap in build/config/rust:coverage.
//
// The published VMO never becomes a file on this target: the tests run from the
// console shell, whose loader is served by devmgr, and the loader files a sink
// by opening /tmp in its own process, which devmgr has none of. Counters written
// into that VMO would be lost with it, which is why build/config/rust:coverage
// turns off the counter relocation LLVM enables for Fuchsia by default; they
// stay in the binary's own __llvm_prf_cnts section, and each test process hands
// its own profile over at exit instead. See dump_coverage_profile below.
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

// The runtime maps that VMO with the modern zx_vmar_map argument order
// (vmar, options, vmar_offset, vmo, vmo_offset, len, out), with only
// ZX_VM_PERM_READ | ZX_VM_PERM_WRITE (InstrProfilingPlatformFuchsia.c).
// Nebula's zircon takes that order, and its ZX_VM_FLAG_PERM_{READ,WRITE} bits
// are what those modern names alias in types.h, so there the call passes
// through unchanged. NORA's zircon takes the flags after the length, as
// otg-dev's 2018 kernel does: unchanged, the vmo handle would arrive as the
// offset, the map would fail with ZX_ERR_BAD_HANDLE and the runtime would give
// up before it publishes the VMO, so no process would write a profile. There
// the arguments are reordered; the two perm bits are the same, and any other
// option is refused with ZX_ERR_INVALID_ARGS, the code upstream's
// sys_vmar_map returns for an option it does not know, rather than passed on
// as some other 2018 flag. The zircon shim crate reorders the same way for Rust callers
// (fuchsia_zircon_sys's zx_vmar_map under zircon_nora), passing its options
// through.
//
// --wrap takes every _zx_vmar_map reference in the link. On NORA, C and C++
// built against <zircon/syscalls/nebula.h> or the legacy zx library call
// _zx_vmar_map in this kernel's order already, so a Rust test that links such
// an object would have its maps reordered twice in a coverage build. No Rust
// test does today; see build/config/rust/rust_coverage.md.
#[cfg(rust_coverage)]
extern "C" {
    #[cfg(not(zircon_nora))]
    #[link_name = "__real__zx_vmar_map"]
    fn real_zx_vmar_map(
        vmar: ZxHandle,
        options: u32,
        vmar_offset: usize,
        vmo: ZxHandle,
        vmo_offset: u64,
        len: usize,
        mapped_addr: *mut usize,
    ) -> ZxStatus;
    #[cfg(zircon_nora)]
    #[link_name = "__real__zx_vmar_map"]
    fn real_zx_vmar_map(
        vmar: ZxHandle,
        vmar_offset: usize,
        vmo: ZxHandle,
        vmo_offset: u64,
        len: usize,
        map_flags: u32,
        mapped_addr: *mut usize,
    ) -> ZxStatus;
}

#[cfg(all(rust_coverage, zircon_nora))]
const ZX_VM_PERM_READ: u32 = 1 << 0;
#[cfg(all(rust_coverage, zircon_nora))]
const ZX_VM_PERM_WRITE: u32 = 1 << 1;

#[cfg(all(rust_coverage, not(zircon_nora)))]
#[no_mangle]
pub unsafe extern "C" fn __wrap__zx_vmar_map(
    vmar: ZxHandle,
    options: u32,
    vmar_offset: usize,
    vmo: ZxHandle,
    vmo_offset: u64,
    len: usize,
    mapped_addr: *mut usize,
) -> ZxStatus {
    real_zx_vmar_map(vmar, options, vmar_offset, vmo, vmo_offset, len, mapped_addr)
}

#[cfg(all(rust_coverage, zircon_nora))]
#[no_mangle]
pub unsafe extern "C" fn __wrap__zx_vmar_map(
    vmar: ZxHandle,
    options: u32,
    vmar_offset: usize,
    vmo: ZxHandle,
    vmo_offset: u64,
    len: usize,
    mapped_addr: *mut usize,
) -> ZxStatus {
    if options & !(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE) != 0 {
        return ZX_ERR_INVALID_ARGS;
    }
    real_zx_vmar_map(vmar, vmar_offset, vmo, vmo_offset, len, options, mapped_addr)
}

// The runtime names its profile VMO by module signature, identical across every
// process, so a loader that does file the sink would collide them into a single
// file. Clear the name; such a loader files each as unnamed.<koid>, unique per
// process.
//
// This is also the one point at which the runtime announces, once per process,
// that it has instrumentation live, so take it as the cue to arrange for the
// profile to be written at exit.
#[cfg(rust_coverage)]
#[no_mangle]
pub unsafe extern "C" fn __wrap___sanitizer_publish_data(sink_name: *const u8, vmo: ZxHandle) {
    let nul: [u8; 1] = [0];
    _zx_object_set_property(vmo, ZX_PROP_NAME, nul.as_ptr(), 1);
    if !COVERAGE_DUMP_REGISTERED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        atexit(dump_coverage_profile);
    }
    real_sanitizer_publish_data(sink_name, vmo);
}

// The profile runtime's buffer API, and the handful of libc calls the dump
// needs. std_runtime is #![no_std], so they are declared rather than imported.
#[cfg(rust_coverage)]
extern "C" {
    fn __llvm_profile_get_size_for_buffer() -> u64;
    fn __llvm_profile_write_buffer(buffer: *mut u8) -> i32;
    fn __llvm_profile_merge_from_buffer(buffer: *const u8, size: u64) -> i32;

    fn atexit(callback: extern "C" fn()) -> i32;
    fn malloc(size: usize) -> *mut u8;
    fn free(ptr: *mut u8);
    fn mkdir(path: *const u8, mode: u32) -> i32;
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, buffer: *mut u8, count: usize) -> isize;
    fn write(fd: i32, buffer: *const u8, count: usize) -> isize;
    fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
}

// This tree's musl does not use the Linux values for the O_ flags; see
// //zircon/third_party/ulib/musl/include/fcntl.h.
#[cfg(rust_coverage)]
const O_RDONLY: i32 = 0o0;
#[cfg(rust_coverage)]
const O_WRONLY: i32 = 0o1;
#[cfg(rust_coverage)]
const O_CREAT: i32 = 0x00010000;
#[cfg(rust_coverage)]
const O_EXCL: i32 = 0x00020000;
#[cfg(rust_coverage)]
const O_TRUNC: i32 = 0x00040000;
#[cfg(rust_coverage)]
const SEEK_SET: i32 = 0;
#[cfg(rust_coverage)]
const SEEK_END: i32 = 2;

#[cfg(rust_coverage)]
const PROFILE_DIR: &[u8] = b"/tmp/llvm-profile\0";
#[cfg(rust_coverage)]
const PROFILE_PATH: &[u8] = b"/tmp/llvm-profile/profile.profraw\0";

// How many unmergeable profiles to keep beside the merged one before giving up.
#[cfg(rust_coverage)]
const PROFILE_UNMERGED_MAX: u32 = 64;

#[cfg(rust_coverage)]
static COVERAGE_DUMP_REGISTERED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

// Write this process's coverage profile where `fx coverage` can find it.
//
// A test binary built with -Zpanic_abort_tests runs each #[test] in its own
// process, so a binary would otherwise leave one profile per test, and the only
// way off this target is the serial console. Fold each process's counters into
// the counters of the one before it, using the profile runtime's own merge, so
// the file holds the whole binary's coverage rather than a few hundred separate
// profiles. The merge takes no lock, so `fx coverage` runs the tests with
// --test-threads=1; a profile that will not merge -- one left by a different
// binary, say -- is kept in a numbered file beside the merged one rather than
// dropped, and llvm-profdata merges the set on the host.
//
// A test that fails takes the process down with abort(), so its counters are
// lost. Coverage is measured from the tests that pass.
#[cfg(rust_coverage)]
extern "C" fn dump_coverage_profile() {
    unsafe {
        let size = __llvm_profile_get_size_for_buffer() as usize;
        if size == 0 {
            return;
        }
        let buffer = malloc(size);
        if buffer.is_null() {
            return;
        }

        let mut merged = true;
        let mut previous_size = 0;
        let previous = read_whole_file(PROFILE_PATH.as_ptr(), &mut previous_size);
        if !previous.is_null() {
            merged = __llvm_profile_merge_from_buffer(previous, previous_size as u64) == 0;
            free(previous);
        }

        if __llvm_profile_write_buffer(buffer) == 0 {
            mkdir(PROFILE_DIR.as_ptr(), 0o777);
            if merged {
                write_whole_file(PROFILE_PATH.as_ptr(), buffer, size, false);
            } else {
                let mut path = [0; PROFILE_PATH_MAX];
                let mut index = 1;
                while index <= PROFILE_UNMERGED_MAX {
                    unmerged_profile_path(&mut path, index);
                    if write_whole_file(path.as_ptr(), buffer, size, true) {
                        break;
                    }
                    index += 1;
                }
            }
        }
        free(buffer);
    }
}

#[cfg(rust_coverage)]
const PROFILE_PATH_MAX: usize = 64;

// Format "/tmp/llvm-profile/profile.<index>.profraw" into |path|, NUL
// terminated.
#[cfg(rust_coverage)]
fn unmerged_profile_path(path: &mut [u8; PROFILE_PATH_MAX], index: u32) {
    const PREFIX: &[u8] = b"/tmp/llvm-profile/profile.";
    const SUFFIX: &[u8] = b".profraw\0";

    let mut digits = [0; 10];
    let mut digit_count = 0;
    let mut value = index;
    loop {
        digits[digit_count] = b'0' + (value % 10) as u8;
        digit_count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }

    let mut at = 0;
    for &byte in PREFIX {
        path[at] = byte;
        at += 1;
    }
    while digit_count > 0 {
        digit_count -= 1;
        path[at] = digits[digit_count];
        at += 1;
    }
    for &byte in SUFFIX {
        path[at] = byte;
        at += 1;
    }
}

// Read |path| whole into a malloc'd buffer, or return null if it cannot be read
// in full. The caller frees the buffer.
#[cfg(rust_coverage)]
unsafe fn read_whole_file(path: *const u8, size_out: *mut usize) -> *mut u8 {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return core::ptr::null_mut();
    }
    let size = lseek(fd, 0, SEEK_END);
    if size <= 0 || lseek(fd, 0, SEEK_SET) != 0 {
        close(fd);
        return core::ptr::null_mut();
    }
    let size = size as usize;
    let buffer = malloc(size);
    if buffer.is_null() {
        close(fd);
        return core::ptr::null_mut();
    }
    let mut done = 0;
    while done < size {
        let count = read(fd, buffer.add(done), size - done);
        if count <= 0 {
            break;
        }
        done += count as usize;
    }
    close(fd);
    if done != size {
        free(buffer);
        return core::ptr::null_mut();
    }
    *size_out = size;
    buffer
}

#[cfg(rust_coverage)]
unsafe fn write_whole_file(
    path: *const u8,
    buffer: *const u8,
    size: usize,
    exclusive: bool,
) -> bool {
    let flags = if exclusive {
        O_WRONLY | O_CREAT | O_EXCL
    } else {
        O_WRONLY | O_CREAT | O_TRUNC
    };
    let fd = open(path, flags, 0o644);
    if fd < 0 {
        return false;
    }
    let mut done = 0;
    while done < size {
        let count = write(fd, buffer.add(done), size - done);
        if count <= 0 {
            break;
        }
        done += count as usize;
    }
    close(fd);
    done == size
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
    real_zx_futex_wait(value_ptr, current_value.into_inner() as i32, deadline)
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
