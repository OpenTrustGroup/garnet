// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A hand-written client for the `virtualization.HostVsockEndpoint` protocol
//! and a server for the `virtualization.HostVsockAcceptor` it takes, both on the
//! old FIDL wire (see `old_wire`).
//!
//! These are the fork of the vsock protocols in
//! `//garnet/public/lib/virtualization/fidl/vsock.fidl`, which the vmm's
//! in-process vsock device serves. The endpoint there has only `Listen` and
//! `Close`: unlike the modern one it has no `Connect`, so a host client can
//! accept a connection the guest opens but cannot open one of its own.

use crate::old_wire::{read_u32_le, OldWireClient, OldWireServer, HANDLE_PRESENT};
use anyhow::{anyhow, Error};
use fuchsia_async as fasync;
use fuchsia_zircon::{self as zx, HandleBased};

// Ordinals are assigned explicitly in
// //garnet/public/lib/virtualization/fidl/vsock.fidl.
const LISTEN_ORDINAL: u32 = 1;
const CLOSE_ORDINAL: u32 = 2;
const ACCEPT_ORDINAL: u32 = 1;

/// A client for the in-process vsock device's `HostVsockEndpoint`.
pub struct OpenDdkHostVsockEndpoint {
    client: OldWireClient,
}

impl OpenDdkHostVsockEndpoint {
    pub fn new(channel: zx::Channel) -> Result<OpenDdkHostVsockEndpoint, Error> {
        Ok(OpenDdkHostVsockEndpoint { client: OldWireClient::new(channel)? })
    }

    /// Registers a listener on `port`, returning the acceptor the device will
    /// call for each connection the guest opens to it.
    pub async fn listen(&self, port: u32) -> Result<OpenDdkHostVsockAcceptor, Error> {
        let (client, server) = zx::Channel::create()?;
        // Listen(uint32 port, HostVsockAcceptor acceptor): the port occupies
        // the first 4 bytes of the body and the handle marker the next 4.
        let mut body = [0u8; 8];
        body[0..4].copy_from_slice(&port.to_le_bytes());
        body[4..8].copy_from_slice(&HANDLE_PRESENT.to_le_bytes());
        self.client
            .call_for_zx_status(LISTEN_ORDINAL, &body, &mut [client.into_handle()])
            .await?;
        OpenDdkHostVsockAcceptor::new(server, port)
    }

    /// Stops listening on `port` and unregisters its acceptor.
    pub async fn close(&self, port: u32) -> Result<(), Error> {
        let mut body = [0u8; 8];
        body[0..4].copy_from_slice(&port.to_le_bytes());
        self.client.call_for_zx_status(CLOSE_ORDINAL, &body, &mut []).await
    }
}

/// The server end of a `HostVsockAcceptor` registered by
/// [`OpenDdkHostVsockEndpoint::listen`].
pub struct OpenDdkHostVsockAcceptor {
    server: OldWireServer,
    port: u32,
}

impl OpenDdkHostVsockAcceptor {
    fn new(channel: zx::Channel, port: u32) -> Result<OpenDdkHostVsockAcceptor, Error> {
        Ok(OpenDdkHostVsockAcceptor { server: OldWireServer::new(channel)?, port })
    }

    /// Answers one `Accept` with a fresh stream socket, and returns the host
    /// end of it. The device gets the other end and hands it to the guest's
    /// connection.
    ///
    /// The handle a connection is carried on may be a socket or a channel; a
    /// socket is what the device's socket connection expects and what the
    /// modern endpoint hands out, so the two scenarios read the same.
    pub async fn accept_socket(&self) -> Result<fasync::Socket, Error> {
        let request = self.server.receive().await.map_err(|err| anyhow!("Accept: {}", err))?;
        if request.ordinal != ACCEPT_ORDINAL {
            return Err(anyhow!("HostVsockAcceptor got ordinal {}", request.ordinal));
        }
        // Accept(uint32 src_cid, uint32 src_port, uint32 port): the guest's CID
        // and port, then the port it connected to, which is the one this
        // acceptor was registered on.
        if request.body.len() < 12 {
            return Err(anyhow!("Accept body is {} bytes", request.body.len()));
        }
        let port = read_u32_le(&request.body, 8);
        if port != self.port {
            return Err(anyhow!("Accept reports port {}, listening on {}", port, self.port));
        }

        // The reply is (status s, handle? handle): a zx_status_t and a handle
        // marker, which together fill the 8-byte inline body.
        let (host_end, device_end) = zx::Socket::create(zx::SocketOpts::STREAM)?;
        let mut body = [0u8; 8];
        body[0..4].copy_from_slice(&(zx::sys::ZX_OK as u32).to_le_bytes());
        body[4..8].copy_from_slice(&HANDLE_PRESENT.to_le_bytes());
        self.server.reply(&request, &body, &mut [device_end.into_handle()])?;
        Ok(fasync::Socket::from_socket(host_end))
    }
}
