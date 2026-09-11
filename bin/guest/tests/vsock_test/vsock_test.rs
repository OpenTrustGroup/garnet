// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: drive the guest vsock util over the console and
//! exercise the matching host protocol, against every guest manager in the tree
//! and both of the vmm's vsock devices. Mirrors F31 `virtio_vsock_tests.cc`
//! `VsockGuestTest.ConnectDisconnect`.
//!
//! The guest util (a port of F31 `linux_main.rs`) connects out to the host on
//! `HOST_PORT` and listens on 8001/8002/8003. The host accepts the guest's
//! connection (TestListen), then connects back to the guest on the other ports
//! (TestBasicReadWrite/TestRead/TestWrite), and verifies the util prints `PASS`.
//! The util is started by writing its command to the guest console rather than by
//! init, so the guest must be booted to its shell first (the `SHELL READY`
//! marker) before the command is sent.
//!
//! On the modern control path the harness describes the guest, so the vsock
//! device is enabled through the launch `GuestConfig`. On the open-ddk path the
//! manager owns the guest configurations, so those launch parameters are
//! ignored: the vsock device is the one the guest's table entry names (see
//! `--vsock-device` in `//garnet/bin/guest/vmm/guest_config.cc`), and the
//! kernel, ramdisk and the disk holding the vsock util come from the
//! `linux_guest` package's guest.cfg.
//!
//! The open-ddk half is the coverage for
//! `virtualization.GuestController.GetHostVsockEndpoint`. On that path the
//! manager forwards the request channel to the vmm, which forwards it to
//! whichever device it built, so the endpoint the host binds has crossed two
//! old-wire hops before it is spoken to. That routing is what the test proves,
//! by registering a host listener and carrying a connection over it.
//!
//! The second scenario covers the vmm's in-process vsock device, which only the
//! open-ddk manager's guest table selects. That device serves the fork of the
//! vsock protocols in `//garnet/public/lib/virtualization/fidl`, whose
//! `HostVsockEndpoint` has `Listen` and `Close` but no `Connect`: the host can
//! accept a connection the guest opens and cannot open one of its own. So the
//! guest runs the util's `guest_initiated_test` rather than `integration_test`,
//! which would block forever waiting for the host to connect back. What is left
//! is still the whole path that device has to get right -- the endpoint routed
//! out of the vmm, an acceptor registered on a host port, the guest's connection
//! accepted onto a socket, and a payload carried over it and acknowledged.

use anyhow::{anyhow, Context, Error};
use fidl::endpoints::create_request_stream;
use fidl_fuchsia_virtualization::{
    HostVsockAcceptorMarker, HostVsockAcceptorRequest, HostVsockEndpointProxy,
};
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_syslog as syslog;
use fuchsia_zircon as zx;
use futures::io::{AsyncReadExt, AsyncWriteExt};
use futures::{TryFutureExt, TryStreamExt};
use guest_test::{EnclosedGuest, GuestBackendKind, GuestInstance, LinuxGuest};
use std::time::Duration;

// Host port the guest's client connects to.
const HOST_PORT: u32 = 8000;
// Guest ports the host connects back to (the guest listens on these).
const GUEST_PORT_BASIC: u32 = 8001;
const GUEST_PORT_READ: u32 = 8002;
const GUEST_PORT_WRITE: u32 = 8003;

// The guest's `test_read_write` writes 4 * TEST_DATA_LEN then reads one byte back.
const TEST_DATA_LEN: usize = 60000;
const TEST_DATA_TOTAL: usize = 4 * TEST_DATA_LEN;
// The value the peer of `test_read_write` writes back.
const ACK_BYTE: u8 = 42;

const SHELL_READY_MARKER: &str = "=== LINUX_GUEST SHELL READY ===";
/// The test utility the guest runs, and the subcommand for each device: the
/// whole protocol on the out-of-process one, and only the connection the guest
/// opens itself on the in-process one.
const UTIL: &str = "virtio_vsock_test_util";
const UTIL_ARG: &str = "integration_test";
const LEGACY_UTIL_ARG: &str = "guest_initiated_test";

