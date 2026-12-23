// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One guest, one run of the zenoh transaction matrix, one destroyed guest.
//!
//! Shared by the end-to-end test, which runs a single cycle, and the stress
//! test, which runs several in a row.
//!
//! Two executors are needed and neither can host the other: the guest harness
//! is written against `fuchsia_async`, and zenoh against tokio. So the harness
//! runs on its own thread and hands the endpoint across as a `ClientEnd`, which
//! the shim's own control thread turns into a proxy. The two sides step through
//! the cycle with a pair of channels, because ordering matters: the Fuchsia
//! side has to have declared everything before the guest dials, and the guest
//! cannot be told to run until it has reached its shell.
//!
//! The guest thread reads the console the whole time it is not sending a
//! command. A console nobody reads fills up and blocks the peer mid-case, and
//! the peer's own output, including its per-case verdicts and any panic,
//! reaches this socket and nowhere else. It is forwarded to stderr, which
//! libtest captures and prints only when the test fails, so a passing run says
//! nothing.

use std::{sync::mpsc as std_mpsc, time::Duration};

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

/// The guest peer runs the whole matrix and exits; `--scenario` takes the case
/// to run, and `all` is every case in order.
const PEER_UTIL: &str = "zenoh_vsock_peer";
const ALL_SCENARIOS: &str = "all";

/// Booting a Linux guest and paging a zenoh build off a romfs is slow under TCG.
const BOOT_TIMEOUT: Duration = Duration::from_secs(240);
/// Once the guest is running, opening a session is a handful of round trips.
const TIMEOUT: Duration = Duration::from_secs(120);
/// What one burst of samples is given, on top of the matrix's own budget.
const BURST_TIMEOUT: Duration = Duration::from_secs(300);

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
    /// The guest reached its shell and is waiting to be told what to run.
    Ready,
    /// The command asked for has been sent to the guest shell.
    Started,
    /// Something failed before any of the above.
    Failed(String),
}

/// What the zenoh thread asks the guest thread to run next.
enum Command {
    /// The whole transaction matrix.
    Matrix,
    /// That many sequence-numbered samples on one key.
    Burst(usize),
    /// Nothing more: destroy the guest.
    Finish,
}

/// Boots a guest through `backend`, runs the matrix against it, then one burst
/// per entry of `bursts` carrying that many samples, and destroys it.
///
/// Each burst is a second peer process over the same link, so a cycle that
/// bursts also covers a session being opened, closed and opened again on a
/// transport that has already carried the whole matrix.
///
/// Panics with what went wrong, which is how a `#[test]` fails.
pub fn run_cycle(backend: GuestBackendKind, bursts: &[usize]) {
    let bursts = bursts.to_vec();
    // The guest console is read for as long as the run lasts, so the reader
    // gets the matrix's own budget plus one for each burst. A deadline shorter
    // than the work would stop the reader first and wedge the guest on a full
    // console.
    let pump_timeout =
        zenoh_matrix::responder::MATRIX_TIMEOUT + BURST_TIMEOUT * bursts.len() as u32;
    let (to_zenoh, from_guest) = std_mpsc::channel();
    let (command_tx, command_rx) = std_mpsc::channel();

    // The guest side, on its own fuchsia_async executor.
    let guest_thread = std::thread::Builder::new()
        .name("guest-harness".to_string())
        .spawn(move || {
            let mut executor = fasync::LocalExecutor::new().expect("guest harness executor");
            executor.run_singlethreaded(async move {
                let guest = LinuxGuest::sos();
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

                // Attach to the console before waiting on anything else, so
                // that whatever the guest says while the zenoh side comes up is
                // on the stream this test reads.
                let console = async {
                    let mut console = instance
                        .console()
                        .on_timeout(BOOT_TIMEOUT, || Err(anyhow!("no console from the vmm")))
                        .await?;
                    console.wait_for_shell(BOOT_TIMEOUT).await?;
                    Ok::<GuestConsole, anyhow::Error>(console)
                }
                .await;

                let mut console = match console {
                    Ok(console) => {
                        let _ = to_zenoh.send(FromGuest::Ready);
                        Some(console)
                    }
                    Err(err) => {
                        let _ = to_zenoh.send(FromGuest::Failed(format!("{:?}", err)));
                        None
                    }
                };

                if let Some(console) = console.as_mut() {
                    pump(console, &guest, &to_zenoh, &command_rx, pump_timeout).await;
                }

                // Destroy the guest instead of leaving it for whatever runs
                // next, which launches one of its own.
                drop(console);
                instance.stop().await.expect("stopping the guest");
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

                let host = zenoh_matrix::responder::declare(session)
                    .await
                    .expect("declare the Fuchsia side");

                // The guest may only dial once everything it talks to exists.
                await_guest(&from_guest, FromGuest::Ready);

                let result = drive(&host, &command_tx, &from_guest, &bursts).await;

                // Release the guest, which has been held up for this, before
                // reporting: a panic here must not strand a running vmm.
                let _ = command_tx.send(Command::Finish);
                if let Err(failures) = result {
                    panic!("the transaction matrix failed:\n  {}", failures);
                }
            });
        })
        .expect("spawn the zenoh thread");

    let zenoh_result = zenoh_thread.join();
    // Join the guest thread either way, so its shutdown runs before the test
    // process exits and leaves a vmm behind. The zenoh side is reported first:
    // when both fail it is the one that says what the guest did wrong.
    let guest_result = guest_thread.join();
    zenoh_result.expect("the zenoh side panicked");
    guest_result.expect("the guest side panicked");
}

