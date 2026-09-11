// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A zenoh sample crossing from a Linux guest to Fuchsia over real vsock.
//!
//! The link, transport and session tests under //garnet/bin/rust_smoke all run
//! against a fake `HostVsockEndpoint` inside one process. This one uses the real
//! endpoint the out-of-process virtio_vsock device serves, with a booted guest
//! on the other side, so it is the first thing to prove the whole path:
//!
//!   guest zenoh_vsock_peer -> AF_VSOCK -> virtio_vsock device
//!     -> HostVsockEndpoint -> tokio_vsock shim -> zenoh vsock link
//!     -> zenoh session on Fuchsia
//!
//! Two executors are needed and neither can host the other: the guest harness is
//! written against `fuchsia_async`, and zenoh against tokio. So the harness runs
//! on its own thread and hands the endpoint across as a `ClientEnd`, which the
//! shim's own control thread turns into a proxy. The two sides step through the
//! run with a pair of channels, because ordering matters: the Fuchsia side has
//! to be listening before the guest dials, and the guest cannot be told to run
//! until it has reached its shell.
//!
//! The run is repeated against every guest manager in the tree. Which manager
//! launched the guest decides how the endpoint reaches this process — the modern
//! one binds it from the vmm's `Guest` channel, while the open-ddk one forwards
//! the request channel through the vmm on the old wire — so the whole path above
//! is only proven for the manager it was measured on.

use std::{
    sync::{mpsc as std_mpsc, Arc, Mutex},
    time::Duration,
};

use anyhow::anyhow;
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_virtualization::HostVsockEndpointMarker;
use fuchsia_async as fasync;
use fuchsia_async::TimeoutExt;
use futures::future::TryFutureExt;
use guest_test::{EnclosedGuest, GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest};
use tokio::runtime::Builder;

/// The port the Fuchsia side listens on and the guest peer dials by default.
const PORT: u32 = 7447;

const KEY: &str = "otg/zenoh/vsock/e2e";
const PAYLOAD: &str = "hello from the guest";

/// The guest peer publishes once and exits; `--publish` takes the key. The
/// payload comes from the peer's own default, which `PAYLOAD` matches, because
/// the guest's shell cannot pass an argument containing a space -- see
/// `EnclosedGuest::test_util_command`.
const PEER_UTIL: &str = "zenoh_vsock_peer";

/// Printed by the guest's init just before it starts the shell.
const SHELL_READY_MARKER: &str = "=== LINUX_GUEST SHELL READY ===";

/// Booting a Linux guest and paging a zenoh build off a romfs is slow under TCG.
const BOOT_TIMEOUT: Duration = Duration::from_secs(240);
/// Once the guest is running, everything else is a handful of round trips.
const TIMEOUT: Duration = Duration::from_secs(120);
/// The guest peer gives its own session open 60 seconds before it panics, and
/// that panic is the most informative thing the guest can say, so the Fuchsia
/// side has to outlast it.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(120);

/// zenoh's Config is a validated_struct tree serde walks recursively, which
/// overflows the default stack; see the session test next door.
const STACK_SIZE: usize = 16 * 1024 * 1024;

/// A config that listens for the guest and scouts for nobody.
fn config(cid: u32) -> zenoh::Config {
    let mut config = zenoh::Config::default();
    config.insert_json5("mode", "\"peer\"").expect("set the session mode");
    config
        .insert_json5("listen/endpoints", &format!("[\"vsock/{}:{}\"]", cid, PORT))
        .expect("set the vsock endpoint");
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .expect("disable multicast scouting");
    config.insert_json5("scouting/gossip/enabled", "false").expect("disable gossip scouting");
    config
}

/// What the guest thread sends back to the zenoh thread.
enum FromGuest {
    /// The endpoint to install, plus the cid it belongs to.
    Endpoint(ClientEnd<HostVsockEndpointMarker>, u32),
    /// The guest reached its shell and the publish command has been sent.
    Published,
    /// Something failed before either of the above.
    Failed(String),
}

