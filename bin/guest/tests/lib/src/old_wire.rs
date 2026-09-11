// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Raw-channel encoding for the old FIDL wire, shared by the hand-written
//! clients and servers the harness needs for the protocols the C++ side serves
//! with the HLCPP bindings.
//!
//! The old wire is a 16-byte transactional header carrying a 32-bit ordinal at
//! offset 12, an inline body padded out to an 8-byte boundary, and handles
//! encoded as a 4-byte presence marker with the real handle in the channel
//! handle table. The modern Rust FIDL runtime only speaks the v2 wire, so these
//! protocols are driven by encoding the old wire directly on a raw channel, as
//! `vmm_lifecycle_shim::guest_controller` does for the vmm's own old-wire
//! protocol.

use anyhow::{anyhow, Error};
use fuchsia_async as fasync;
use fuchsia_zircon::{self as zx, HandleBased, MessageBuf};
use futures::lock::Mutex;
use std::cell::Cell;
use std::os::raw::c_char;

extern "C" {
    // 2018 fdio: opens |path| in the component's namespace and binds |request|
    // to it, encoding the Open on the old FIDL wire that appmgr's `/svc`
    // directory serves. |request| is consumed. Declared here because the shim
    // fuchsia_zircon exposes no fdio.
    fn fdio_service_connect(
        path: *const c_char,
        request: zx::sys::zx_handle_t,
    ) -> zx::sys::zx_status_t;
}

// The 2018 transactional header is {txid u32, reserved0 u32, flags u32, ordinal
// u32}: 16 bytes with the 32-bit ordinal at offset 12.
pub const HEADER_SIZE: usize = 16;
pub const ORDINAL_OFFSET: usize = 12;

// FIDL_HANDLE_PRESENT: a present handle is encoded as 0xffffffff in the bytes,
// with the real handle carried out of band in the channel handle table.
pub const HANDLE_PRESENT: u32 = 0xffff_ffff;

/// Connects to `path`, which must be NUL-terminated, in the component's
/// namespace, and returns the client end of the connection.
pub fn connect_to_service(path: &[u8]) -> Result<zx::Channel, Error> {
    let (client, server) = zx::Channel::create()?;
    // SAFETY: fdio_service_connect takes ownership of the server channel handle
    // and borrows the path for the duration of the call.
    let status = unsafe {
        fdio_service_connect(path.as_ptr() as *const c_char, server.into_handle().into_raw())
    };
    zx::ok(status).map_err(|status| {
        anyhow!("fdio_service_connect({}) failed: {}", String::from_utf8_lossy(path), status)
    })?;
    Ok(client)
}

pub fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    (bytes[offset] as u32)
        | ((bytes[offset + 1] as u32) << 8)
        | ((bytes[offset + 2] as u32) << 16)
        | ((bytes[offset + 3] as u32) << 24)
}

pub fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    (read_u32_le(bytes, offset) as u64) | ((read_u32_le(bytes, offset + 4) as u64) << 32)
}

/// Encodes a message header into the first [`HEADER_SIZE`] bytes of `message`.
fn write_header(message: &mut [u8], txid: u32, ordinal: u32) {
    message[0..4].copy_from_slice(&txid.to_le_bytes());
    message[ORDINAL_OFFSET..HEADER_SIZE].copy_from_slice(&ordinal.to_le_bytes());
}

/// A raw-channel client for an old-wire protocol: owns the channel and the txid
/// counter, and encodes one call at a time.
pub struct OldWireClient {
    // A `Mutex` serializes the two-way calls so a single reply is always in
    // flight, which keeps txid correlation trivial without a client-side
    // dispatcher. The harness makes these calls one at a time anyway.
    channel: Mutex<fasync::Channel>,
    next_txid: Cell<u32>,
}

impl OldWireClient {
    pub fn new(channel: zx::Channel) -> Result<OldWireClient, Error> {
        Ok(OldWireClient {
            channel: Mutex::new(fasync::Channel::from_channel(channel)?),
            next_txid: Cell::new(1),
        })
    }

    fn next_txid(&self) -> u32 {
        let txid = self.next_txid.get();
        // txid 0 is reserved for events on the FIDL wire; skip it on wraparound.
        self.next_txid.set(txid.checked_add(1).unwrap_or(1));
        txid
    }

    /// Encodes a request whose inline body is `body`, which the caller has
    /// already padded to an 8-byte boundary: the 2018 decoder expects the
    /// message to be exactly the aligned inline size and rejects anything else.
    fn encode(&self, txid: u32, ordinal: u32, body: &[u8]) -> Vec<u8> {
        assert!(body.len() % 8 == 0, "old-wire request body must be 8-byte aligned");
        let mut request = vec![0u8; HEADER_SIZE + body.len()];
        write_header(&mut request, txid, ordinal);
        request[HEADER_SIZE..].copy_from_slice(body);
        request
    }

