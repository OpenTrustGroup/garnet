// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target test for the guest test harness's open-ddk `GuestManager` client,
//! covering everything the harness does before a guest exists: opening the
//! service out of the component namespace, the old-wire request and reply
//! encoding, the `GuestError` a call reports, and the `Show` table decoder.
//!
//! Nothing here launches or stops a guest. This tree cannot boot one under the
//! CI image, and the manager's guest table is the running system's, so the test
//! only asks the manager questions: what its table holds, and what it answers
//! for a vmid the table does not carry. The system it runs on is left as it was.
//!
//! The table comes from `//garnet/bin/guest_manager/data/guest_manager_qemu.pb.txt`,
//! installed as `/system/data/guest_manager.pb.txt`, so the two vmids below are
//! the ones this image configures.

use anyhow::{anyhow, Error};
use fuchsia_async as fasync;
use guest_test::openddk_manager::{OpenDdkGuestManager, OpenDdkGuestStatus};

/// The SOS VM, which the manager auto-starts at boot.
const SOS_VMID: i8 = -1;

/// The tbox guest, configured but not auto-started. Nothing in the CI image
/// launches it, so it stays in the state the manager gives a guest it has never
/// run.
const IDLE_VMID: i8 = 1;

/// A vmid no configuration carries, used to ask the manager for a guest that
/// does not exist.
const UNCONFIGURED_VMID: i8 = 127;

/// The manager answers `Show` with its guest table, and the client finds a guest
/// in it by vmid and reads the status the manager recorded.
///
/// Two entries are read rather than one because the pair pins the decoder down:
/// the auto-started guest and the one never run report different statuses from
/// the same offset of different elements, so a decoder that walked to the wrong
/// element or read the wrong field could not satisfy both.
async fn show_reports_the_configured_guests() -> Result<(), Error> {
    let manager = OpenDdkGuestManager::connect()?;

    let idle = manager.status(IDLE_VMID).await?;
    if idle != OpenDdkGuestStatus::NotStarted {
        return Err(anyhow!(
            "nothing launches the guest with vmid {}, so the manager should report it \
             NotStarted, got {:?}",
            IDLE_VMID,
            idle
        ));
    }

    // The SOS VM has been launched, so it has left NotStarted for good; which of
    // the remaining statuses it is in depends on how the system it belongs to is
    // doing, which is not this test's business.
    let sos = manager.status(SOS_VMID).await?;
    if sos == OpenDdkGuestStatus::NotStarted {
        return Err(anyhow!(
            "the manager auto-starts the guest with vmid {}, so it should not report it \
             NotStarted",
            SOS_VMID
        ));
    }

    Ok(())
}

/// Every call the client makes reaches the manager and is answered for a vmid
/// the guest table does not carry, which is the manager's error path rather than
/// a guest's.
async fn an_unconfigured_vmid_is_reported_as_such() -> Result<(), Error> {
    let manager = OpenDdkGuestManager::connect()?;

    if manager.status(UNCONFIGURED_VMID).await.is_ok() {
        return Err(anyhow!("Show reported a guest with vmid {}", UNCONFIGURED_VMID));
    }
    if manager.launch(UNCONFIGURED_VMID).await.is_ok() {
        return Err(anyhow!("Launch accepted vmid {}", UNCONFIGURED_VMID));
    }
    if manager.connect_controller(UNCONFIGURED_VMID).await.is_ok() {
        return Err(anyhow!("Connect bound a controller for vmid {}", UNCONFIGURED_VMID));
    }

    // ForceShutdown answers with nothing at all rather than a GuestError, so an
    // unknown vmid is reported by the call returning rather than by its result.
    manager.force_shutdown(UNCONFIGURED_VMID).await?;

    Ok(())
}

#[test]
fn the_manager_client_drives_the_guest_manager() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");

    executor.run_singlethreaded(async {
        show_reports_the_configured_guests().await.expect("Show reported the guest table");
        an_unconfigured_vmid_is_reported_as_such()
            .await
            .expect("the manager answered for an unconfigured vmid");
    });
}
