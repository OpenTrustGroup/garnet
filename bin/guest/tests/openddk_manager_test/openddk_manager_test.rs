// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target test for the guest test harness's open-ddk `GuestManager` client,
//! covering everything the harness does before a guest exists: opening the
//! service out of the component namespace, the old-wire request and reply
//! encoding, the `GuestError` a call reports, and the `Show` table decoder.
//!
//! Nothing here launches or stops a guest. The manager's guest table is the
//! running system's, so the test only asks the manager questions: which vmids
//! the table carries, and what it answers for one it does not. The system it
//! runs on is left as it was, and the answers do not depend on what any other
//! test in the suite has done to the guest by the time this one runs.
//!
//! The table comes from
//! `//garnet/bin/guest_manager/data/guest_manager_ci.pb.txt`, installed as
//! `/system/data/guest_manager_ci.pb.txt`, which the CI image ships and the
//! manager prefers. It carries three, one per slot; this test asks about the
//! SOS slot's.

use anyhow::{anyhow, Error};
use fuchsia_async as fasync;
use guest_test::openddk_manager::OpenDdkGuestManager;

/// The sos guest, which the CI guest table puts in the SOS slot.
const CONFIGURED_VMID: i8 = -1;

/// A vmid the CI table does not carry. It is negative because a vmid is a
/// signed byte on the wire and an unsigned one in the manager's table lookup,
/// so a client that widened it wrongly would ask about some other guest
/// entirely rather than about none.
const UNCONFIGURED_NEGATIVE_VMID: i8 = -2;

/// A vmid no configuration carries, used to ask the manager for a guest that
/// does not exist.
const UNCONFIGURED_VMID: i8 = 127;

/// The manager answers `Show` with its guest table, and the client finds a guest
/// in it by vmid and reads the status the manager recorded.
///
/// A configured vmid and an unconfigured one are both asked for, because the
/// pair pins the decoder down: a decoder that walked to the wrong element, or
/// read the wrong field of the right one, could not both find the guest that is
/// there and miss the one that is not.
async fn show_reports_the_configured_guest() -> Result<(), Error> {
    let manager = OpenDdkGuestManager::connect()?;

    // Which status the guest is in depends on whether anything has launched it
    // by now, which is not this test's business; that the manager has an answer
    // for it at all is.
    manager.status(CONFIGURED_VMID).await?;

    if manager.status(UNCONFIGURED_NEGATIVE_VMID).await.is_ok() {
        return Err(anyhow!(
            "the CI guest table carries one guest, with vmid {}, so Show should not have \
             reported one with vmid {}",
            CONFIGURED_VMID,
            UNCONFIGURED_NEGATIVE_VMID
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
        show_reports_the_configured_guest().await.expect("Show reported the guest table");
        an_unconfigured_vmid_is_reported_as_such()
            .await
            .expect("the manager answered for an unconfigured vmid");
    });
}