    /// Sends a request that expects no reply.
    pub async fn send(
        &self,
        ordinal: u32,
        body: &[u8],
        handles: &mut [zx::Handle],
    ) -> Result<(), Error> {
        // A one-way request carries txid 0: a non-zero txid means "correlate a
        // reply with this", and there is no reply to correlate. The 2018 server
        // dispatches on the ordinal alone and would accept any value here, but
        // only 0 is conformant.
        let request = self.encode(0, ordinal, body);
        let channel = self.channel.lock().await;
        Ok(channel.write(&request, handles)?)
    }

    /// Sends a request and returns the reply, checking that it correlates with
    /// the request. The reply body starts at [`HEADER_SIZE`].
    pub async fn call(
        &self,
        ordinal: u32,
        body: &[u8],
        handles: &mut [zx::Handle],
    ) -> Result<MessageBuf, Error> {
        let txid = self.next_txid();
        let request = self.encode(txid, ordinal, body);

        let channel = self.channel.lock().await;
        channel.write(&request, handles)?;

        let mut buf = MessageBuf::new();
        channel.recv_msg(&mut buf).await?;

        let bytes = buf.bytes();
        if bytes.len() < HEADER_SIZE {
            return Err(anyhow!("reply to ordinal {} is {} bytes", ordinal, bytes.len()));
        }
        let reply_txid = read_u32_le(bytes, 0);
        if reply_txid != txid {
            return Err(anyhow!("reply txid {} != {}", reply_txid, txid));
        }
        let reply_ordinal = read_u32_le(bytes, ORDINAL_OFFSET);
        if reply_ordinal != ordinal {
            return Err(anyhow!("reply ordinal {} != {}", reply_ordinal, ordinal));
        }
        Ok(buf)
    }

    /// Sends a request whose reply is a single `zx_status_t`, and maps anything
    /// other than `ZX_OK` to an error.
    pub async fn call_for_zx_status(
        &self,
        ordinal: u32,
        body: &[u8],
        handles: &mut [zx::Handle],
    ) -> Result<(), Error> {
        let buf = self.call(ordinal, body, handles).await?;
        let bytes = buf.bytes();
        if bytes.len() < HEADER_SIZE + 4 {
            return Err(anyhow!(
                "reply to ordinal {} carries no status: {} bytes",
                ordinal,
                bytes.len()
            ));
        }
        zx::ok(read_u32_le(bytes, HEADER_SIZE) as zx::sys::zx_status_t)
            .map_err(|status| anyhow!("ordinal {} returned {}", ordinal, status))
    }
}

/// A raw-channel server for an old-wire protocol: owns the server end of a
/// channel the C++ side calls into, and answers one request at a time.
///
/// Only the shape the harness serves is provided, a single method whose reply
/// the server produces on demand, so requests are read rather than dispatched
/// and there is no handler registry.
pub struct OldWireServer {
    channel: fasync::Channel,
}

/// A request read by [`OldWireServer::receive`], holding what is needed to
/// answer it.
pub struct OldWireRequest {
    pub ordinal: u32,
    pub txid: u32,
    pub body: Vec<u8>,
}

impl OldWireServer {
    pub fn new(channel: zx::Channel) -> Result<OldWireServer, Error> {
        Ok(OldWireServer { channel: fasync::Channel::from_channel(channel)? })
    }

    /// Reads the next request. The returned body is everything after the
    /// header, still in wire form.
    pub async fn receive(&self) -> Result<OldWireRequest, Error> {
        let mut buf = MessageBuf::new();
        self.channel.recv_msg(&mut buf).await?;
        let bytes = buf.bytes();
        if bytes.len() < HEADER_SIZE {
            return Err(anyhow!("request is {} bytes", bytes.len()));
        }
        Ok(OldWireRequest {
            ordinal: read_u32_le(bytes, ORDINAL_OFFSET),
            txid: read_u32_le(bytes, 0),
            body: bytes[HEADER_SIZE..].to_vec(),
        })
    }

    /// Answers `request` with `body`, which the caller has already padded to an
    /// 8-byte boundary, and `handles`.
    pub fn reply(
        &self,
        request: &OldWireRequest,
        body: &[u8],
        handles: &mut [zx::Handle],
    ) -> Result<(), Error> {
        assert!(body.len() % 8 == 0, "old-wire reply body must be 8-byte aligned");
        let mut message = vec![0u8; HEADER_SIZE + body.len()];
        write_header(&mut message, request.txid, request.ordinal);
        message[HEADER_SIZE..].copy_from_slice(body);
        Ok(self.channel.write(&message, handles)?)
    }
}
