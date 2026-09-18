// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-written clients for the `virtualization.GuestManager` and
//! `virtualization.GuestController` protocols served by the open-ddk C++ guest
//! manager (`//garnet/bin/guest_manager`).
//!
//! The manager is built with the HLCPP bindings, so it speaks the old FIDL
//! wire; `old_wire` carries the encoding and the raw-channel client this drives
//! it with.
//!
//! Only what the harness needs is implemented: Launch, Connect, ForceShutdown
//! and Show on the manager, and GetConsole plus GetHostVsockEndpoint on the
//! controller. `SetLogLevel` is left out because no test sets one.

use crate::old_wire::{
    connect_to_service, read_u32_le, read_u64_le, OldWireClient, HANDLE_PRESENT, HEADER_SIZE,
};
use anyhow::{anyhow, Error};
use fuchsia_zircon::{self as zx, HandleBased};

// Ordinals are assigned explicitly in
// //garnet/public/lib/virtualization/fidl/guest.fidl.
const LAUNCH_ORDINAL: u32 = 1;
const CONNECT_ORDINAL: u32 = 2;
const FORCE_SHUTDOWN_ORDINAL: u32 = 3;
const SHOW_ORDINAL: u32 = 4;
const GET_CONSOLE_ORDINAL: u32 = 1;
const GET_HOST_VSOCK_ENDPOINT_ORDINAL: u32 = 2;

// virtualization.GuestError.OK. The enum has no explicit underlying type, so it
// is a uint32 on the wire.
const GUEST_ERROR_OK: u32 = 1;

// The name sysmgr registers the interface under, which this tree's guest.fidl
// spells out with a [ServiceName] attribute rather than deriving from the
// library and interface names. NUL-terminated for the fdio C API.
const MANAGER_SERVICE_PATH: &[u8] = b"/svc/fuchsia.virtualization.GuestManager\0";

// A GuestInfo is {Config config; GuestStatus status;}, and a Config is
// {string default_cfg; string bootloader; string? memory; int64 vmid; int32
// log_level; string? memory_path;}. A string occupies 16 inline bytes wherever
// it appears, so the config is 80 bytes and the status that follows it lands at
// offset 80, with the whole struct padded to 88 for its 8-byte alignment.
const GUEST_INFO_SIZE: usize = 88;
const GUEST_INFO_VMID_OFFSET: usize = 48;
const GUEST_INFO_STATUS_OFFSET: usize = 80;

/// Sends a request whose reply is a single `virtualization.GuestError`, and maps
/// anything other than OK to an error.
async fn call_for_guest_error(
    client: &OldWireClient,
    ordinal: u32,
    body: &[u8],
    handles: &mut [zx::Handle],
) -> Result<(), Error> {
    let buf = client.call(ordinal, body, handles).await?;
    let bytes = buf.bytes();
    if bytes.len() < HEADER_SIZE + 4 {
        return Err(anyhow!(
            "reply to ordinal {} carries no GuestError: {} bytes",
            ordinal,
            bytes.len()
        ));
    }
    let status = read_u32_le(bytes, HEADER_SIZE);
    if status != GUEST_ERROR_OK {
        return Err(anyhow!("ordinal {} returned GuestError {}", ordinal, status));
    }
    Ok(())
}

/// The `virtualization.GuestStatus` a manager records for one of its guests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenDdkGuestStatus {
    NotStarted,
    Starting,
    Running,
    Stopping,
    Stopped,
    VmmUnexpectedTermination,
}

impl OpenDdkGuestStatus {
    // The enum has no explicit underlying type, so it is a uint32 on the wire.
    fn from_wire(value: u32) -> Result<OpenDdkGuestStatus, Error> {
        match value {
            1 => Ok(OpenDdkGuestStatus::NotStarted),
            2 => Ok(OpenDdkGuestStatus::Starting),
            3 => Ok(OpenDdkGuestStatus::Running),
            4 => Ok(OpenDdkGuestStatus::Stopping),
            5 => Ok(OpenDdkGuestStatus::Stopped),
            6 => Ok(OpenDdkGuestStatus::VmmUnexpectedTermination),
            other => Err(anyhow!("Show reported an unknown GuestStatus {}", other)),
        }
    }
}

/// A client for the open-ddk manager's `virtualization.GuestManager`.
///
/// The manager owns the guest table, so a guest is named by the vmid its entry
/// carries (see `//garnet/bin/guest_manager/data/guest_manager_qemu.pb.txt`,
/// installed as `/system/data/guest_manager.pb.txt`) rather than described by
/// the client.
pub struct OpenDdkGuestManager {
    client: OldWireClient,
}

impl OpenDdkGuestManager {
    /// Connects to `virtualization.GuestManager` in the component's namespace.
    ///
    /// The open goes through 2018 fdio, which speaks the old wire appmgr's
    /// `/svc` serves; a modern DirectoryProxy would send a v2 Open ordinal the
    /// 2018 directory server cannot decode.
    pub fn connect() -> Result<OpenDdkGuestManager, Error> {
        let client = connect_to_service(MANAGER_SERVICE_PATH)?;
        Ok(OpenDdkGuestManager { client: OldWireClient::new(client)? })
    }

