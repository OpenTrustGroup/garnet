// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! PID 1 of the user VM (UOS) crosvm boots under nebula (Jira OT-279).
//!
//! It is static, so it runs whatever state the initramfs's dynamic
//! libraries are in (an initramfs too big for the UOS's memory unpacks only
//! partly), and it reports to /dev/kmsg as well as to the console:
//! the kernel writes /dev/kmsg lines out by polling the UART, while the
//! console's tty output waits on the UART's interrupt, which is part of
//! what the test checks. Once up it prints the marker the test waits for
//! and keeps a busybox shell running, restarting it if it exits, since PID
//! 1 must not. The shell runs on the console, or on hvc0 when crosvm gives
//! the user VM a virtio console (Jira OT-280); hvc0 then gets a marker of
//! its own.
//!
//! With `uos.root=/dev/vda` on the kernel command line it first moves the
//! root filesystem onto crosvm's virtio disk (Jira OT-281): it formats the
//! disk as ext2 if it holds no filesystem, copies the initramfs onto it if
//! it holds no /init, and switches root to it. The /init it then starts is
//! its own copy on the disk, which finds the root there already, prints a
//! marker saying so and carries on as above.
//!
//! Run from the shell with a first argument, it is a benchmark instead of an
//! init (Jira OT-283), since it is the one program of ours the initramfs
//! carries:
//!
//! * `/init mmio-bench PATH OFFSET N` maps PATH (a PCI `resourceN` file, as
//!   the kernel has no /dev/mem) and reads the 32-bit register at OFFSET N
//!   times, timestamping each read; the gaps between reads are MMIO round
//!   trips through nebula, the HSM and crosvm.
//! * `/init blk-bench MIB BLOCK_KIB` writes MIB MiB to the raw virtio disk
//!   and syncs it, drops the page cache, and reads it back, timing both.

use std::ffi::CString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const SHELL: &str = "/bin/busybox";
const READY: &str = "UOS_INIT_READY";
const HVC0_READY: &str = "UOS_HVC0_READY";
const HVC0: &str = "/dev/hvc0";
const ROOT_ARG: &str = "uos.root=/dev/vda";
const DISK: &str = "/dev/vda";
const NEW_ROOT: &str = "/newroot";
const ROOT_READY: &str = "UOS_ROOT_VDA";
// The ext2 superblock starts 1024 bytes in; its magic is 56 bytes into it.
const EXT2_MAGIC_OFFSET: u64 = 1024 + 56;
const EXT2_MAGIC: [u8; 2] = [0x53, 0xef];

// How long find_hvc0 waits for the hvc0 tty: 50 looks, 100 ms apart.
const HVC0_POLLS: u32 = 50;
const HVC0_POLL_INTERVAL: Duration = Duration::from_millis(100);
// Slow enough not to bury the console log if the shell keeps dying.
const SHELL_RESTART_DELAY: Duration = Duration::from_secs(5);

const PAGE_SIZE: usize = 4096;
// mmio_bench's register: 32 bits.
const REGISTER_SIZE: usize = 4;
// The untimed reads mmio_bench makes before it times any (a warm-up).
const MMIO_WARMUP_READS: usize = 100;

const NANOS_PER_MICRO: u64 = 1000;
const MILLIS_PER_SECOND: f64 = 1e3;
const BYTES_PER_KIB: usize = 1024;
const KIB_PER_MIB: usize = 1024;
const BYTES_PER_MIB: usize = BYTES_PER_KIB * KIB_PER_MIB;
const BYTES_PER_MB: f64 = 1e6;

// The period of blk_bench's fill pattern: a prime, so the pattern does not
// repeat at a power-of-two offset such as a sector or a block.
const FILL_PATTERN_PERIOD: usize = 251;
// Written to /proc/sys/vm/drop_caches: free the page cache and the
// reclaimable slab objects (Linux's Documentation/admin-guide/sysctl/vm.rst).
const DROP_ALL_CACHES: &str = "3\n";

