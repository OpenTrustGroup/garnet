// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: crosvm runs inside the tbox Linux guest.
//!
//! crosvm is the device model under evaluation for the guest side of
//! nebula's `/dev/acrn_hsm` (Jira OT-274). It is built in-tree by Cargo and
//! rides the guest's read-only test-utility disk, so this test is the first
//! proof that the binary loads and runs where the later tests will drive it:
//! it boots the guest, runs `crosvm version` on the guest console, and waits
//! for the version line that names the in-tree build.

use anyhow::{Context, Error};
use fuchsia_async as fasync;
use fuchsia_syslog as syslog;
use guest_test::guest_session::{console_at_shell, with_linux_guest};
use guest_test::{EnclosedGuest, GuestBackendKind, GuestInstance, LinuxGuest};
use std::time::Duration;

/// `crosvm version` prints "crosvm 0.1.0-<PKG_VERSION>", and the in-tree
/// build sets PKG_VERSION to "otg-<upstream revision>". The console echoes
/// the command line, which never contains this string.
const VERSION_MARKER: &str = "crosvm 0.1.0-otg-";

const VERSION_TIMEOUT: Duration = Duration::from_secs(60);

async fn crosvm_version(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;
    let command = guest.test_util_command("crosvm", &["version"]).join(" ");
    console.send_command(&command).await.context("send crosvm version over console")?;
    let output = console
        .wait_for_marker_with_timeout(VERSION_MARKER, VERSION_TIMEOUT)
        .await
        .context("waiting for the crosvm version line")?;
    log::info!("crosvm_version_test: guest ran crosvm: {}", output.trim());
    Ok(())
}

/// Launches the tbox guest, runs crosvm in it, and destroys the guest again
/// whether or not crosvm ran, so the next test starts from a fresh guest.
async fn run_crosvm_version(backend: GuestBackendKind) -> Result<(), Error> {
    with_linux_guest(backend, |guest, instance| Box::pin(crosvm_version(guest, instance))).await
}

#[test]
fn crosvm_runs_in_linux_guest() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_crosvm_version)
            .await
            .unwrap_or_else(|err| panic!("crosvm in the tbox guest: {:#}", err));
    });
}
