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

use anyhow::{bail, Context, Error};
use fuchsia_async as fasync;
use fuchsia_syslog as syslog;
use guest_test::guest_session::{console_at_shell, with_linux_guest};
use guest_test::user_vm::{
    make_disk_image, wait_for_uos_hvc0, wait_for_uos_init, UART_EARLYCON, UOS_INITRD, UOS_KERNEL,
    VIRTIO_CONSOLE,
};
use guest_test::{
    crosvm_run_command, end_user_vm, log_transcript, retype_until_answered, wait_and_log,
    GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest, ShellCommand,
};
use std::time::Duration;

// A blank image in tbox's writable /tmp; 16 MiB holds the initramfs's tree.
const DISK: &str = "/tmp/uos_root.img";
// Printed by uos_init once it runs from the disk.
const ROOT_READY: &str = "UOS_ROOT_VDA";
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

// What the user VM's lines are logged under.
const LOG_PREFIX: &str = "crosvm_blk_rootfs_test: guest";

const ROOT_READY_TIMEOUT: Duration = Duration::from_secs(180);
const MOUNTS_TIMEOUT: Duration = Duration::from_secs(60);

async fn crosvm_blk_rootfs(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;
    make_disk_image(&mut console, DISK).await?;

    // crosvm's 8250 for the kernel's earlycon, a virtio-pci console for the
    // kernel and the shell, and the disk.
    let block = format!("path={}", DISK);
    let command = crosvm_run_command(
        guest,
        &[
            "--serial",
            UART_EARLYCON,
            "--serial",
            VIRTIO_CONSOLE,
            "--block",
            &block,
            "--params",
            "uos.root=/dev/vda",
            "--initrd",
            UOS_INITRD,
            UOS_KERNEL,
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
    let boot_log = wait_for_boot(console).await?;
    let doorbells = boot_log.matches(DOORBELL).count();
    if doorbells == 0 {
        bail!("crosvm made no doorbell for a queue notify");
    }

    let blk_check = ShellCommand {
        command: COMMAND,
        answer: ANSWER,
        typing_context: "type a command at hvc0",
        waiting_context: "waiting for the file read back from the disk",
    };
    let read_back = retype_until_answered(console, &blk_check).await?;
    log_transcript(LOG_PREFIX, &read_back);
    let mounts = read_mounts(console).await?;
    if !mounts.contains(ROOT_MOUNT) {
        bail!("the user VM's root is not /dev/vda");
    }
    // From the boot to the disk's write, sync and read back, every notify
    // went through the HSM's ioeventfds or crosvm's drain.
    let crosvm_log = format!("{}{}{}", boot_log, read_back, mounts);
    if let Some(line) = find_notify_not_through_doorbell(&crosvm_log) {
        bail!("a queue notify was not a doorbell write: {}", line.trim_end());
    }
    let drained = crosvm_log.lines().filter(|l| l.contains(DRAINED)).count();
    log_transcript(
        LOG_PREFIX,
        &format!(
            "{} from /dev/vda, {} doorbells, \
             every notify through an HSM ioeventfd or drained ({} drained)",
            ANSWER, doorbells, drained
        ),
    );
    Ok(())
}

/// Waits for the user VM's kernel to start init, for init to run from the
/// disk and for its shell on hvc0, and returns what the console printed.
async fn wait_for_boot(console: &mut GuestConsole) -> Result<String, Error> {
    let kernel = wait_for_uos_init(console, LOG_PREFIX).await?;
    let root = wait_and_log(console, ROOT_READY, ROOT_READY_TIMEOUT, LOG_PREFIX)
        .await
        .context("waiting for the user VM's root on /dev/vda")?;
    let boot = wait_for_uos_hvc0(console, LOG_PREFIX).await?;
    Ok(format!("{}{}{}", kernel, root, boot))
}

/// Asks the user VM for its root mount and returns the answer, logged.
async fn read_mounts(console: &mut GuestConsole) -> Result<String, Error> {
    console.send_command(MOUNTS_COMMAND).await.context("ask for the root mount")?;
    let mounts = console
        .wait_for_marker_with_timeout(MOUNTS_DONE, MOUNTS_TIMEOUT)
        .await
        .context("waiting for /proc/mounts")?;
    log_transcript(LOG_PREFIX, &mounts);
    Ok(mounts)
}

/// The first line of crosvm's log that tells of a notify that went neither
/// through an HSM ioeventfd nor through crosvm's drain.
fn find_notify_not_through_doorbell(crosvm_log: &str) -> Option<&str> {
    crosvm_log.lines().find(|l| NOT_DOORBELL.iter().any(|m| l.contains(m)))
}

async fn run_crosvm_blk_rootfs(backend: GuestBackendKind) -> Result<(), Error> {
    // crosvm_blk_rootfs ends its user VM whether or not the checks pass;
    // stopping the SOS guest also ends any uos vmm left behind.
    with_linux_guest(backend, |guest, instance| Box::pin(crosvm_blk_rootfs(guest, instance)))
        .await?;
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
