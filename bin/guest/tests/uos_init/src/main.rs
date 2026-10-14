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

fn main() {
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

// How long find_hvc0 waits for the hvc0 tty: 50 looks, 100 ms apart.
const HVC0_POLLS: u32 = 50;
const HVC0_POLL_INTERVAL: Duration = Duration::from_millis(100);
// Slow enough not to bury the console log if the shell keeps dying.
const SHELL_RESTART_DELAY: Duration = Duration::from_secs(5);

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
