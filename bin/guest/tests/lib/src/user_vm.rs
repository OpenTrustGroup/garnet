// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Runs, types at and ends the user VMs a test starts through
//! `/dev/acrn_hsm`, logs what they print, and names what the crosvm tests
//! give crosvm for them.
//!
//! A user VM is nebula's `uos` vmm, created by a device model in the SOS
//! guest. The device model's exit closes `/dev/acrn_hsm`, which destroys the
//! VM, as crosvm's and ACRN's device models end one. The `uos` vmm runs in the
//! SOS vmm's nested environment, so stopping the SOS guest also ends any user
//! VM still running in it.

use crate::enclosed_guest::EnclosedGuest;
use crate::guest_console::GuestConsole;
use anyhow::{anyhow, Context, Error};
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

/// What `crosvm run` needs to run a user VM under nebula's HSM: the acrn
/// backend, 96 MiB from the guest memory pool, an ITS for MSI-X and no INTx
/// (the HSM raises no level interrupts), no virtio-rng (the tests use only the
/// devices they name), and the REE kernel's need for `8250.nr_uarts`, without
/// which it registers no 8250 driver; `panic=-1` ends a user VM that panics.
const CROSVM_ACRN_ARGS: &[&str] = &[
    "run",
    "--hypervisor",
    "acrn",
    "--mem",
    "96",
    "--irqchip",
    "kernel[allow-vgic-its]",
    "--disable-virtio-intx",
    "--no-rng",
    "--params",
    "8250.nr_uarts=1",
    "--params",
    "panic=-1",
];

/// The shell command that runs crosvm, from `guest`'s test utilities, as the
/// device model of a user VM under nebula's HSM, with `args` (devices, then
/// the kernel) after the arguments every such run takes.
///
/// crosvm puts a terminal on its stdin into raw mode, where ^C would go to
/// the user VM's serial port. Reading the console through a pipe instead, it
/// gets the console's lines as before, and the shell's ^C interrupts it, as
/// [`end_user_vm`] expects.
///
/// dd fills the pipe, not cat (Jira OT-366). busybox's cat copies with
/// sendfile(), and Linux 6.6's splice_file_to_pipe() (fs/splice.c) holds the
/// pipe's mutex while the terminal's read, through copy_splice_read(), waits
/// for the next line (the terminal is not O_NONBLOCK). pipe_read()
/// (fs/pipe.c) takes that mutex first, so epoll reported the pipe readable
/// while crosvm's 8250, which reads its input a byte at a time, slept in
/// read() until the next line: it got one byte per line typed and fell ever
/// further behind, and crosvm's exit blocked the same way in pipe_release().
/// dd copies with read() and write(), which hold no pipe lock while they
/// wait.
pub fn crosvm_run_command(guest: &impl EnclosedGuest, args: &[&str]) -> String {
    let mut argv: Vec<&str> = CROSVM_ACRN_ARGS.to_vec();
    argv.extend_from_slice(args);
    format!("dd 2>/dev/null | {}", guest.test_util_command("crosvm", &argv).join(" "))
}

/// How long a user VM's shell gets to answer the first command typed at it.
const SHELL_ANSWER_TIMEOUT: Duration = Duration::from_secs(180);

/// How long each typing of that command waits for the answer before the
/// command is typed again.
const RETYPE_INTERVAL: Duration = Duration::from_secs(15);

/// A command to type at a user VM's shell, the answer that shows the shell
/// ran it, and the contexts the two ways it can fail are reported under.
pub struct ShellCommand<'a> {
    pub command: &'a str,
    pub answer: &'a str,
    /// The context of a failure to type the command.
    pub typing_context: &'static str,
    /// The context of no answer in time.
    pub waiting_context: &'static str,
}

/// Types `shell_command` at the user VM's shell on `console` until the
/// console prints its answer, and returns what the console printed up to
/// the answer.
///
/// The shell may not be reading yet when the user VM's init prints its
/// marker, so the command is retyped at an interval until a deadline.
pub async fn retype_until_answered(
    console: &mut GuestConsole,
    shell_command: &ShellCommand<'_>,
) -> Result<String, Error> {
    let deadline = Instant::now() + SHELL_ANSWER_TIMEOUT;
    loop {
        console.send_command(shell_command.command).await.context(shell_command.typing_context)?;
        match console.wait_for_marker_with_timeout(shell_command.answer, RETYPE_INTERVAL).await {
            Ok(transcript) => return Ok(transcript),
            Err(err) if Instant::now() >= deadline => {
                return Err(err.context(shell_command.waiting_context))
            }
            Err(_) => {}
        }
    }
}

