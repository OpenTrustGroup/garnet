// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What the tests that run in the tbox Linux guest share: starting the
//! guest, reaching its shell and stopping it again, and what the crosvm
//! tests give crosvm for a user VM.

use crate::enclosed_guest::{GuestBackendKind, GuestInstance, LinuxGuest};
use crate::guest_console::GuestConsole;
use crate::user_vm::wait_and_log;
use anyhow::{anyhow, Context, Error};
use fuchsia_async::TimeoutExt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// How long the guest gets to start.
pub const GUEST_START_TIMEOUT: Duration = Duration::from_secs(90);

/// How long the guest's vmm gets to serve its console.
pub const CONSOLE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the guest's shell gets to answer on the console.
pub const SHELL_TIMEOUT: Duration = Duration::from_secs(180);

/// What a test does with the running guest, as [`with_linux_guest`] runs it.
pub type Scenario<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'a>>;

/// Starts `guest` on `backend`.
pub async fn start_linux_guest(
    backend: GuestBackendKind,
    guest: &LinuxGuest,
) -> Result<GuestInstance, Error> {
    GuestInstance::start_with(backend, guest)
        .on_timeout(GUEST_START_TIMEOUT, || Err(anyhow!("timed out awaiting the guest")))
        .await
}

/// Starts the tbox Linux guest on `backend`, runs `scenario` with it, and
/// stops the guest again whether or not the scenario passed, so that the
/// next test starts from a fresh guest.
///
/// Returns the scenario's result, unless stopping the guest fails: that
/// error is returned in its place, whatever the scenario returned.
pub async fn with_linux_guest<F>(backend: GuestBackendKind, scenario: F) -> Result<(), Error>
where
    F: for<'a> FnOnce(&'a LinuxGuest, &'a mut GuestInstance) -> Scenario<'a>,
{
    let guest = LinuxGuest::new();
    let mut instance = start_linux_guest(backend, &guest).await?;
    let result = scenario(&guest, &mut instance).await.map_err(|err| anyhow!("{:?}", err));
    instance.stop().await.context("stopping the guest")?;
    result
}

/// The console of `instance`, once the guest's shell answers on it.
pub async fn console_at_shell(instance: &mut GuestInstance) -> Result<GuestConsole, Error> {
    let mut console = instance
        .console()
        .on_timeout(CONSOLE_TIMEOUT, || Err(anyhow!("timed out awaiting console")))
        .await
        .context("guest console served by the vmm")?;
    console.wait_for_shell(SHELL_TIMEOUT).await.context("guest never reached its shell")?;
    Ok(console)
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
