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
//! The probe holds its user VM rather than destroying it (see
//! `//garnet/bin/guest/tests/hsm_probe`), so the test stops the tbox guest
//! afterwards, which takes the user VM's vmm with it.

use anyhow::{anyhow, Context, Error};
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_syslog as syslog;
use guest_test::{EnclosedGuest, GuestBackendKind, GuestInstance, LinuxGuest};
use std::time::Duration;

const UTIL: &str = "hsm_probe";
const RESULT_MARKER: &str = "HSM_PROBE ";

async fn hsm_probe(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .context("guest console served by the vmm")?;
    console
        .wait_for_shell(Duration::from_secs(180))
        .await
        .context("guest never reached its shell")?;
    let command = guest.test_util_command(UTIL, &[]).join(" ");
    console.send_command(&command).await.context("send probe command over console")?;

    let transcript = console
        .wait_for_marker_with_timeout(RESULT_MARKER, Duration::from_secs(240))
        .await
        .context("waiting for the probe's result")?;
    let result = console
        .wait_for_marker_with_timeout("\n", Duration::from_secs(10))
        .await
        .context("reading the probe's result line")?;
    // The guest console reaches this test alone, so its account of the round
    // trip goes to the kernel debug log, which CI keeps with the serial
    // console. Stdout would not do: the test harness keeps a passing test's.
    for line in transcript.trim_end_matches(RESULT_MARKER).lines() {
        syslog::debug_write(&format!("hsm_probe_test: guest: {}\n", line.trim_end()));
    }
    syslog::debug_write(&format!(
        "hsm_probe_test: guest: {}{}\n",
        RESULT_MARKER,
        result.trim_end()
    ));
    if result.trim_end() != "PASS" {
        return Err(anyhow!("hsm_probe reported {}{}", RESULT_MARKER, result.trim_end()));
    }
    Ok(())
}

async fn run_hsm_probe_scenario(backend: GuestBackendKind) -> Result<(), Error> {
    let guest = LinuxGuest::new();
    let mut instance = GuestInstance::start_with(backend, &guest)
        .on_timeout(Duration::from_secs(90), || Err(anyhow!("timed out awaiting the guest")))
        .await?;

    let result = hsm_probe(&guest, &mut instance).await.map_err(|err| anyhow!("{:?}", err));

    // Stopping the SOS guest is also what tears the user VM down.
    instance.stop().await.context("stopping the guest")?;
    result?;
    log::info!("hsm_probe_test: user VM MMIO round trip through /dev/acrn_hsm passed");
    Ok(())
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
