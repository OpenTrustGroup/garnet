// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Command execution over a guest console/serial socket. Rust mirror of F31
//! `guest_console.{h,cc}`: write a command, then read until the shell prompt.

use anyhow::{anyhow, Context, Error};
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_zircon as zx;
use futures::io::{AsyncReadExt, AsyncWriteExt};
use std::time::{Duration, Instant};

/// How much of a console transcript a timeout error carries. A guest that fails
/// to reach a marker has usually said why in its last few lines, and the whole
/// boot log would bury them.
const TRANSCRIPT_TAIL_BYTES: usize = 4096;

/// Asks the guest's shell to identify itself. The shell assembles the marker
/// from the format string and its argument, so the echo of the command as it is
/// typed does not contain it: the marker coming back means a shell ran the
/// command rather than that something merely repeated it.
const SHELL_PROBE_COMMAND: &str = r"printf '=== GUEST_SHELL_RE%s ===\n' ADY";

/// What [`SHELL_PROBE_COMMAND`] prints.
const SHELL_PROBE_MARKER: &str = "=== GUEST_SHELL_READY ===";

/// How long an unanswered probe is waited for before it is sent again.
const SHELL_PROBE_INTERVAL: Duration = Duration::from_secs(5);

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

    /// Waits for `marker` as `wait_for_marker` does, but gives up after
    /// `timeout` and reports what the guest wrote instead.
    ///
    /// The vmm hands guest output to this socket alone, and CI captures the
    /// Zircon console rather than the guest's, so a bare timeout leaves no
    /// record of how far the guest got. Quoting the tail of what was read turns
    /// "the marker never came" into the guest's own account of why.
    pub async fn wait_for_marker_with_timeout(
        &mut self,
        marker: &str,
        timeout: Duration,
    ) -> Result<String, Error> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 1024];
        loop {
            if let Some(pos) = self.buffered.find(marker) {
                let end = pos + marker.len();
                let out: String = self.buffered.drain(..end).collect();
                return Ok(out);
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // The read is wrapped rather than the whole wait so that giving up
            // leaves the bytes already read in self.buffered.
            let read = async { Some(self.socket.read(&mut buf).await) }
                .on_timeout(deadline - now, || None)
                .await;
            let count = match read {
                None => break,
                Some(result) => result.context("read console")?,
            };
            if count == 0 {
                return Err(anyhow!(
                    "console closed before marker {:?}{}",
                    marker,
                    self.transcript()
                ));
            }
            self.buffered.push_str(&String::from_utf8_lossy(&buf[..count]));
        }
        Err(anyhow!(
            "marker {:?} not seen in {} seconds{}",
            marker,
            timeout.as_secs(),
            self.transcript()
        ))
    }

    /// Waits until a shell on the far end of this console answers, giving up
    /// after `timeout`.
    ///
    /// The guest announces its shell once, as it boots, and the manager keeps
    /// that guest running for every test that follows, so the second test to run
    /// finds the announcement long gone. Asking the shell to say something works
    /// either way: a guest that has been up for minutes answers at once, and one
    /// that is still booting answers as soon as it has a shell.
    ///
    /// The probe is repeated because console input sent before the guest reads
    /// from the console is discarded rather than queued -- the device has nowhere
    /// to put it until the guest's driver offers a buffer, and the tty discards
    /// what arrives before a reader opens it. Repeating costs a stray line of
    /// shell output and needs no guess about how far along the boot is.
    pub async fn wait_for_shell(&mut self, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + timeout;
        loop {
            self.send_command(SHELL_PROBE_COMMAND).await.context("send the shell probe")?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let attempt = std::cmp::min(remaining, SHELL_PROBE_INTERVAL);
            match self.wait_for_marker_with_timeout(SHELL_PROBE_MARKER, attempt).await {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                }
            }
        }
    }

    /// Describes what the guest has written but not yet been matched against,
    /// for an error message. Empty output is reported as such, because "the
    /// guest said nothing at all" is a different fault from "the guest booted
    /// and stopped somewhere".
    fn transcript(&self) -> String {
        if self.buffered.is_empty() {
            return "; the guest wrote nothing to its console".to_string();
        }
        let start = self.buffered.len().saturating_sub(TRANSCRIPT_TAIL_BYTES);
        let tail = match self.buffered.get(start..) {
            Some(tail) => tail,
            // A tail that starts inside a multi-byte character is not a string
            // slice; the whole buffer always is.
            None => &self.buffered[..],
        };
        format!("; last {} bytes of guest console output: {:?}", tail.len(), tail)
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
