// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A Rust port of F31's guest integration-test harness
//! (`src/virtualization/tests/lib`), adapted to the 2018 CFv1 runtime.
//!
//! The harness is deliberately generic, not vsock-specific: it mirrors the
//! upstream `EnclosedGuest`/`GuestTest` shape so future device tests (vsock,
//! balloon, mem, net, gpu) can reuse it. A test picks a guest type that
//! implements [`EnclosedGuest`] (the per-kernel customization surface, e.g.
//! [`ZirconGuest`], [`LinuxGuest`]) and drives it through a [`GuestInstance`]
//! (the running guest: start/stop, console `execute`/`run_util`, device
//! endpoint accessors, guest CID).
//!
//! Launch backends: a guest test writes its scenario as a function of a
//! [`GuestBackendKind`] and hands it to [`run_on_every_backend`], which runs it
//! against every manager the tree serves. This tree serves one, the open-ddk
//! C++ `guest_manager`, which owns the guest configurations, so the harness
//! names a guest rather than describing one; see [`ALL_BACKENDS`].
//!
//! Known gap: without CFv2 realm isolation (upstream uses RealmBuilder to get a
//! fresh manager per test), the sequentially-run test binaries share the manager
//! singletons sysmgr starts, each of which runs a single guest at a time. What
//! the tests do not share is the guest itself: each one launches the guest it
//! wants and destroys it again (`GuestInstance::stop`,
//! `GuestManager.ForceShutdown`), and a guest an earlier test left behind is
//! destroyed rather than attached to, so a test that crashed without tearing its
//! guest down costs the next test a shutdown rather than a failure (see
//! `wait_until_openddk_guest_running`).

mod enclosed_guest;
mod guest_console;
pub mod guest_session;
mod old_wire;
// Public so that a test can drive the manager client on its own, without a
// guest; see //garnet/bin/guest/tests/openddk_manager_test.
pub mod openddk_manager;
pub mod openddk_vsock;
pub mod user_vm;

pub use enclosed_guest::{
    EnclosedGuest, GuestBackendKind, GuestInstance, GuestKernel, LinuxGuest, ZirconGuest,
    ALL_BACKENDS,
};
pub use guest_console::GuestConsole;
pub use user_vm::{
    crosvm_run_command, end_user_vm, log_transcript, retype_until_answered, user_vms_running,
    wait_and_log, wait_for_no_user_vm, ShellCommand,
};

/// Runs `scenario` once against every manager in [`ALL_BACKENDS`], and fails
/// with what went wrong on each one that did.
///
/// A guest test is one `#[test]` that calls this, rather than one `#[test]` per
/// manager: the tests in a binary may run concurrently, while each manager runs
/// a single guest at a time and the emulated target has room for one anyway.
///
/// Every backend runs even after an earlier one fails, so a change that breaks
/// both is reported as breaking both. That is also why a scenario returns its
/// error rather than asserting: these binaries build with `-Zpanic_abort_tests`,
/// so a panic in the first backend would abort the process and leave the rest
/// unreported.
pub async fn run_on_every_backend<F, Fut>(scenario: F) -> Result<(), anyhow::Error>
where
    F: Fn(GuestBackendKind) -> Fut,
    Fut: std::future::Future<Output = Result<(), anyhow::Error>>,
{
    let mut failures = Vec::new();
    for backend in ALL_BACKENDS {
        log::info!("running against the {:?} manager", backend);
        match scenario(backend).await {
            Ok(()) => log::info!("passed against the {:?} manager", backend),
            Err(err) => failures.push(format!("{:?} manager: {:#}", backend, err)),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", failures.join("; ")))
    }
}