fn kmsg(line: &str) {
    if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(format!("uos-init: {}\n", line).as_bytes());
    }
}

fn mount(fstype: &str, target: &str) {
    mount_from(fstype, fstype, target);
}

fn mount_from(source: &str, fstype: &str, target: &str) -> bool {
    let source_c = CString::new(source).unwrap();
    let fstype_c = CString::new(fstype).unwrap();
    let target_c = CString::new(target).unwrap();
    // SAFETY: the strings are NUL-terminated and outlive the call; no data
    // argument is passed.
    let ret = unsafe {
        libc::mount(source_c.as_ptr(), target_c.as_ptr(), fstype_c.as_ptr(), 0, std::ptr::null())
    };
    if ret != 0 {
        kmsg(&format!("mount {} on {}: {}", source, target, std::io::Error::last_os_error()));
    }
    ret == 0
}

fn umount(target: &str) {
    let target_c = CString::new(target).unwrap();
    // SAFETY: the string is NUL-terminated and outlives the call.
    if unsafe { libc::umount(target_c.as_ptr()) } != 0 {
        kmsg(&format!("umount {}: {}", target, std::io::Error::last_os_error()));
    }
}

fn busybox(args: &[&str]) -> bool {
    match Command::new(SHELL).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status() {
        Ok(status) if status.success() => true,
        Ok(status) => {
            kmsg(&format!("busybox {}: {}", args.join(" "), status));
            false
        }
        Err(e) => {
            kmsg(&format!("busybox {}: {}", args.join(" "), e));
            false
        }
    }
}

// Prints `marker` on the console, flushed so that the test sees it at once.
fn print_marker(marker: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{}", marker).and_then(|_| stdout.flush())
}

fn root_on_disk_asked() -> bool {
    fs::read_to_string("/proc/cmdline")
        .map(|cmdline| cmdline.split_whitespace().any(|arg| arg == ROOT_ARG))
        .unwrap_or(false)
}

// Moves the root filesystem onto the virtio disk, or, running from the disk
// already, says so.
fn ensure_root_on_disk() {
    if !root_is_disk() {
        switch_to_disk();
        return;
    }
    kmsg("root is /dev/vda");
    let _ = print_marker(ROOT_READY);
}

// Whether the root filesystem is the virtio disk already, which it is once
// this runs as the copy of itself that the switch started.
fn root_is_disk() -> bool {
    let disk_as_root = format!("{} / ", DISK);
    fs::read_to_string("/proc/mounts")
        .map(|mounts| mounts.lines().any(|l| l.starts_with(&disk_as_root)))
        .unwrap_or(false)
}

// The kernel has no devtmpfs, so the disk's node is made from its sysfs
// device number.
fn make_disk_node() -> bool {
    let dev = match fs::read_to_string("/sys/block/vda/dev") {
        Ok(dev) => dev,
        Err(e) => {
            kmsg(&format!("no virtio disk: {}", e));
            return false;
        }
    };
    let mut numbers = dev.trim().split(':').map(|n| n.parse::<u32>());
    let (major, minor) = match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor),
        _ => {
            kmsg(&format!("bad device number {:?}", dev));
            return false;
        }
    };
    let path = CString::new(DISK).unwrap();
    // SAFETY: the path is NUL-terminated and outlives the call.
    let ret =
        unsafe { libc::mknod(path.as_ptr(), libc::S_IFBLK | 0o600, libc::makedev(major, minor)) };
    if ret != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
        kmsg(&format!("mknod {}: {}", DISK, std::io::Error::last_os_error()));
        return false;
    }
    true
}

fn disk_has_ext2() -> bool {
    let mut magic = [0u8; 2];
    File::open(DISK)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(EXT2_MAGIC_OFFSET))?;
            f.read_exact(&mut magic)
        })
        .map(|_| magic == EXT2_MAGIC)
        .unwrap_or(false)
}

