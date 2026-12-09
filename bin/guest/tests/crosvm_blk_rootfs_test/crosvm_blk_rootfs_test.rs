// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: crosvm boots a Linux user VM (UOS) through
//! nebula's `/dev/acrn_hsm` whose root filesystem is on a virtio-pci disk,
//! and a file written there reads back from the disk (Jira OT-281).
//!
//! The tbox guest plays the SOS under venus-ci. The test makes a blank disk
//! image in tbox's /tmp and runs `crosvm run --hypervisor acrn` with a
//! virtio console and a virtio-blk disk on it in the foreground of tbox's
//! console. The UOS's init formats
//! the disk, copies itself onto it and switches root to it, then runs a
//! shell on hvc0. The file is read back after the page cache is dropped, so
//! the answer comes from the disk.
//!
//! The devices' queue notifies are doorbells: crosvm's acrn backend makes
//! each device's notify page a bell trap before the UOS starts, and assigns
//! an HSM ioeventfd for each queue's notify register when the device is
//! activated, so that the HSM signals the device's event for a notify
//! without a synchronous ioreq. A write the ioeventfd does not take -- one
//! that comes before its ioeventfd is assigned -- crosvm drains from the
//! HSM's list and writes to the device. crosvm logs each doorbell, each
//! drained write, and what must not happen: a synchronous ioreq on a
//! doorbell page, a doorbell write it dropped or could not deliver, a
//! refused batch, a doorbell nebula did not make, a notify register on no
//! doorbell page. The test requires doorbells, and that every notify, from
//! the boot to the file's write, sync and read back, went through the HSM's
//! ioeventfds or crosvm's drain (spec E16.12): none synchronous, none lost.
//! A notify the guest makes while its device comes up is no exception: its
//! page is a bell already, so it can never be a synchronous ioreq that the
//! HSM hands to an ioeventfd assigned meanwhile, which hung the vCPU for
//! good when the bells were made at activation.
//!
//! crosvm holds the UOS until interrupted. The test then ends it with
//! `guest_test::end_user_vm`, which interrupts crosvm, whose exit destroys
//! the UOS, before it stops the tbox guest; so the next test in the same
//! boot can start a user VM again.

use anyhow::{anyhow, bail, Context, Error};
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_syslog as syslog;
use guest_test::{
    crosvm_run_command, end_user_vm, GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest,
};
use std::time::{Duration, Instant};

const KERNEL: &str = "/test_utils/uos_Image";
const INITRD: &str = "/test_utils/uos_initramfs.cpio.gz";
// A blank image in tbox's writable /tmp; 16 MiB holds the initramfs's tree.
const DISK: &str = "/tmp/uos_root.img";
const MAKE_DISK: &str =
    "dd if=/dev/zero of=/tmp/uos_root.img bs=1M count=16 2>/dev/null; echo UOS_DISK_$((3*7))";
const DISK_MADE: &str = "UOS_DISK_21";
// The kernel's line as it hands over to the initramfs's /init.
const INIT_STARTED: &str = "Run /init as init process";
// Printed by uos_init once it runs from the disk, then on hvc0.
const ROOT_READY: &str = "UOS_ROOT_VDA";
const HVC0_READY: &str = "UOS_HVC0_READY";
// crosvm's 8250 for the kernel's earlycon, with no input, a virtio-pci
// console fed by crosvm's stdin, and the disk.
const UART: &str = "type=stdout,hardware=serial,num=1,earlycon";
const VIRTIO_CONSOLE: &str = "type=stdout,hardware=virtio-console,num=1,console,stdin";
// crosvm's line for each queue notify register it makes a doorbell.
const DOORBELL: &str = "acrn: doorbell 0x";
// crosvm's line for a doorbell write it drained from the HSM's list and
// wrote to the device: allowed (spec E16.12), counted.
const DRAINED: &str = " drained";
// crosvm's lines for a notify that went neither through an HSM ioeventfd
// nor through the drain: a synchronous ioreq on a doorbell page, a doorbell
// write it dropped (a bad access, or on no doorbell) or no device took, a
// batch it refused, a doorbell nebula did not make, and a notify register
// it found on no doorbell page.
const NOT_DOORBELL: [&str; 6] = [
    "on doorbell page",
    " dropped",
    ": no device",
    "async ioreq batch count",
    "ADD_MMIO_MAPPING doorbell",
    "on no doorbell page",
];
const COMMAND: &str = "echo UOS_BLK_$((6*7)) > /blk_check; sync; \
                       echo 3 > /proc/sys/vm/drop_caches; cat /blk_check";
const ANSWER: &str = "UOS_BLK_42";
const MOUNTS_COMMAND: &str = "grep ' / ' /proc/mounts; echo UOS_MOUNTS_$((2+2))";
const MOUNTS_DONE: &str = "UOS_MOUNTS_4";
const ROOT_MOUNT: &str = "/dev/vda / ext";
// The shell may not be reading yet when /init prints its marker, so the
// command is retyped until it is answered.
const RETRY: Duration = Duration::from_secs(15);

