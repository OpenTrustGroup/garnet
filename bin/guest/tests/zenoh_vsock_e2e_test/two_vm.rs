// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Two Linux guests, a zenoh router on Fuchsia between them, and the whole
//! transaction matrix crossing from one guest to the other.
//!
//! The single-guest harness next door puts Fuchsia at one end of the link. Here
//! Fuchsia is in the middle: each guest opens a client session to it over its
//! own vsock device, and every sample, query and reply is routed from one
//! transport to the other. Nothing a guest publishes is consumed on Fuchsia, so
//! a case passes only if the routing tables carried it the whole way.
//!
//! Three threads and no shared executor, for the same reason as the single-guest
//! harness: the guest harness is written against `fuchsia_async` and zenoh
//! against tokio. Each guest gets a thread of its own, and the zenoh thread
//! steps both of them through the run over a pair of channels.
//!
//! The two guests boot one after the other rather than at once. Both load their
//! kernel and root filesystem from the same pair of ramdisks, and the vmm's
//! bootloader reads them through a block fifo the device hands to one client at
//! a time: a second vmm that asks while the first is still loading is refused
//! and exits. So the second guest is not launched until the first has reached
//! its shell.
//!
//! Each guest thread reads its console for as long as the run lasts, forwarding
//! every line to stderr, which libtest prints only when the test fails, and to
//! the zenoh thread, which waits on the lines that mark a step as done.

use std::{sync::mpsc as std_mpsc, thread, time::Duration};

use anyhow::anyhow;
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_virtualization::HostVsockEndpointMarker;
use fuchsia_async as fasync;
use fuchsia_async::TimeoutExt;
use futures::future::TryFutureExt;
use guest_test::{EnclosedGuest, GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest};
use tokio::runtime::Builder;

/// The port both guests dial and the router listens on, once per guest.
const PORT: u32 = 7447;

/// The peer binary in the guest, and the key the smoke publishes on.
const PEER_UTIL: &str = "zenoh_vsock_peer";
const SMOKE_KEY: &str = "otg/2vm/smoke";
const SMOKE_PAYLOAD: &str = "hello-from-the-other-guest";

/// What both ends of the matrix say when they found nothing wrong.
const CLEAN: &str = "0 case(s) failed";

/// Booting two Linux guests at once under TCG is slower than booting one.
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);
/// What one step of the run is given once both guests are up.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a guest console is read before the run is abandoned.
const RUN_TIMEOUT: Duration = Duration::from_secs(900);

/// zenoh's Config is a validated_struct tree serde walks recursively, which
/// overflows the default stack; see the single-guest harness.
const STACK_SIZE: usize = 16 * 1024 * 1024;

/// Which guest table entry a side runs in: `tbox` or `tbox2`
/// (guest_manager_ci.pb.txt). The two entries describe the same guest in two
/// reserved memory regions, so a side differs only in the vmm that runs it and
/// the vsock endpoint that reaches it. Not `sos`: `tbox` takes the `sos`
/// guest's memory region and VHM interrupt (tbox_test.lua), so the two never
/// run at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    First,
    Second,
}

impl Slot {
    fn guest(&self) -> LinuxGuest {
        match self {
            Slot::First => LinuxGuest::tbox(),
            Slot::Second => LinuxGuest::tbox2(),
        }
    }
}

/// What a guest thread sends the zenoh thread.
enum FromGuest {
    /// The endpoint to install, plus the cid it belongs to.
    Endpoint(ClientEnd<HostVsockEndpointMarker>, u32),
    /// The guest reached its shell and is waiting to be told what to run.
    Ready,
    /// The command asked for has been sent to the guest shell.
    Started,
    /// One line the guest printed on its console.
    Line(String),
    /// Something failed before any of the above.
    Failed(String),
}

/// What the zenoh thread asks a guest thread to run next.
enum Command {
    /// Run the peer binary with these arguments.
    Run(Vec<String>),
    /// Nothing more: destroy the guest.
    Finish,
}

