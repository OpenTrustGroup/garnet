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
//! and keeps a busybox shell running on the console, restarting it if it
//! exits, since PID 1 must not.

use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::Command;
use std::thread;
use std::time::Duration;

const SHELL: &str = "/bin/busybox";
const READY: &str = "UOS_INIT_READY";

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
    loop {
        match Command::new(SHELL).arg("sh").env("PATH", "/bin").status() {
            Ok(status) => kmsg(&format!("shell exited: {}", status)),
            Err(e) => kmsg(&format!("cannot start the shell: {}", e)),
        }
        // Slow enough not to bury the console log if the shell keeps dying.
        thread::sleep(Duration::from_secs(5));
    }
}