fn log_transcript(transcript: &str) {
    // The test harness drops a passing test's stdout, so the transcript goes
    // to the kernel debug log, which CI keeps with the serial console.
    for line in transcript.lines() {
        syslog::debug_write(&format!("crosvm_blk_rootfs_test: guest: {}\n", line.trim_end()));
    }
}

async fn crosvm_blk_rootfs(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .context("guest console served by the vmm")?;
    console
        .wait_for_shell(Duration::from_secs(180))
        .await
        .context("guest never reached its shell")?;
    console.send_command(MAKE_DISK).await.context("make the disk image")?;
    console
        .wait_for_marker_with_timeout(DISK_MADE, Duration::from_secs(60))
        .await
        .context("waiting for the disk image")?;

    let block = format!("path={}", DISK);
    let command = crosvm_run_command(
        guest,
        &[
            "--serial",
            UART,
            "--serial",
            VIRTIO_CONSOLE,
            "--block",
            &block,
            "--params",
            "uos.root=/dev/vda",
            "--initrd",
            INITRD,
            KERNEL,
        ],
    );
    console.send_command(&command).await.context("send crosvm run over console")?;

    // From here on a user VM exists. End it whether or not the checks
    // pass, so that the next test in the same boot can start one.
    let checked = check_user_vm(&mut console).await;
    let ended = end_user_vm(&mut console).await.context("ending crosvm's user VM");
    checked.and(ended)
}

/// The checks made while crosvm runs the user VM.
async fn check_user_vm(console: &mut GuestConsole) -> Result<(), Error> {
    // The kernel's own log first, so that it is kept whatever init does.
    let kernel = console
        .wait_for_marker_with_timeout(INIT_STARTED, Duration::from_secs(600))
        .await;
    log_transcript(kernel.as_deref().unwrap_or(""));
    let kernel = kernel.context("waiting for the user VM kernel to start init")?;
    let root = console.wait_for_marker_with_timeout(ROOT_READY, Duration::from_secs(180)).await;
    log_transcript(root.as_deref().unwrap_or(""));
    let root = root.context("waiting for the user VM's root on /dev/vda")?;
    let boot = console.wait_for_marker_with_timeout(HVC0_READY, Duration::from_secs(120)).await;
    log_transcript(boot.as_deref().unwrap_or(""));
    let boot = boot.context("waiting for the user VM's init on hvc0")?;

    let boot_log = format!("{}{}{}", kernel, root, boot);
    let doorbells = boot_log.matches(DOORBELL).count();
    if doorbells == 0 {
        bail!("crosvm made no doorbell for a queue notify");
    }

    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        console.send_command(COMMAND).await.context("type a command at hvc0")?;
        match console.wait_for_marker_with_timeout(ANSWER, RETRY).await {
            Ok(transcript) => {
                log_transcript(&transcript);
                seen.push_str(&transcript);
                break;
            }
            Err(err) if Instant::now() >= deadline => {
                return Err(err).context("waiting for the file read back from the disk");
            }
            Err(_) => {}
        }
    }

    console.send_command(MOUNTS_COMMAND).await.context("ask for the root mount")?;
    let mounts = console
        .wait_for_marker_with_timeout(MOUNTS_DONE, Duration::from_secs(60))
        .await
        .context("waiting for /proc/mounts")?;
    log_transcript(&mounts);
    seen.push_str(&mounts);
    if !mounts.contains(ROOT_MOUNT) {
        bail!("the user VM's root is not /dev/vda");
    }
    // From the boot to the disk's write, sync and read back, every notify
    // went through the HSM's ioeventfds or crosvm's drain.
    let crosvm_log = format!("{}{}", boot_log, seen);
    if let Some(line) = crosvm_log
        .lines()
        .find(|l| NOT_DOORBELL.iter().any(|m| l.contains(m)))
    {
        bail!("a queue notify was not a doorbell write: {}", line.trim_end());
    }
    let drained = crosvm_log.lines().filter(|l| l.contains(DRAINED)).count();
    syslog::debug_write(&format!(
        "crosvm_blk_rootfs_test: guest: {} from /dev/vda, {} doorbells, \
         every notify through an HSM ioeventfd or drained ({} drained)\n",
        ANSWER, doorbells, drained
    ));
    Ok(())
}

async fn run_crosvm_blk_rootfs(backend: GuestBackendKind) -> Result<(), Error> {
    let guest = LinuxGuest::new();
    let mut instance = GuestInstance::start_with(backend, &guest)
        .on_timeout(Duration::from_secs(90), || Err(anyhow!("timed out awaiting the guest")))
        .await?;

    let result = crosvm_blk_rootfs(&guest, &mut instance).await.map_err(|err| anyhow!("{:?}", err));

    // The user VM was ended above, whether or not its checks passed;
    // stopping the SOS guest also ends any uos vmm left behind.
    instance.stop().await.context("stopping the guest")?;
    result?;
    log::info!("crosvm_blk_rootfs_test: the user VM's root on virtio-blk kept a file");
    Ok(())
}

#[test]
fn crosvm_user_vm_root_on_virtio_blk() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_crosvm_blk_rootfs)
            .await
            .unwrap_or_else(|err| panic!("crosvm blk rootfs: {:#}", err));
    });
}
