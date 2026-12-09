// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: crosvm boots a Linux user VM (UOS) with a
//! virtio-pci console through nebula's `/dev/acrn_hsm`, and a shell on its
//! hvc0 answers (Jira OT-280).
//!
//! The tbox guest plays the SOS under venus-ci. `crosvm run --hypervisor
//! acrn` with a virtio console runs in the foreground of tbox's console,
//! so its stdin feeds the virtio console and its stdout carries both the
//! console and the UART. The UART gets no input, so a command that is
//! answered was read by the shell on hvc0, and the answer names the shell's
//! tty to show it. The console's queues signal the UOS through MSI-X, which
//! crosvm's irqchip routes as ITS device and event IDs through the HSM and
//! nebula injects through the ITS it emulates; the test then reads
//! /proc/interrupts to see that the console's interrupts are ITS ones.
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
    wait_for_uos_hvc0, wait_for_uos_init, UART_EARLYCON, UOS_INITRD, UOS_KERNEL, VIRTIO_CONSOLE,
};
use guest_test::{
    crosvm_run_command, end_user_vm, log_transcript, retype_until_answered, GuestBackendKind,
    GuestConsole, GuestInstance, LinuxGuest, ShellCommand,
};
use std::time::Duration;

const COMMAND: &str = "echo UOS_HVC_$((20+22))_$(tty)";
const ANSWER: &str = "UOS_HVC_42_/dev/hvc0";
const IRQ_COMMAND: &str = "grep virtio /proc/interrupts; echo UOS_IRQS_$((1+1))";
const IRQ_DONE: &str = "UOS_IRQS_2";
// What the user VM's lines are logged under.
const LOG_PREFIX: &str = "crosvm_hvc0_shell_test: guest";

const IRQ_TIMEOUT: Duration = Duration::from_secs(60);

async fn crosvm_hvc0_shell(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;
    // crosvm's 8250 for the kernel's earlycon, and a virtio-pci console for
    // the kernel and the shell.
    let command = crosvm_run_command(
        guest,
        &[
            "--serial",
            UART_EARLYCON,
            "--serial",
            VIRTIO_CONSOLE,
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
    wait_for_uos_init(console, LOG_PREFIX).await?;
    wait_for_uos_hvc0(console, LOG_PREFIX).await?;

    let tty = ShellCommand {
        command: COMMAND,
        answer: ANSWER,
        typing_context: "type a command at hvc0",
        waiting_context: "waiting for the hvc0 shell's answer",
    };
    let answered = retype_until_answered(console, &tty).await?;
    log_transcript(LOG_PREFIX, &answered);

    console.send_command(IRQ_COMMAND).await.context("ask for the interrupts")?;
    let irqs = console
        .wait_for_marker_with_timeout(IRQ_DONE, IRQ_TIMEOUT)
        .await
        .context("waiting for /proc/interrupts")?;
    log_transcript(LOG_PREFIX, &irqs);
    // Linux names the ITS's PCI MSI domain ITS-PCI-MSIX (ITS-MSI on older
    // kernels); a virtio line under any other chip would be INTx.
    let its_lines = irqs.lines().filter(|l| l.contains("virtio") && l.contains("ITS")).count();
    if its_lines == 0 {
        bail!("no virtio interrupt is an ITS MSI");
    }
    log_transcript(LOG_PREFIX, &format!("{} with {} ITS virtio interrupts", ANSWER, its_lines));
    Ok(())
}

async fn run_crosvm_hvc0_shell(backend: GuestBackendKind) -> Result<(), Error> {
    // crosvm_hvc0_shell ends its user VM whether or not the checks pass;
    // stopping the SOS guest also ends any uos vmm left behind.
    with_linux_guest(backend, |guest, instance| Box::pin(crosvm_hvc0_shell(guest, instance)))
        .await?;
    log::info!("crosvm_hvc0_shell_test: the user VM's hvc0 shell answered over MSI-X");
    Ok(())
}

#[test]
fn crosvm_user_vm_shell_answers_over_virtio_pci() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_crosvm_hvc0_shell)
            .await
            .unwrap_or_else(|err| panic!("crosvm hvc0 shell: {:#}", err));
    });
}
