// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target integration test: drive the guest vsock util over the console and
//! exercise the matching host protocol, against every guest manager in the tree.
//! Mirrors F31 `virtio_vsock_tests.cc` `VsockGuestTest.ConnectDisconnect`.
//!
//! The guest util (a port of F31 `linux_main.rs`) connects out to the host on
//! `HOST_PORT` and listens on 8001/8002/8003. The host accepts the guest's
//! connection (TestListen), then connects back to the guest on the other ports
//! (TestBasicReadWrite/TestRead/TestWrite), and verifies the util prints `PASS`.
//! The util is started by writing its command to the guest console rather than by
//! init, so the test waits for a shell to answer on that console before it sends
//! the command.
//!
//! On the modern control path the harness describes the guest, so the vsock
//! device is enabled through the launch `GuestConfig`. On the guest_manager
//! path the manager owns the guest configurations, so those launch parameters
//! are ignored: the vsock device is the one the guest's table entry names (see
//! `setVsockDevice` in `//garnet/bin/guest/guest_config.h`), and the kernel,
//! ramdisk and the test util come from the entry's own bootloader description
//! and the REE rootfs it boots.
//!
//! The guest_manager half is the coverage for
//! `virtualization.GuestController.GetHostVsockEndpoint`. On that path the
//! manager forwards the request channel to the vmm, which forwards it to
//! whichever device it built, so the endpoint the host binds has crossed two
//! old-wire hops before it is spoken to. That routing is what the test proves,
//! by registering a host listener and carrying a connection over it.
//!
//! The vmm's other vsock device, the in-process one, is not covered end to end
//! here. There is one Linux guest to run against -- the sos guest, which this
//! test launches -- and its table entry names one of the two devices. It names
//! the out-of-process device, because that is the path this tree added;
//! the in-process device keeps the unit coverage it has always had in
//! `//garnet/lib/machina:machina_unittests`.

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

/// The test utility the guest runs, and the subcommand that drives the whole
/// protocol.
const UTIL: &str = "virtio_vsock_test_util";
const UTIL_ARG: &str = "integration_test";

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

/// Runs the vsock protocol against the attached `instance`, returning once the
/// guest util has reported `PASS`. The caller attaches to the guest, so one
/// protocol run covers either manager.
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

    // Reach the guest shell, then send the util command over the console.
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .context("guest console served by the vmm")?;
    console
        .wait_for_shell(Duration::from_secs(180))
        .await
        .context("guest never reached its shell")?;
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
        log::info!("vsock_test: accepted the guest connection to {}", HOST_PORT);
        let (host_end, device_end) =
            zx::Socket::create(zx::SocketOpts::STREAM).context("create socket pair")?;
        responder.send(&mut Ok(device_end)).context("Accept response")?;
        host_read_then_ack(&mut fasync::Socket::from_socket(host_end)).await?;
        log::info!("vsock_test: TestListen done");

        // TestBasicReadWrite: host connects to guest 8001; guest runs
        // test_read_write, so the host reads the payload and acks.
        host_read_then_ack(&mut connect_guest(&endpoint, GUEST_PORT_BASIC).await?).await?;
        log::info!("vsock_test: TestBasicReadWrite done");

        // TestRead: host connects to guest 8002; the guest writes until the
        // host closes, so read a little then drop the socket.
        {
            let mut socket = connect_guest(&endpoint, GUEST_PORT_READ).await?;
            let mut buf = [0u8; 16];
            let _ = socket.read(&mut buf).await.context("read from guest 8002")?;
        }
        log::info!("vsock_test: TestRead done");

        // TestWrite: host connects to guest 8003; the guest reads one byte then
        // closes, so write a byte and tolerate the peer close.
        {
            let mut socket = connect_guest(&endpoint, GUEST_PORT_WRITE).await?;
            let _ = socket.write_all(&[0u8]).await;
        }
        log::info!("vsock_test: TestWrite done");

        Ok::<(), Error>(())
    };

    // The util prints PASS once run_integration_test completes. Its own timeout is
    // the shorter one, so that a guest that stops partway reports what it printed
    // rather than leaving the outer timeout to say only that time ran out.
    let pass = console.wait_for_marker_with_timeout("PASS", Duration::from_secs(180));

    let (_pass, ()) = futures::future::try_join(
        pass.map_err(|e| anyhow!("waiting for PASS over console: {}", e)),
        protocol,
    )
    .on_timeout(Duration::from_secs(210), || Err(anyhow!("timed out on vsock integration test")))
    .await?;
    Ok(())
}

/// Launches a Linux guest through `backend`, runs the vsock protocol over it,
/// and destroys it again, so the next test starts from a guest that has just
/// booted rather than from whatever this one left behind.
async fn run_vsock_scenario(backend: GuestBackendKind) -> Result<(), Error> {
    let guest = LinuxGuest::sos();
    let mut instance = GuestInstance::start_with(backend, &guest)
        .on_timeout(Duration::from_secs(90), || Err(anyhow!("timed out awaiting the guest")))
        .await?;
    log::info!("vsock_test: guest running (cid {})", instance.guest_cid());

    let result = vsock_protocol(&guest, &mut instance).await.map_err(|err| anyhow!("{:?}", err));

    // Destroy the guest whether the protocol passed or not: a guest left behind
    // by a failing test would be inherited by the next one.
    instance.stop().await.context("stopping the guest")?;
    result?;
    log::info!("vsock_test: guest<->host vsock integration test passed");

    Ok(())
}

#[test]
fn linux_guest_vsock_integration_test() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(run_vsock_scenario)
            .await
            .unwrap_or_else(|err| panic!("out-of-process vsock device: {:#}", err));
    });
}