    /// Launches the guest `vmid` names, returning once its vmm is up and
    /// serving.
    pub async fn launch(&self, vmid: i8) -> Result<(), Error> {
        call_for_guest_error(&self.client, LAUNCH_ORDINAL, &vmid_body(vmid), &mut []).await
    }

    /// Binds `server` to the running guest's `GuestController`.
    pub async fn connect_controller(&self, vmid: i8) -> Result<OpenDdkGuestController, Error> {
        let (client, server) = zx::Channel::create()?;
        // Connect(int8 vmid, request<GuestController> req): the vmid occupies
        // the first 4 bytes of the body (1 byte plus padding to the handle's
        // alignment) and the handle marker the next 4.
        let mut body = vmid_body(vmid);
        body[4..8].copy_from_slice(&HANDLE_PRESENT.to_le_bytes());
        call_for_guest_error(
            &self.client,
            CONNECT_ORDINAL,
            &body,
            &mut [server.into_handle()],
        )
        .await?;
        OpenDdkGuestController::new(client)
    }

    /// Stops the guest `vmid` names, returning once the vmm has terminated. The
    /// manager replies immediately when no guest is running, so this doubles as
    /// the harness's "return the manager to idle" call.
    pub async fn force_shutdown(&self, vmid: i8) -> Result<(), Error> {
        self.client.call(FORCE_SHUTDOWN_ORDINAL, &vmid_body(vmid), &mut []).await?;
        Ok(())
    }

    /// Returns the status `Show` reports for the guest `vmid` names.
    ///
    /// `Show() -> (vector<GuestInfo> info)` reports every entry in the guest
    /// table, so the caller's guest is the one whose config carries its vmid.
    /// The vector's own inline part is a count and a presence marker, and its
    /// elements are the first thing written out of line, so they are contiguous
    /// at the end of the reply's inline body. Each element's strings are written
    /// after all of the elements, which is what lets a fixed offset within one
    /// be read without decoding anything that precedes it.
    pub async fn status(&self, vmid: i8) -> Result<OpenDdkGuestStatus, Error> {
        let buf = self.client.call(SHOW_ORDINAL, &[], &mut []).await?;
        let bytes = buf.bytes();
        if bytes.len() < HEADER_SIZE + 16 {
            return Err(anyhow!("Show reply too short: {} bytes", bytes.len()));
        }
        let count = read_u64_le(bytes, HEADER_SIZE) as usize;
        let elements = HEADER_SIZE + 16;
        if bytes.len() < elements + count * GUEST_INFO_SIZE {
            return Err(anyhow!(
                "Show reported {} guests in {} bytes",
                count,
                bytes.len()
            ));
        }
        for index in 0..count {
            let element = elements + index * GUEST_INFO_SIZE;
            if read_u64_le(bytes, element + GUEST_INFO_VMID_OFFSET) as i64 != vmid as i64 {
                continue;
            }
            return OpenDdkGuestStatus::from_wire(read_u32_le(
                bytes,
                element + GUEST_INFO_STATUS_OFFSET,
            ));
        }
        Err(anyhow!("Show reported no guest with vmid {}", vmid))
    }
}

/// A request body holding a single leading `int8 vmid`, padded to the 8-byte
/// boundary the 2018 decoder expects.
fn vmid_body(vmid: i8) -> [u8; 8] {
    let mut body = [0u8; 8];
    body[0] = vmid as u8;
    body
}

/// A client for the manager's `virtualization.GuestController`, the per-guest
/// control channel `Connect` binds.
pub struct OpenDdkGuestController {
    client: OldWireClient,
}

impl OpenDdkGuestController {
    fn new(channel: zx::Channel) -> Result<OpenDdkGuestController, Error> {
        Ok(OpenDdkGuestController { client: OldWireClient::new(channel)? })
    }

    /// Returns a socket connected to the guest's console.
    pub async fn get_console(&self) -> Result<zx::Socket, Error> {
        let buf = self.client.call(GET_CONSOLE_ORDINAL, &[], &mut []).await?;
        if buf.bytes().len() < HEADER_SIZE + 4 {
            return Err(anyhow!("GetConsole reply too short: {} bytes", buf.bytes().len()));
        }
        if read_u32_le(buf.bytes(), HEADER_SIZE) != HANDLE_PRESENT {
            return Err(anyhow!("GetConsole reply reports an absent handle"));
        }
        if buf.n_handles() != 1 {
            return Err(anyhow!("GetConsole reply carried {} handles", buf.n_handles()));
        }
        let mut buf = buf;
        let handle = buf.take_handle(0).ok_or_else(|| anyhow!("GetConsole handle missing"))?;
        Ok(zx::Socket::from_handle(handle))
    }

    /// Routes `server` to the guest's vsock endpoint. The endpoint is served by
    /// the out-of-process vsock device on the modern wire and the manager only
    /// forwards the request channel, so the caller binds a modern
    /// `HostVsockEndpoint` proxy to it. One-way, so a failure to route surfaces
    /// as the request channel being closed.
    pub async fn get_host_vsock_endpoint(&self, server: zx::Channel) -> Result<(), Error> {
        let mut body = [0u8; 8];
        body[0..4].copy_from_slice(&HANDLE_PRESENT.to_le_bytes());
        self.client
            .send(GET_HOST_VSOCK_ENDPOINT_ORDINAL, &body, &mut [server.into_handle()])
            .await
    }
}
