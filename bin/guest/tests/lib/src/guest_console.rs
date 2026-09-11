// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Command execution over a guest console/serial socket. Rust mirror of F31
//! `guest_console.{h,cc}`: write a command, then read until the shell prompt.

use anyhow::{anyhow, Context, Error};
use fuchsia_async as fasync;
use fuchsia_zircon as zx;
use futures::io::{AsyncReadExt, AsyncWriteExt};

/// A guest console wrapping the async socket returned by `Guest.GetConsole`.
pub struct GuestConsole {
    socket: fasync::Socket,
    // Bytes read from the socket but not yet consumed by a marker. A single read
    // can return data past the marker being awaited (for example a second marker
    // the guest emitted back-to-back); that overshoot is retained here so the
    // next wait_for_marker sees it instead of blocking for fresh data that has
    // already arrived.
    buffered: String,
}

impl GuestConsole {
    /// Wraps a console socket obtained from the guest.
    pub fn new(socket: zx::Socket) -> Result<GuestConsole, Error> {
        Ok(GuestConsole {
            socket: fasync::Socket::from_socket(socket),
            buffered: String::new(),
        })
    }

    /// Sends `command` followed by a newline.
    pub async fn send_command(&mut self, command: &str) -> Result<(), Error> {
        self.socket.write_all(command.as_bytes()).await.context("write command")?;
        self.socket.write_all(b"\n").await.context("write newline")?;
        Ok(())
    }

    /// Reads until `marker` appears, returning everything read up to and
    /// including it. Any bytes read past the marker are retained for the next
    /// call, so callers may wait for a sequence of markers even when the guest
    /// emits them close enough together to land in a single read.
    pub async fn wait_for_marker(&mut self, marker: &str) -> Result<String, Error> {
        let mut buf = [0u8; 1024];
        loop {
            if let Some(pos) = self.buffered.find(marker) {
                let end = pos + marker.len();
                let out: String = self.buffered.drain(..end).collect();
                return Ok(out);
            }
            let count = self.socket.read(&mut buf).await.context("read console")?;
            if count == 0 {
                return Err(anyhow!("console closed before marker {:?}", marker));
            }
            self.buffered.push_str(&String::from_utf8_lossy(&buf[..count]));
        }
    }

    /// Returns whatever the guest has written, waiting for at least one byte.
    ///
    /// The vmm forwards guest userspace output to this socket alone, so a test
    /// that only waits for the markers it expects has no record of what the
    /// guest actually said when something else goes wrong. Draining the console
    /// keeps the guest's own diagnostics available.
    pub async fn read_some(&mut self) -> Result<String, Error> {
        if !self.buffered.is_empty() {
            return Ok(std::mem::take(&mut self.buffered));
        }
        let mut buf = [0u8; 1024];
        let count = self.socket.read(&mut buf).await.context("read console")?;
        if count == 0 {
            return Err(anyhow!("console closed"));
        }
        Ok(String::from_utf8_lossy(&buf[..count]).into_owned())
    }

    /// Reads and discards console output until the socket closes.
    ///
    /// The vmm closes this socket when it destroys the guest, so a test that
    /// asked a guest to stop itself takes this as the first sign that it did.
    /// That matters when the guest's manager relaunches it, because the manager
    /// never reports a state the guest has already left.
    pub async fn wait_until_closed(&mut self) -> Result<(), Error> {
        let mut buf = [0u8; 1024];
        loop {
            // A closed peer reads as end of stream rather than an error here.
            if self.socket.read(&mut buf).await.context("read console")? == 0 {
                return Ok(());
            }
        }
    }

    /// Executes `command` and returns console output up to `prompt`
    /// (F31 `ExecuteBlocking`).
    pub async fn execute_blocking(
        &mut self,
        command: &str,
        prompt: &str,
    ) -> Result<String, Error> {
        self.send_command(command).await?;
        self.wait_for_marker(prompt).await
    }
}