/// How long a device model gets, once interrupted, to exit and so close
/// `/dev/acrn_hsm`, which destroys its user VM.
const DEVICE_MODEL_EXIT_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the shell is asked again whether the device model has exited.
const SHELL_PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// Ends the user VM that the device model running in the foreground of
/// `console` started: interrupts the device model, whose exit closes
/// `/dev/acrn_hsm` and so destroys the VM, and waits until the guest's shell
/// answers.
///
/// The shell is asked to print a marker no earlier probe could have printed.
/// `GuestConsole::wait_for_shell` would not do: its marker is the same every
/// time, so one left in the console's buffer by a repeated boot-time probe
/// would match at once, while the device model -- and the VM -- were still
/// alive.
///
/// A test that starts a user VM calls this before stopping the guest, so the
/// next one in the same boot can start one again.
pub async fn end_user_vm(console: &mut GuestConsole) -> Result<(), Error> {
    console.send_command("\x03").await.context("interrupting the device model")?;

    let nonce = zx::Time::get_monotonic().into_nanos();
    // printf joins the halves, so the shell's echo of the probe never
    // contains the marker; only the shell running it does.
    let probe = format!("printf '=== USER_VM_ENDED %s ===\\n' {}", nonce);
    let marker = format!("=== USER_VM_ENDED {} ===", nonce);
    let deadline = Instant::now() + DEVICE_MODEL_EXIT_TIMEOUT;
    loop {
        console.send_command(&probe).await.context("asking the shell")?;
        let left = deadline.saturating_duration_since(Instant::now());
        match console
            .wait_for_marker_with_timeout(&marker, std::cmp::min(left, SHELL_PROBE_INTERVAL))
            .await
        {
            Ok(_) => return Ok(()),
            Err(err) if Instant::now() >= deadline => {
                return Err(
                    err.context("the device model never exited, so its user VM was not destroyed")
                )
            }
            Err(_) => {}
        }
    }
}

/// Writes each line of `transcript` to the kernel debug log as
/// "`prefix`: line".
///
/// A test's account of what its guest printed goes there, as CI keeps the
/// kernel debug log with the serial console, and the test harness does not
/// pass a passing test's stdout on.
pub fn log_transcript(prefix: &str, transcript: &str) {
    for line in transcript.lines() {
        debug_write(&format!("{}: {}\n", prefix, line.trim_end()));
    }
}

/// Waits up to `timeout` for `marker` on `console` and logs what the console
/// printed up to it, under `log_prefix` (see [`log_transcript`]); nothing is
/// logged if the marker never comes.
pub async fn wait_and_log(
    console: &mut GuestConsole,
    marker: &str,
    timeout: Duration,
    log_prefix: &str,
) -> Result<String, Error> {
    let printed = console.wait_for_marker_with_timeout(marker, timeout).await;
    log_transcript(log_prefix, printed.as_deref().unwrap_or(""));
    printed
}

/// `fuchsia_syslog::debug_write`, which this library does not depend on.
fn debug_write(line: &str) {
    // SAFETY: the buffer is `line`'s bytes, which outlive the call.
    unsafe {
        zx::sys::zx_debug_write(line.as_ptr(), line.len());
    }
}

/// The REE kernel the crosvm tests boot their user VMs from, on the guest's
/// test-utility disk.
pub const UOS_KERNEL: &str = "/test_utils/uos_Image";

/// crosvm's 8250 as the user VM kernel's earlycon and console, fed by
/// crosvm's stdin.
pub const UART_CONSOLE: &str = "type=stdout,hardware=serial,num=1,earlycon,console,stdin";

/// The user VM's initramfs, whose /init is uos_init, on the guest's
/// test-utility disk.
pub const UOS_INITRD: &str = "/test_utils/uos_initramfs.cpio.gz";

/// The user VM kernel's line as it hands over to the initramfs's /init.
pub const INIT_STARTED: &str = "Run /init as init process";

/// How long the user VM kernel gets to boot as far as [`INIT_STARTED`].
pub const INIT_STARTED_TIMEOUT: Duration = Duration::from_secs(600);

/// Waits for the user VM kernel to start /init, logging the kernel's lines
/// under `log_prefix` first, so that they are kept whatever init does; returns
/// what the console printed.
pub async fn wait_for_uos_init(
    console: &mut GuestConsole,
    log_prefix: &str,
) -> Result<String, Error> {
    wait_and_log(console, INIT_STARTED, INIT_STARTED_TIMEOUT, log_prefix)
        .await
        .context("waiting for the user VM kernel to start init")
}

/// crosvm's 8250 as the user VM kernel's earlycon only, with no input.
pub const UART_EARLYCON: &str = "type=stdout,hardware=serial,num=1,earlycon";

/// A virtio-pci console, the user VM kernel's console and its shell's, fed by
/// crosvm's stdin.
pub const VIRTIO_CONSOLE: &str = "type=stdout,hardware=virtio-console,num=1,console,stdin";

/// What uos_init prints on hvc0 before it starts the shell there.
pub const HVC0_READY: &str = "UOS_HVC0_READY";

/// How long uos_init gets, once started, to print [`HVC0_READY`].
pub const HVC0_READY_TIMEOUT: Duration = Duration::from_secs(120);

/// Waits for uos_init's [`HVC0_READY`], logging what came before it under
/// `log_prefix`; returns what the console printed.
pub async fn wait_for_uos_hvc0(
    console: &mut GuestConsole,
    log_prefix: &str,
) -> Result<String, Error> {
    wait_and_log(console, HVC0_READY, HVC0_READY_TIMEOUT, log_prefix)
        .await
        .context("waiting for the user VM's init on hvc0")
}

/// How long the guest gets to make a disk image.
pub const DISK_IMAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// What the shell prints once [`make_disk_image`]'s image is made.
const DISK_MADE: &str = "UOS_DISK_21";

/// Makes a blank 16 MiB disk image at `path` in the guest, for crosvm to
/// give a user VM.
pub async fn make_disk_image(console: &mut GuestConsole, path: &str) -> Result<(), Error> {
    let command =
        format!("dd if=/dev/zero of={} bs=1M count=16 2>/dev/null; echo UOS_DISK_$((3*7))", path);
    console.send_command(&command).await.context("make the disk image")?;
    console
        .wait_for_marker_with_timeout(DISK_MADE, DISK_IMAGE_TIMEOUT)
        .await
        .context("waiting for the disk image")?;
    Ok(())
}