// Moves the root filesystem onto the virtio disk and starts /init there.
// Returns only if that fails, leaving the initramfs as the root.
fn switch_to_disk() {
    if !make_disk_node() {
        return;
    }
    if !disk_has_ext2() {
        kmsg("formatting /dev/vda as ext2");
        if !busybox(&["mke2fs", DISK]) {
            return;
        }
    }
    if fs::create_dir_all(NEW_ROOT).is_err() || !mount_from(DISK, "ext2", NEW_ROOT) {
        return;
    }
    if !Path::new(NEW_ROOT).join("init").exists() {
        kmsg("copying the initramfs onto /dev/vda");
        if !busybox(&["cp", "-a", "/init", "/bin", "/lib", "/lib64", "/dev", NEW_ROOT]) {
            umount(NEW_ROOT);
            return;
        }
        for dir in ["proc", "sys"] {
            let _ = fs::create_dir_all(Path::new(NEW_ROOT).join(dir));
        }
    }
    kmsg("switching root to /dev/vda");
    umount("/proc");
    umount("/sys");
    // switch_root runs as PID 1 in this process's place, empties the
    // initramfs and starts the disk's /init.
    let error = Command::new(SHELL).args(["switch_root", NEW_ROOT, "/init"]).exec();
    kmsg(&format!("switch_root: {}", error));
    mount("proc", "/proc");
    mount("sysfs", "/sys");
}

// The gaps between successive reads, summarised in the same form as
// hsm_probe's timed mode so the two read alike.
fn report_gaps(marker: &str, read_times: &[Instant]) {
    let mut gaps: Vec<u64> =
        read_times.windows(2).map(|w| w[1].duration_since(w[0]).as_nanos() as u64).collect();
    let total: u64 = gaps.iter().sum();
    gaps.sort_unstable();
    let percentile = |p: usize| gaps[(gaps.len() - 1) * p / 100];
    println!(
        "{} n={} gaps={} total_us={} mean_ns={} p50_ns={} p99_ns={} min_ns={} max_ns={}",
        marker,
        read_times.len(),
        gaps.len(),
        total / NANOS_PER_MICRO,
        total / gaps.len() as u64,
        percentile(50),
        percentile(99),
        gaps[0],
        gaps[gaps.len() - 1]
    );
}

fn mmio_bench(path: &str, offset: usize, count: usize) -> Result<(), String> {
    if count < 2 || offset % REGISTER_SIZE != 0 || offset >= PAGE_SIZE {
        return Err("needs N >= 2 and a 4-byte-aligned OFFSET in the first page".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("open {}: {}", path, e))?;
    let page = map_first_page(&file, path)?;
    let register = (page as *const u8).wrapping_add(offset) as *const u32;
    // SAFETY: register lies aligned inside the page mapped above (offset is
    // checked to be below PAGE_SIZE and a multiple of REGISTER_SIZE), which
    // stays mapped until unmap_page below.
    let read_times = unsafe { time_reads(register, count) };
    unmap_page(page, path)?;
    report_gaps("UOS_MMIO_BENCH", &read_times);
    Ok(())
}

// Maps the first page of `file`, at `path`, shared and read-only.
fn map_first_page(file: &File, path: &str) -> Result<*mut libc::c_void, String> {
    // SAFETY: mmap takes no Rust references: it maps one fresh page of the
    // file, shared and read-only, at an address the kernel chooses.
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE_SIZE,
            libc::PROT_READ,
            libc::MAP_SHARED,
            std::os::unix::io::AsRawFd::as_raw_fd(file),
            0,
        )
    };
    if page == libc::MAP_FAILED {
        return Err(format!("mmap {}: {}", path, std::io::Error::last_os_error()));
    }
    Ok(page)
}

