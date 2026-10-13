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

use std::ffi::CString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;

const SHELL: &str = "/bin/busybox";
const READY: &str = "UOS_INIT_READY";
const HVC0_READY: &str = "UOS_HVC0_READY";
const HVC0: &str = "/dev/hvc0";

fn kmsg(line: &str) {
    if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = f.write_all(format!("uos-init: {}\n", line).as_bytes());
    }
}

fn mount(fstype: &str, target: &str) {
    let source = CString::new(fstype).unwrap();
    let target_c = CString::new(target).unwrap();
    // SAFETY: the strings are NUL-terminated and outlive the call; no data
    // argument is passed.
    let ret = unsafe {
        libc::mount(
            source.as_ptr(),
            target_c.as_ptr(),
            source.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        kmsg(&format!(
            "mount {} on {}: {}",
            fstype,
            target,
            std::io::Error::last_os_error()
        ));
    }
}

fn main() {
    kmsg("running");
    mount("proc", "/proc");
    mount("sysfs", "/sys");

    let mut stdout = std::io::stdout();
    match writeln!(stdout, "{}", READY).and_then(|_| stdout.flush()) {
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