/// The channels that drive one guest. Held by the zenoh thread, which is what
/// decides what each guest runs; the guest threads themselves are joined by
/// whoever started them.
struct Side {
    from_guest: std_mpsc::Receiver<FromGuest>,
    commands: std_mpsc::Sender<Command>,
}

/// A config that routes between the two guests and scouts for nobody.
///
/// `router` rather than `peer`: a router is the zenoh node that forwards
/// between the sessions attached to it, which is the whole point of putting
/// Fuchsia in the middle. Scouting is off because neither guest has anything to
/// discover the other with -- this build carries no transport but vsock, and
/// each guest sees only its own device.
fn router_config(cids: &[u32]) -> zenoh::Config {
    let endpoints: Vec<String> =
        cids.iter().map(|cid| format!("\"vsock/{}:{}\"", cid, PORT)).collect();
    let mut config = zenoh::Config::default();
    config.insert_json5("mode", "\"router\"").expect("set the session mode");
    config
        .insert_json5("listen/endpoints", &format!("[{}]", endpoints.join(",")))
        .expect("set the vsock endpoints");
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .expect("disable multicast scouting");
    config.insert_json5("scouting/gossip/enabled", "false").expect("disable gossip scouting");
    config
}

/// Boots both guests, runs everything this test has between them, and destroys
/// them again.
///
/// One sample first, because a single put that does not arrive says what is
/// wrong far more plainly than twenty cases that all fail, and then the whole
/// transaction matrix in both directions. Both run inside one pair of boots:
/// booting a guest is most of what this test costs.
///
/// Panics with what went wrong, which is how a `#[test]` fails.
pub fn run(backend: GuestBackendKind) {
    boot_and(backend, |first, second| {
        smoke(first, second)?;
        matrix(first, second)
    })
}

/// Boots both guests, opens the router, runs `work` between them, and destroys
/// them again.
fn boot_and(backend: GuestBackendKind, work: fn(&Side, &Side) -> Result<(), String>) {
    // The second guest waits on this until the first has booted.
    let (gate, gated) = std_mpsc::channel();
    let (first_thread, first) = spawn_guest(backend, Slot::First, None);
    let (second_thread, second) = spawn_guest(backend, Slot::Second, Some(gated));

    let zenoh_thread = thread::Builder::new()
        .name("zenoh-router".to_string())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let runtime = Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(STACK_SIZE)
                .enable_all()
                .build()
                .expect("build tokio runtime");

            // One guest at a time, and only then the session that listens on
            // both of their endpoints at once.
            let first_cid = install(&first, Slot::First);
            await_ready(&first, Slot::First);
            gate.send(()).expect("release the second guest");
            let second_cid = install(&second, Slot::Second);
            await_ready(&second, Slot::Second);

            runtime.block_on(async move {
                let config = router_config(&[first_cid, second_cid]);
                let session = tokio::time::timeout(STEP_TIMEOUT, zenoh::open(config))
                    .await
                    .expect("opening the router session hung")
                    .expect("open the router session");

                let result = work(&first, &second);

                // Release both guests before reporting: a panic here must not
                // strand a running vmm.
                let _ = first.commands.send(Command::Finish);
                let _ = second.commands.send(Command::Finish);
                let _ = session.close().await;
                if let Err(err) = result {
                    panic!("the two-guest run failed: {}", err);
                }
            });
        })
        .expect("spawn the zenoh thread");

    let zenoh_result = zenoh_thread.join();
    // Join both guest threads either way, so their shutdowns run before the
    // test process exits and leaves a vmm behind. The zenoh side is reported
    // first: when several fail it is the one that says what went wrong.
    let first_result = first_thread.join();
    let second_result = second_thread.join();
    zenoh_result.expect("the zenoh side panicked");
    first_result.expect("the first guest side panicked");
    second_result.expect("the second guest side panicked");
}