fn unmap_page(page: *mut libc::c_void, path: &str) -> Result<(), String> {
    // SAFETY: page is a mapping map_first_page made, of PAGE_SIZE bytes, and
    // nothing reads through it after this.
    if unsafe { libc::munmap(page, PAGE_SIZE) } != 0 {
        return Err(format!("munmap {}: {}", path, std::io::Error::last_os_error()));
    }
    Ok(())
}

// Reads `register` MMIO_WARMUP_READS times untimed, then `count` times,
// and returns when each of those reads came back.
//
// # Safety
//
// `register` must be aligned and inside a mapping that lives for the call.
unsafe fn time_reads(register: *const u32, count: usize) -> Vec<Instant> {
    let read = || {
        // SAFETY: as the caller promises; volatile, because each read is a
        // device access crosvm serves.
        unsafe { std::ptr::read_volatile(register) }
    };
    for _ in 0..MMIO_WARMUP_READS {
        read();
    }
    let mut read_times = Vec::with_capacity(count);
    for _ in 0..count {
        read();
        read_times.push(Instant::now());
    }
    read_times
}

fn blk_bench(mib: usize, block_kib: usize) -> Result<(), String> {
    if mib == 0 || block_kib == 0 || (mib * KIB_PER_MIB) % block_kib != 0 {
        return Err("needs MIB > 0 and a BLOCK_KIB that divides it".into());
    }
    if !make_disk_node() {
        return Err(format!("no {}", DISK));
    }
    let block = fill_pattern(block_kib * BYTES_PER_KIB);
    let blocks = mib * KIB_PER_MIB / block_kib;
    let bytes = mib * BYTES_PER_MIB;
    let megabytes_per_second = |seconds: f64| bytes as f64 / seconds / BYTES_PER_MB;

    let write_seconds = time_disk_write(&block, blocks)?;
    drop_caches()?;
    let mut disk = File::open(DISK).map_err(|e| format!("open {}: {}", DISK, e))?;
    let read_seconds = time_disk_read(&mut disk, &block, blocks)?;
    println!(
        "UOS_BLK_BENCH bytes={} block={} write_ms={:.1} write_MBps={:.2} read_ms={:.1} read_MBps={:.2}",
        bytes,
        block.len(),
        write_seconds * MILLIS_PER_SECOND,
        megabytes_per_second(write_seconds),
        read_seconds * MILLIS_PER_SECOND,
        megabytes_per_second(read_seconds)
    );
    Ok(())
}

fn fill_pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % FILL_PATTERN_PERIOD) as u8).collect()
}

// Writes `block` `blocks` times to the start of the disk and syncs it;
// returns how long that took, in seconds.
fn time_disk_write(block: &[u8], blocks: usize) -> Result<f64, String> {
    let mut disk =
        OpenOptions::new().write(true).open(DISK).map_err(|e| format!("open {}: {}", DISK, e))?;
    let start = Instant::now();
    for _ in 0..blocks {
        disk.write_all(block).map_err(|e| format!("write: {}", e))?;
    }
    disk.sync_data().map_err(|e| format!("fdatasync: {}", e))?;
    Ok(start.elapsed().as_secs_f64())
}

// Syncs and drops the page cache, so that the disk is read from the device.
fn drop_caches() -> Result<(), String> {
    // SAFETY: sync takes no arguments.
    unsafe { libc::sync() };
    fs::write("/proc/sys/vm/drop_caches", DROP_ALL_CACHES)
        .map_err(|e| format!("drop_caches: {}", e))
}

// Reads `blocks` blocks back from `disk`, checking that the first is
// `block`; returns how long that took, in seconds.
fn time_disk_read(disk: &mut File, block: &[u8], blocks: usize) -> Result<f64, String> {
    let mut read_back = vec![0u8; block.len()];
    let start = Instant::now();
    for i in 0..blocks {
        disk.read_exact(&mut read_back).map_err(|e| format!("read: {}", e))?;
        if i == 0 && read_back != block {
            return Err("the first block read back differs from what was written".into());
        }
    }
    Ok(start.elapsed().as_secs_f64())
}

