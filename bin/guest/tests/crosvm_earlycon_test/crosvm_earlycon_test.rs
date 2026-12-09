// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: crosvm boots a Linux user VM (UOS) through
//! nebula's `/dev/acrn_hsm` (Jira OT-278).
//!
//! The tbox guest plays the SOS under venus-ci. In it, `crosvm run
//! --hypervisor acrn` creates the UOS, loads the REE kernel from the
//! test-utility disk and serves its 8250 UART, which nebula traps for it.
//! The kernel's earlycon polls that UART, so each character is one MMIO round
//! trip through the HSM, and crosvm writes it to its stdout, the tbox
//! console. The test passes when the kernel's log gets as far as
//! switching clocksource, which an fs_initcall does: the kernel is
//! well into its initcalls by then.
//!
//! crosvm holds the UOS until interrupted. The test then ends it with
//! `guest_test::end_user_vm`, which interrupts crosvm, whose exit destroys
//! the UOS, before it stops the tbox guest; so the next test in the same
//! boot can start a user VM again.

use anyhow::{Context, Error};
use fuchsia_async as fasync;
use fuchsia_syslog as syslog;
use guest_test::guest_session::{console_at_shell, with_linux_guest};
use guest_test::user_vm::{UART_CONSOLE, UOS_KERNEL};
use guest_test::{
    crosvm_run_command, end_user_vm, log_transcript, wait_and_log, GuestBackendKind, GuestInstance,
    LinuxGuest,
};
use std::time::Duration;

const MARKER: &str = "clocksource: Switched to clocksource";
// What the user VM's lines are logged under.
const LOG_PREFIX: &str = "crosvm_earlycon_test: guest";

const CLOCKSOURCE_TIMEOUT: Duration = Duration::from_secs(600);

async fn crosvm_earlycon(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;
    let command = crosvm_run_command(guest, &["--serial", UART_CONSOLE, UOS_KERNEL]);
    console.send_command(&command).await.context("send crosvm run over console")?;

    wait_and_log(&mut console, MARKER, CLOCKSOURCE_TIMEOUT, LOG_PREFIX)
        .await
        .context("waiting for the user VM kernel to switch clocksource")?;
    log_transcript(LOG_PREFIX, MARKER);
    end_user_vm(&mut console).await.context("ending crosvm's user VM")
}

async fn run_crosvm_earlycon(backend: GuestBackendKind) -> Result<(), Error> {
    // When the clocksource never comes, crosvm_earlycon returns before
    // end_user_vm; stopping the SOS guest then tears the user VM down.
    with_linux_guest(backend, |guest, instance| Box::pin(crosvm_earlycon(guest, instance))).await?;
    log::info!("crosvm_earlycon_test: the user VM's earlycon reached crosvm");
    Ok(())
}

#[test]
fn crosvm_boots_user_vm_to_earlycon() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_crosvm_earlycon)
            .await
            .unwrap_or_else(|err| panic!("crosvm earlycon: {:#}", err));
    });
}