/// Runs the matrix, and then each burst that was asked for.
///
/// From the guest's `ready` queryable answering onwards the run is ordered by
/// construction, so nothing here is attempted twice.
async fn drive(
    host: &zenoh_matrix::responder::Responder,
    command_tx: &std_mpsc::Sender<Command>,
    from_guest: &std_mpsc::Receiver<FromGuest>,
    bursts: &[usize],
) -> Result<(), String> {
    command_tx.send(Command::Matrix).map_err(|_| "the guest side went away".to_string())?;
    await_guest(from_guest, FromGuest::Started);

    host.wait_for_driver().await?;
    host.wait_until_done(&zenoh_matrix::matrix_done()).await?;
    host.settle(zenoh_matrix::CASES).await;
    let failures = host.failures(zenoh_matrix::CASES);
    if !failures.is_empty() {
        return Err(failures.join("\n  "));
    }

    for (round, count) in bursts.iter().enumerate() {
        // The peer that ran before this one has exited, so each burst is a
        // fresh session over the same link, which its own handshake waits for.
        // Its samples are counted alone, hence forgetting the round before.
        host.forget_burst();
        command_tx
            .send(Command::Burst(*count))
            .map_err(|_| "the guest side went away".to_string())?;
        await_guest(from_guest, FromGuest::Started);

        host.wait_until_done(&zenoh_matrix::burst_done(*count))
            .await
            .map_err(|err| format!("burst {}: {}", round, err))?;
        let failures = host.burst_failures(*count);
        if !failures.is_empty() {
            return Err(format!("burst {}:\n  {}", round, failures.join("\n  ")));
        }
    }

    Ok(())
}

/// Waits for the guest side to reach `expected`, and panics with what it said
/// instead. A guest that cannot get this far has nothing left to test.
fn await_guest(from_guest: &std_mpsc::Receiver<FromGuest>, expected: FromGuest) {
    match (from_guest.recv_timeout(BOOT_TIMEOUT), &expected) {
        (Ok(FromGuest::Ready), FromGuest::Ready) => {}
        (Ok(FromGuest::Started), FromGuest::Started) => {}
        (Ok(FromGuest::Failed(err)), _) => panic!("guest side failed: {}", err),
        (other, _) => {
            panic!("unexpected message from the guest side: {}", label(&other))
        }
    }
}

/// Sends the guest each command as it is asked for, and reads its console the
/// rest of the time.
async fn pump(
    console: &mut GuestConsole,
    guest: &LinuxGuest,
    to_zenoh: &std_mpsc::Sender<FromGuest>,
    command_rx: &std_mpsc::Receiver<Command>,
    timeout: Duration,
) {
    let deadline = fasync::Time::after(timeout.into());
    // The console arrives a byte at a time, so hold a partial line here rather
    // than reporting each read.
    let mut pending = String::new();
    while fasync::Time::now() < deadline {
        match command_rx.try_recv() {
            Ok(Command::Matrix) => {
                let command =
                    guest.test_util_command(PEER_UTIL, &["--scenario", ALL_SCENARIOS]).join(" ");
                if !send(console, &command, to_zenoh).await {
                    return;
                }
            }
            Ok(Command::Burst(count)) => {
                let count = count.to_string();
                let command = guest.test_util_command(PEER_UTIL, &["--burst", &count]).join(" ");
                if !send(console, &command, to_zenoh).await {
                    return;
                }
            }
            Ok(Command::Finish) | Err(std_mpsc::TryRecvError::Disconnected) => break,
            Err(std_mpsc::TryRecvError::Empty) => {}
        }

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

/// Sends one command to the guest shell, and says whether the run may go on.
async fn send(
    console: &mut GuestConsole,
    command: &str,
    to_zenoh: &std_mpsc::Sender<FromGuest>,
) -> bool {
    match console.send_command(command).await {
        Ok(()) => to_zenoh.send(FromGuest::Started).is_ok(),
        Err(err) => {
            let _ = to_zenoh.send(FromGuest::Failed(format!("send command: {:?}", err)));
            false
        }
    }
}

fn label(msg: &Result<FromGuest, std_mpsc::RecvTimeoutError>) -> String {
    match msg {
        Ok(FromGuest::Endpoint(..)) => "an endpoint".into(),
        Ok(FromGuest::Ready) => "ready".into(),
        Ok(FromGuest::Started) => "started".into(),
        Ok(FromGuest::Failed(err)) => format!("failure: {}", err),
        Err(err) => format!("{:?}", err),
    }
}