// A hexadecimal register offset, with or without "0x". One that does not
// parse is usize::MAX, which mmio_bench refuses as outside the first page.
fn parse_hex_offset(text: &str) -> usize {
    usize::from_str_radix(text.trim_start_matches("0x"), 16).unwrap_or(usize::MAX)
}

// Runs a benchmark when the shell starts /init with arguments; PID 1 gets
// none from the kernel.
fn bench(args: &[String]) -> Option<i32> {
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
    let result = match arg(1) {
        "mmio-bench" => {
            // /init mmio-bench PATH OFFSET N
            let resource_path = arg(2);
            let register_offset = parse_hex_offset(arg(3));
            let read_count = arg(4).parse().unwrap_or(0);
            mmio_bench(resource_path, register_offset, read_count)
        }
        "blk-bench" => {
            // /init blk-bench MIB BLOCK_KIB
            let total_mib = arg(2).parse().unwrap_or(0);
            let block_kib = arg(3).parse().unwrap_or(0);
            blk_bench(total_mib, block_kib)
        }
        _ => return None,
    };
    Some(match result {
        Ok(()) => 0,
        Err(e) => {
            println!("UOS_BENCH_FAILED {}", e);
            1
        }
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = bench(&args) {
        std::process::exit(code);
    }
    kmsg("running");
    mount("proc", "/proc");
    mount("sysfs", "/sys");

    if root_on_disk_asked() {
        ensure_root_on_disk();
    }

    match print_marker(READY) {
        Ok(()) => kmsg("ready"),
        Err(e) => kmsg(&format!("ready, but the console write failed: {}", e)),
    }
    let hvc0 = find_hvc0();
    if let Some(hvc0) = &hvc0 {
        print_hvc0_ready(hvc0);
    }
    loop {
        match shell_command(hvc0.as_ref()).status() {
            Ok(status) => kmsg(&format!("shell exited: {}", status)),
            Err(e) => kmsg(&format!("cannot start the shell: {}", e)),
        }
        thread::sleep(SHELL_RESTART_DELAY);
    }
}

// hvc0, if the kernel registered a virtio console. Its PCI probe runs
// before init, but the tty may follow shortly, so wait a little for it.
fn find_hvc0() -> Option<File> {
    for _ in 0..HVC0_POLLS {
        if Path::new("/sys/class/tty/hvc0").exists() {
            return open_hvc0();
        }
        thread::sleep(HVC0_POLL_INTERVAL);
    }
    None
}

fn open_hvc0() -> Option<File> {
    match OpenOptions::new().read(true).write(true).open(HVC0) {
        Ok(hvc0) => Some(hvc0),
        Err(e) => {
            kmsg(&format!("open {}: {}", HVC0, e));
            None
        }
    }
}

fn print_hvc0_ready(hvc0: &File) {
    match hvc0.try_clone().and_then(|mut f| writeln!(f, "{}", HVC0_READY)) {
        Ok(()) => kmsg("shell on hvc0"),
        Err(e) => kmsg(&format!("hvc0 marker: {}", e)),
    }
}

// The busybox shell, on hvc0 when there is one.
fn shell_command(hvc0: Option<&File>) -> Command {
    let mut shell = Command::new(SHELL);
    shell.arg("sh").env("PATH", "/bin");
    let hvc0 = match hvc0 {
        Some(hvc0) => hvc0,
        None => return shell,
    };
    match (hvc0.try_clone(), hvc0.try_clone(), hvc0.try_clone()) {
        (Ok(stdin), Ok(stdout), Ok(stderr)) => {
            shell.stdin(Stdio::from(stdin)).stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
        }
        _ => kmsg("cannot share hvc0; shell stays on the console"),
    }
    shell
}
