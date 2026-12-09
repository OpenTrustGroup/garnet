// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: crosvm boots a Linux user VM (UOS) with a shell
//! through nebula's `/dev/acrn_hsm`, and the shell answers over crosvm's
//! serial device (Jira OT-279).
//!
//! The tbox guest plays the SOS under venus-ci. `crosvm run --hypervisor
//! acrn` runs in the foreground of tbox's console, so its stdin and
//! stdout are that console: what the test types after the UOS is up
//! goes to crosvm's 8250, which raises its interrupt through the HSM's
//! irqfd for nebula to inject into the UOS, and the UOS shell's answer
//! comes back the same way. The command is arithmetic, so its answer
//! appears nowhere in what was typed and cannot be an echo.
//!
//! crosvm holds the UOS until interrupted. The test then ends it with
//! `guest_test::end_user_vm`, which interrupts crosvm, whose exit destroys
//! the UOS, before it stops the tbox guest; so the next test in the same
//! boot can start a user VM again.

use anyhow::{Context, Error};
use fuchsia_async as fasync;
use fuchsia_syslog as syslog;
use guest_test::guest_session::{console_at_shell, with_linux_guest};
use guest_test::user_vm::{wait_for_uos_init, UART_CONSOLE, UOS_INITRD, UOS_KERNEL};
use guest_test::{
    crosvm_run_command, end_user_vm, log_transcript, retype_until_answered, wait_and_log,
    GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest, ShellCommand,
};
use std::time::Duration;

// Printed by the initramfs's /init, uos_init, before it starts the shell.
const READY: &str = "UOS_INIT_READY";
const COMMAND: &str = "echo UOS_SUM_$((20+22))";
const ANSWER: &str = "UOS_SUM_42";
// What the user VM's lines are logged under.
const LOG_PREFIX: &str = "crosvm_serial_shell_test: guest";

const READY_TIMEOUT: Duration = Duration::from_secs(120);

async fn crosvm_serial_shell(
    guest: &LinuxGuest,
    instance: &mut GuestInstance,
) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;
    let command =
        crosvm_run_command(guest, &["--serial", UART_CONSOLE, "--initrd", UOS_INITRD, UOS_KERNEL]);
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
    wait_and_log(console, READY, READY_TIMEOUT, LOG_PREFIX)
        .await
        .context("waiting for the user VM's init")?;

    let sum = ShellCommand {
        command: COMMAND,
        answer: ANSWER,
        typing_context: "type a command at the user VM",
        waiting_context: "waiting for the user VM shell's answer",
    };
    let answered = retype_until_answered(console, &sum).await?;
    log_transcript(LOG_PREFIX, &answered);
    log_transcript(LOG_PREFIX, ANSWER);
    Ok(())
}

async fn run_crosvm_serial_shell(backend: GuestBackendKind) -> Result<(), Error> {
    // crosvm_serial_shell ends its user VM whether or not the checks pass;
    // stopping the SOS guest also ends any uos vmm left behind.
    with_linux_guest(backend, |guest, instance| Box::pin(crosvm_serial_shell(guest, instance)))
        .await?;
    log::info!("crosvm_serial_shell_test: the user VM's shell answered over crosvm's serial");
    Ok(())
}

#[test]
fn crosvm_user_vm_shell_answers_over_serial() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_crosvm_serial_shell)
            .await
            .unwrap_or_else(|err| panic!("crosvm serial shell: {:#}", err));
    });
}