// Peer of the guest's `test_read_write`: read the 240 000-byte payload, then
// write a single ACK byte back.
async fn host_read_then_ack(socket: &mut fasync::Socket) -> Result<(), Error> {
    let mut buf = vec![0u8; TEST_DATA_TOTAL];
    socket.read_exact(&mut buf).await.context("read test payload")?;
    socket.write_all(&[ACK_BYTE]).await.context("write ack byte")?;
    Ok(())
}

// Opens a host->guest connection to `guest_port` via HostVsockEndpoint.Connect.
async fn connect_guest(
    endpoint: &HostVsockEndpointProxy,
    guest_port: u32,
) -> Result<fasync::Socket, Error> {
    let socket = endpoint
        .connect(guest_port)
        .await
        .with_context(|| format!("Connect({}) FIDL call", guest_port))?
        .map_err(|raw| {
            anyhow!("Connect({}) returned {:?}", guest_port, zx::Status::from_raw(raw))
        })?;
    Ok(fasync::Socket::from_socket(socket))
}

/// Runs the vsock protocol against the already-launched `instance`, returning
/// once the guest util has reported `PASS`. The caller launches and stops the
/// guest, so one protocol run covers either manager.
async fn vsock_protocol(guest: &LinuxGuest, instance: &mut GuestInstance) -> Result<(), Error> {
    // Register the host listener on 8000 before the guest runs the util, so the
    // acceptor is in place when the guest's client connects.
    let endpoint = instance.get_host_vsock_endpoint().await.context("host vsock endpoint")?;
    let (acceptor, mut acceptor_stream) =
        create_request_stream::<HostVsockAcceptorMarker>().context("acceptor request stream")?;
    endpoint
        .listen(HOST_PORT, acceptor)
        .await
        .context("Listen FIDL call")?
        .map_err(|raw| anyhow!("Listen returned {:?}", zx::Status::from_raw(raw)))?;

    // Boot to the guest shell, then send the util command over the console.
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .context("guest console served by the vmm")?;
    console
        .wait_for_marker(SHELL_READY_MARKER)
        .on_timeout(Duration::from_secs(180), || Err(anyhow!("guest never reached its shell")))
        .await
        .context("guest shell ready")?;
    let command = guest.test_util_command(UTIL, &[UTIL_ARG]).join(" ");
    console.send_command(&command).await.context("send util command over console")?;

    // Host side: the peer of the guest's run_integration_test, in the same
    // order the guest drives it.
    let protocol = async {
        // TestListen: accept the guest's connection to 8000 and run the
        // read-then-ack peer of test_read_write.
        let request = acceptor_stream
            .try_next()
            .await
            .context("acceptor request stream")?
            .ok_or_else(|| anyhow!("acceptor stream closed before Accept"))?;
        let HostVsockAcceptorRequest::Accept { responder, .. } = request;
        let (host_end, device_end) =
            zx::Socket::create(zx::SocketOpts::STREAM).context("create socket pair")?;
        responder.send(&mut Ok(device_end)).context("Accept response")?;
        host_read_then_ack(&mut fasync::Socket::from_socket(host_end)).await?;

        // TestBasicReadWrite: host connects to guest 8001; guest runs
        // test_read_write, so the host reads the payload and acks.
        host_read_then_ack(&mut connect_guest(&endpoint, GUEST_PORT_BASIC).await?).await?;

        // TestRead: host connects to guest 8002; the guest writes until the
        // host closes, so read a little then drop the socket.
        {
            let mut socket = connect_guest(&endpoint, GUEST_PORT_READ).await?;
            let mut buf = [0u8; 16];
            let _ = socket.read(&mut buf).await.context("read from guest 8002")?;
        }

        // TestWrite: host connects to guest 8003; the guest reads one byte then
        // closes, so write a byte and tolerate the peer close.
        {
            let mut socket = connect_guest(&endpoint, GUEST_PORT_WRITE).await?;
            let _ = socket.write_all(&[0u8]).await;
        }

        Ok::<(), Error>(())
    };

    // The util prints PASS once run_integration_test completes.
    let pass = console.wait_for_marker("PASS");

    let (_pass, ()) = futures::future::try_join(
        pass.map_err(|e| anyhow!("waiting for PASS over console: {}", e)),
        protocol,
    )
    .on_timeout(Duration::from_secs(180), || Err(anyhow!("timed out on vsock integration test")))
    .await?;
    Ok(())
}