#[test]
fn guest_publishes_a_sample_to_fuchsia_over_vsock() {
    // Sequential rather than one `#[test]` per manager, because each manager
    // runs a single guest at a time and the tests in a binary may run
    // concurrently. This drives the loop itself instead of using
    // `guest_test::run_on_every_backend`, which takes an async scenario: the run
    // below is two threads with their own executors, joined synchronously.
    for backend in guest_test::ALL_BACKENDS {
        eprintln!("zenoh_vsock_e2e_test: running against the {:?} manager", backend);
        publish_a_sample_over_vsock(backend);
    }
}

/// Boots a guest through `backend` and carries one zenoh sample out of it.
fn publish_a_sample_over_vsock(backend: GuestBackendKind) {
    let (to_zenoh, from_guest) = std_mpsc::channel();
    let (listening_tx, listening_rx) = std_mpsc::channel();
    let (done_tx, done_rx) = std_mpsc::channel();

    // The guest side, on its own fuchsia_async executor.
    let guest_thread = std::thread::Builder::new()
        .name("guest-harness".to_string())
        .spawn(move || {
            let mut executor = fasync::LocalExecutor::new().expect("guest harness executor");
            executor.run_singlethreaded(async move {
                let guest = LinuxGuest::new();
                let mut instance = match GuestInstance::start_with(backend, &guest).await {
                    Ok(instance) => instance,
                    Err(err) => {
                        let _ = to_zenoh.send(FromGuest::Failed(format!("launch: {:?}", err)));
                        return;
                    }
                };
                let cid = instance.guest_cid();

                let endpoint = match instance.get_host_vsock_endpoint_client().await {
                    Ok(endpoint) => endpoint,
                    Err(err) => {
                        let _ = to_zenoh.send(FromGuest::Failed(format!("endpoint: {:?}", err)));
                        return;
                    }
                };
                if to_zenoh.send(FromGuest::Endpoint(endpoint, cid)).is_err() {
                    return;
                }

                let result = async {
                    // Attach to the console before waiting on anything else. The
                    // guest is already booting, and the shell marker is a single
                    // line on a stream nobody replays: a console attached after
                    // it has gone by waits for it forever.
                    let mut console = instance
                        .console()
                        .on_timeout(BOOT_TIMEOUT, || Err(anyhow!("no console from the vmm")))
                        .await?;
                    console
                        .wait_for_marker(SHELL_READY_MARKER)
                        .on_timeout(BOOT_TIMEOUT, || {
                            Err(anyhow!("guest never reached its shell"))
                        })
                        .await?;

                    // Only dial once the Fuchsia side is listening.
                    listening_rx
                        .recv_timeout(TIMEOUT)
                        .map_err(|_| anyhow!("zenoh side never began listening"))?;
                    let peer_command =
                        guest.test_util_command(PEER_UTIL, &["--publish", KEY]).join(" ");
                    console
                        .send_command(&peer_command)
                        .map_err(|err| anyhow!("send command: {:?}", err))
                        .await?;
                    Ok::<GuestConsole, anyhow::Error>(console)
                }
                .await;

                let mut console = match result {
                    Ok(console) => {
                        let _ = to_zenoh.send(FromGuest::Published);
                        Some(console)
                    }
                    Err(err) => {
                        let _ = to_zenoh.send(FromGuest::Failed(format!("{:?}", err)));
                        None
                    }
                };

                // The peer publishes from inside the guest, so the guest has to
                // outlive the sample. Stopping it here without waiting kills the
                // vmm within milliseconds of the command reaching the shell, and
                // the subscriber then waits out its whole deadline for a sample
                // nothing is left to send. Wait for the zenoh side to finish,
                // then shut down: a guest left running outlives the test and
                // fails every later one with AlreadyRunning.
                if let Some(console) = console.as_mut() {
                    // Keep reading the guest console while the zenoh side works.
                    // A console nobody reads fills up and blocks the peer
                    // mid-publish, and the peer's own output, including a panic,
                    // reaches this socket and nowhere else. Forward it to stderr,
                    // which libtest captures and prints only when the test fails,
                    // so a passing run says nothing.
                    let deadline = fasync::Time::after(SAMPLE_TIMEOUT.into());
                    // The console arrives a byte at a time, so hold a partial
                    // line here rather than reporting each read.
                    let mut pending = String::new();
                    while done_rx.try_recv().is_err() && fasync::Time::now() < deadline {
                        let chunk = console
                            .read_some()
                            .map_ok(Some)
                            .on_timeout(Duration::from_millis(500), || Ok(None))
                            .await;
                        match chunk {
                            Ok(Some(text)) => {
                                pending.push_str(&text);
                                while let Some(end) = pending.find('\n') {
                                    let line: String = pending.drain(..=end).collect();
                                    let line = line.trim();
                                    if !line.is_empty() {
                                        eprintln!("guest: {}", line);
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                eprintln!("guest console closed: {:?}", err);
                                break;
                            }
                        }
                    }
                    if !pending.trim().is_empty() {
                        eprintln!("guest (partial): {}", pending.trim());
                    }
                }
                let _ = instance.stop().await;
            });
        })
        .expect("spawn the guest harness thread");

    // The zenoh side, on a tokio runtime with a stack big enough for Config.
    let zenoh_thread = std::thread::Builder::new()
        .name("zenoh-host".to_string())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let runtime = Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(STACK_SIZE)
                .enable_all()
                .build()
                .expect("build tokio runtime");

            let (endpoint, cid) = match from_guest.recv_timeout(BOOT_TIMEOUT) {
                Ok(FromGuest::Endpoint(endpoint, cid)) => (endpoint, cid),
                Ok(FromGuest::Failed(err)) => panic!("guest side failed: {}", err),
                other => panic!("unexpected first message from the guest side: {}", label(&other)),
            };
            tokio_vsock::install_endpoint(cid, endpoint);

            runtime.block_on(async move {
                let session = tokio::time::timeout(TIMEOUT, zenoh::open(config(cid)))
                    .await
                    .expect("opening the listening session hung")
                    .expect("open the listening session");

                let received = Arc::new(Mutex::new(Vec::new()));
                let seen = received.clone();
                let _subscriber = tokio::time::timeout(
                    TIMEOUT,
                    session.declare_subscriber(KEY).callback(move |sample| {
                        let text =
                            sample.payload().try_to_string().expect("payload is not text");
                        seen.lock().expect("poisoned").push(text.into_owned());
                    }),
                )
                .await
                .expect("declaring the subscriber hung")
                .expect("declare a subscriber");

                // Only now may the guest dial.
                listening_tx.send(()).expect("the guest side went away");

                match from_guest.recv_timeout(BOOT_TIMEOUT) {
                    Ok(FromGuest::Published) => {}
                    Ok(FromGuest::Failed(err)) => panic!("guest side failed: {}", err),
                    other => panic!("unexpected message from the guest side: {}", label(&other)),
                }

                let started = std::time::Instant::now();
                let deadline = started + SAMPLE_TIMEOUT;
                while received.lock().expect("poisoned").is_empty() {
                    if std::time::Instant::now() >= deadline {
                        panic!(
                            "the guest's sample never reached the Fuchsia subscriber after {:?}",
                            started.elapsed()
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }

                let samples = received.lock().expect("poisoned").clone();
                assert_eq!(samples[0], PAYLOAD, "payload corrupted crossing the guest boundary");
                // Release the guest, which has been held up for this.
                let _ = done_tx.send(());

                let _ = tokio::time::timeout(TIMEOUT, session.close()).await;
            });
        })
        .expect("spawn the zenoh thread");

    let zenoh_result = zenoh_thread.join();
    // Join the guest thread either way, so its shutdown runs before the test
    // process exits and leaves a vmm behind.
    let _ = guest_thread.join();
    zenoh_result.expect("the zenoh side panicked");
}

fn label(msg: &Result<FromGuest, std_mpsc::RecvTimeoutError>) -> String {
    match msg {
        Ok(FromGuest::Endpoint(..)) => "an endpoint".into(),
        Ok(FromGuest::Published) => "published".into(),
        Ok(FromGuest::Failed(err)) => format!("failure: {}", err),
        Err(err) => format!("{:?}", err),
    }
}
