// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test for the user-VM path a device model in the SOS
//! drives: launches the tbox guest, which plays the SOS under venus-ci, runs
//! the hsm_probe guest utility over its console, and passes when the probe
//! reports that the stub in its user VM wrote, read and wrote again through
//! `/dev/acrn_hsm` and got the values the probe served.
//!
//! The probe holds its user VM until interrupted. The test then ends it with
//! `guest_test::end_user_vm`, which interrupts the probe, whose exit destroys
//! the VM, before it stops the tbox guest; so the next test in the same boot
//! can start a user VM again.
//!
//! `hsm_probe_user_vm_ends_with_the_guest` covers a test that fails before
//! it ends its user VM: twice, it leaves the probe's VM running, sees its
//! `uos` vmm, stops the tbox guest, and checks that the vmm is gone, since it
//! runs in the SOS vmm's nested environment; the second probe reuses the
//! first one's vmid. CI runs each test on its own (`--exact`), as both start
//! the tbox guest.

use anyhow::{anyhow, Context, Error};
use fuchsia_async as fasync;
use fuchsia_syslog as syslog;
use guest_test::guest_session::{console_at_shell, start_linux_guest, with_linux_guest};
use guest_test::{
    end_user_vm, user_vms_running, wait_for_no_user_vm, EnclosedGuest, GuestBackendKind,
    GuestConsole, GuestInstance, LinuxGuest,
};
use std::time::Duration;

const UTIL: &str = "hsm_probe";
const RESULT_MARKER: &str = "HSM_PROBE ";
/// The verdict after [`RESULT_MARKER`] of a probe that got its values back.
const PASS: &str = "PASS";

/// How long a user VM left running gets to end once its guest has stopped.
const USER_VM_END_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the probe gets to print its result marker.
const RESULT_TIMEOUT: Duration = Duration::from_secs(240);
/// How long the rest of the result line gets after the marker.
const RESULT_LINE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the probe's user VM is ended before the guest stops.
#[derive(Clone, Copy, PartialEq)]
enum UserVm {
    End,
    LeaveRunning,
}

async fn hsm_probe(
    guest: &LinuxGuest,
    instance: &mut GuestInstance,
    user_vm: UserVm,
) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;
    let command = guest.test_util_command(UTIL, &[]).join(" ");
    console.send_command(&command).await.context("send probe command over console")?;

    let result = read_probe_result(&mut console).await?;
    if result != PASS {
        return Err(anyhow!("hsm_probe reported {}{}", RESULT_MARKER, result));
    }
    match user_vm {
        UserVm::End => end_user_vm(&mut console).await.context("ending the probe's user VM"),
        UserVm::LeaveRunning => Ok(()),
    }
}

/// Waits for the probe's result line and returns its verdict, after logging
/// everything the probe printed.
///
/// The guest console reaches this test alone, so its account of the round
/// trip goes to the kernel debug log, which CI keeps with the serial
/// console. Stdout would not do: the test harness keeps a passing test's.
async fn read_probe_result(console: &mut GuestConsole) -> Result<String, Error> {
    let transcript = console
        .wait_for_marker_with_timeout(RESULT_MARKER, RESULT_TIMEOUT)
        .await
        .context("waiting for the probe's result")?;
    let result_line = console
        .wait_for_marker_with_timeout("\n", RESULT_LINE_TIMEOUT)
        .await
        .context("reading the probe's result line")?;
    let result = result_line.trim_end();
    for line in transcript.trim_end_matches(RESULT_MARKER).lines() {
        syslog::debug_write(&format!("hsm_probe_test: guest: {}\n", line.trim_end()));
    }
    syslog::debug_write(&format!("hsm_probe_test: guest: {}{}\n", RESULT_MARKER, result));
    Ok(result.to_string())
}

async fn run_hsm_probe_scenario(backend: GuestBackendKind) -> Result<(), Error> {
    with_linux_guest(backend, |guest, instance| Box::pin(hsm_probe(guest, instance, UserVm::End)))
        .await?;
    log::info!("hsm_probe_test: user VM MMIO round trip through /dev/acrn_hsm passed");
    Ok(())
}

/// Twice: stops the guest with the probe's user VM still running and checks
/// that the VM's `uos` vmm ended with it. The second round's probe creates
/// its VM with the vmid the first one used.
async fn run_guest_stop_scenario(backend: GuestBackendKind) -> Result<(), Error> {
    let guest = LinuxGuest::new();
    for round in 1..=2 {
        stop_guest_with_user_vm(backend, &guest, round).await?;
    }
    log::info!("hsm_probe_test: a user VM ends with its guest, and its vmid is free again");
    Ok(())
}

/// One round of [`run_guest_stop_scenario`].
async fn stop_guest_with_user_vm(
    backend: GuestBackendKind,
    guest: &LinuxGuest,
    round: u32,
) -> Result<(), Error> {
    let mut instance =
        start_linux_guest(backend, guest).await.with_context(|| format!("round {}", round))?;
    let result = hsm_probe(guest, &mut instance, UserVm::LeaveRunning)
        .await
        .map_err(|err| anyhow!("{:?}", err));
    // Seen here, so that its absence below means it ended, not that this
    // check cannot find it.
    let running = user_vms_running().context("looking for the user VM");
    instance
        .stop()
        .await
        .with_context(|| format!("round {}: stopping the guest with its user VM", round))?;
    result.with_context(|| format!("round {}: the probe", round))?;
    let running = running?;
    if running == 0 {
        return Err(anyhow!("round {}: no uos process while the probe held its VM", round));
    }
    log::info!("hsm_probe_test: round {}: {} user VM(s) as the guest stops", round, running);
    wait_for_no_user_vm(USER_VM_END_TIMEOUT)
        .await
        .with_context(|| format!("round {}: the user VM outlived its guest", round))
}

#[test]
fn hsm_probe_user_vm_round_trip() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_hsm_probe_scenario)
            .await
            .unwrap_or_else(|err| panic!("hsm probe: {:#}", err));
    });
}

#[test]
fn hsm_probe_user_vm_ends_with_the_guest() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_guest_stop_scenario)
            .await
            .unwrap_or_else(|err| panic!("hsm probe guest stop: {:#}", err));
    });
}