/// Publishes one sample from one guest and waits for the other to receive it.
///
/// The subscriber is declared first and its own console line is what says the
/// declaration has been made, so the publisher never runs against a router that
/// has nothing to route to.
///
/// The subscriber is bounded to the one sample it is here for. A subscriber left
/// running keeps the guest shell, and the next command this test types would go
/// to it rather than to the shell; waiting for the line it prints on its way out
/// makes the shell's return the test's own step rather than a matter of timing.
fn smoke(first: &Side, second: &Side) -> Result<(), String> {
    run_peer(second, Slot::Second, &["--subscribe", SMOKE_KEY, "--samples", "1"])?;
    await_line(second, Slot::Second, &format!("subscribed to {}", SMOKE_KEY))?;

    run_peer(first, Slot::First, &["--publish", SMOKE_KEY, "--payload", SMOKE_PAYLOAD])?;
    await_line(first, Slot::First, &format!("published {}", SMOKE_PAYLOAD))?;

    await_line(second, Slot::Second, &format!("received {}", SMOKE_PAYLOAD))?;
    await_line(second, Slot::Second, "subscriber finished")?;
    Ok(())
}

/// Runs the whole transaction matrix from one guest to the other, and then
/// again with the roles swapped, so every case crosses the router in both
/// directions.
fn matrix(first: &Side, second: &Side) -> Result<(), String> {
    round(first, Slot::First, second, Slot::Second)?;
    round(second, Slot::Second, first, Slot::First)
}

/// One run of the matrix, driven from `driver` and answered by `responder`.
///
/// The responder is started first and its own console line is what says its
/// declarations have been made. The driver would otherwise open against a
/// routing domain that has nothing in it, wait out its handshake and report
/// every case as failed.
fn round(
    driver: &Side,
    driver_slot: Slot,
    responder: &Side,
    responder_slot: Slot,
) -> Result<(), String> {
    run_peer(responder, responder_slot, &["--respond"])?;
    await_line(responder, responder_slot, "responding")?;

    run_peer(driver, driver_slot, &["--scenario", "all"])?;
    let driven = await_line(driver, driver_slot, "matrix finished")?;
    let answered = await_line(responder, responder_slot, "responder finished")?;

    // Both ends count the cases they found fault with, and a case is green only
    // when neither did. The failures themselves are on the console lines this
    // test forwards to stderr, which libtest prints when it fails.
    if !driven.contains(CLEAN) {
        return Err(format!("{:?} drove the matrix: {}", driver_slot, driven));
    }
    if !answered.contains(CLEAN) {
        return Err(format!("{:?} answered the matrix: {}", responder_slot, answered));
    }
    Ok(())
}

/// Asks a guest to run the peer binary and waits until the command has been
/// sent to its shell.
fn run_peer(side: &Side, slot: Slot, argv: &[&str]) -> Result<(), String> {
    let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
    side.commands.send(Command::Run(argv)).map_err(|_| format!("{:?} went away", slot))?;
    loop {
        match side.from_guest.recv_timeout(STEP_TIMEOUT) {
            Ok(FromGuest::Started) => return Ok(()),
            Ok(FromGuest::Line(_)) => {}
            Ok(FromGuest::Failed(err)) => return Err(format!("{:?} failed: {}", slot, err)),
            Ok(_) => return Err(format!("{:?} answered out of turn", slot)),
            Err(err) => return Err(format!("{:?}: {:?}", slot, err)),
        }
    }
}

/// Reads a guest's console until it prints a line containing `needle`, and
/// returns that whole line.
fn await_line(side: &Side, slot: Slot, needle: &str) -> Result<String, String> {
    loop {
        match side.from_guest.recv_timeout(STEP_TIMEOUT) {
            Ok(FromGuest::Line(line)) if line.contains(needle) => return Ok(line),
            Ok(FromGuest::Line(_)) => {}
            Ok(FromGuest::Failed(err)) => return Err(format!("{:?} failed: {}", slot, err)),
            Ok(_) => return Err(format!("{:?} answered out of turn", slot)),
            Err(err) => {
                return Err(format!("{:?} never said {:?}: {:?}", slot, needle, err));
            }
        }
    }
}

/// Takes a guest's endpoint out of its channel and installs it in the shim
/// under the cid the harness gave that guest.
fn install(side: &Side, slot: Slot) -> u32 {
    match side.from_guest.recv_timeout(BOOT_TIMEOUT) {
        Ok(FromGuest::Endpoint(endpoint, cid)) => {
            tokio_vsock::install_endpoint(cid, endpoint);
            cid
        }
        Ok(FromGuest::Failed(err)) => panic!("{:?} failed: {}", slot, err),
        other => panic!("{:?} sent {} first", slot, label(&other)),
    }
}