/// The guest-initiated half of `vsock_protocol`, spoken over the old-wire
/// endpoint the in-process vsock device serves. The caller has to have launched
/// `instance` onto that device.
async fn legacy_vsock_protocol(
    guest: &LinuxGuest,
    instance: &mut GuestInstance,
) -> Result<(), Error> {
    // Register the host listener before the guest runs the util, so the acceptor
    // is in place when the guest's client connects.
    let endpoint =
        instance.get_openddk_host_vsock_endpoint().await.context("host vsock endpoint")?;
    let acceptor = endpoint.listen(HOST_PORT).await.context("Listen")?;

    // Boot to the guest shell, then send the util command over the console.
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .context("guest console served by the vmm")?;
    console
        .wait_for_marker(SHELL_READY_MARKER)
        .on_timeout(Duration::from_secs(180), || Err(anyhow!("guest never reached its shell")))
        .await
        .context("guest shell ready")?;
    let command = guest.test_util_command(UTIL, &[LEGACY_UTIL_ARG]).join(" ");
    console.send_command(&command).await.context("send util command over console")?;

    // Host side: accept the guest's connection to HOST_PORT and run the
    // read-then-ack peer of the util's test_read_write.
    let protocol = async {
        let mut socket = acceptor.accept_socket().await.context("accept the guest connection")?;
        host_read_then_ack(&mut socket).await
    };

    // The util prints PASS once its connection has been acknowledged.
    let pass = console.wait_for_marker("PASS");

    let (_pass, ()) = futures::future::try_join(
        pass.map_err(|e| anyhow!("waiting for PASS over console: {}", e)),
        protocol,
    )
    .on_timeout(Duration::from_secs(180), || Err(anyhow!("timed out on the vsock test")))
    .await?;

    // Unregister the listener while the vmm is still up, so the device tears the
    // acceptor down rather than seeing its channel close underneath it.
    endpoint.close(HOST_PORT).await.context("Close")?;
    Ok(())
}

/// Boots a Linux guest through `backend` and runs the vsock protocol over it.
async fn run_vsock_scenario(backend: GuestBackendKind) -> Result<(), Error> {
    let guest = LinuxGuest::new();
    let mut instance = GuestInstance::start_with(backend, &guest)
        .on_timeout(Duration::from_secs(40), || Err(anyhow!("timed out awaiting launch")))
        .await?;
    log::info!("vsock_test: guest launched (cid {})", instance.guest_cid());

    vsock_protocol(&guest, &mut instance).await.map_err(|err| anyhow!("{:?}", err))?;
    log::info!("vsock_test: guest<->host vsock integration test passed");

    // Return the manager to idle so the next backend, and the next
    // sequentially-run guest test, can Launch.
    instance.stop().await
}

/// Boots a Linux guest onto the in-process vsock device and runs the
/// guest-initiated scenario over it.
///
/// Only the open-ddk manager can select that device, so this runs on that
/// backend alone rather than through `run_on_every_backend`.
async fn run_legacy_vsock_scenario() -> Result<(), Error> {
    let guest = LinuxGuest::new().with_legacy_vsock();
    let mut instance = GuestInstance::start_with(GuestBackendKind::OpenDdk, &guest)
        .on_timeout(Duration::from_secs(40), || Err(anyhow!("timed out awaiting launch")))
        .await?;
    log::info!("vsock_test: legacy-device guest launched (cid {})", instance.guest_cid());

    legacy_vsock_protocol(&guest, &mut instance).await.map_err(|err| anyhow!("{:?}", err))?;
    log::info!("vsock_test: guest->host vsock test passed on the in-process device");

    instance.stop().await
}

#[test]
fn linux_guest_vsock_integration_test() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    // Both devices in one #[test]: the tests in a binary may run concurrently,
    // and each manager runs a single guest at a time (see
    // `guest_test::run_on_every_backend`). Both run even after the other fails,
    // so a change that breaks both is reported as breaking both.
    executor.run_singlethreaded(async {
        let mut failures = Vec::new();
        if let Err(err) = guest_test::run_on_every_backend(run_vsock_scenario).await {
            failures.push(format!("out-of-process vsock device: {:#}", err));
        }
        if let Err(err) = run_legacy_vsock_scenario().await {
            failures.push(format!("in-process vsock device: {:#}", err));
        }
        assert!(failures.is_empty(), "{}", failures.join("; "));
    });
}