/// Waits until a guest has reached its shell.
fn await_ready(side: &Side, slot: Slot) {
    loop {
        match side.from_guest.recv_timeout(BOOT_TIMEOUT) {
            Ok(FromGuest::Ready) => return,
            Ok(FromGuest::Line(_)) => {}
            Ok(FromGuest::Failed(err)) => panic!("{:?} failed: {}", slot, err),
            other => panic!("{:?} sent {} while booting", slot, label(&other)),
        }
    }
}

/// Boots the guest in `slot` on its own thread, and returns that thread and the
/// channels that drive it.
///
/// A guest given a `gated` channel does not launch until something is sent on
/// it, which is how the second guest is kept off the ramdisks the first is
/// still reading.
fn spawn_guest(
    backend: GuestBackendKind,
    slot: Slot,
    gated: Option<std_mpsc::Receiver<()>>,
) -> (thread::JoinHandle<()>, Side) {
    let (to_zenoh, from_guest) = std_mpsc::channel();
    let (commands, command_rx) = std_mpsc::channel();
    let thread = thread::Builder::new()
        .name(format!("guest-harness-{:?}", slot))
        .spawn(move || {
            if let Some(gated) = gated {
                if gated.recv_timeout(BOOT_TIMEOUT).is_err() {
                    // Whoever would have released this guest is gone, and it
                    // has nothing to talk to.
                    return;
                }
            }
            let mut executor = fasync::LocalExecutor::new().expect("guest harness executor");
            executor.run_singlethreaded(async move {
                let guest = slot.guest();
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
                // that whatever the guest says while the router comes up is on
                // the stream this test reads.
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
                    pump(console, &guest, slot, &to_zenoh, &command_rx).await;
                }

                // Destroy the guest instead of leaving it for whatever runs
                // next, which launches one of its own.
                drop(console);
                instance.stop().await.expect("stopping the guest");
            });
        })
        .expect("spawn a guest harness thread");
    (thread, Side { from_guest, commands })
}

/// Sends a guest each command as it is asked for, and reads its console the
/// rest of the time.
async fn pump(
    console: &mut GuestConsole,
    guest: &LinuxGuest,
    slot: Slot,
    to_zenoh: &std_mpsc::Sender<FromGuest>,
    command_rx: &std_mpsc::Receiver<Command>,
) {
    let deadline = fasync::Time::after(RUN_TIMEOUT.into());
    // The console arrives a byte at a time, so hold a partial line here rather
    // than reporting each read.
    let mut pending = String::new();
    while fasync::Time::now() < deadline {
        match command_rx.try_recv() {
            Ok(Command::Run(argv)) => {
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                let command = guest.test_util_command(PEER_UTIL, &argv).join(" ");
                match console.send_command(&command).await {
                    Ok(()) => {
                        if to_zenoh.send(FromGuest::Started).is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        let _ =
                            to_zenoh.send(FromGuest::Failed(format!("send command: {:?}", err)));
                        return;
                    }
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
                        eprintln!("{:?}: {}", slot, line);
                        if to_zenoh.send(FromGuest::Line(line.to_string())).is_err() {
                            return;
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("{:?} console closed: {:?}", slot, err);
                break;
            }
        }
    }
    if !pending.trim().is_empty() {
        eprintln!("{:?} (partial): {}", slot, pending.trim());
    }
}

fn label(msg: &Result<FromGuest, std_mpsc::RecvTimeoutError>) -> String {
    match msg {
        Ok(FromGuest::Endpoint(..)) => "an endpoint".into(),
        Ok(FromGuest::Ready) => "ready".into(),
        Ok(FromGuest::Started) => "started".into(),
        Ok(FromGuest::Line(line)) => format!("the line {:?}", line),
        Ok(FromGuest::Failed(err)) => format!("failure: {}", err),
        Err(err) => format!("{:?}", err),
    }
}
