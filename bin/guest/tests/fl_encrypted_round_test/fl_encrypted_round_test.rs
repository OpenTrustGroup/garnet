// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Encrypted federated learning between two Linux guests at once.
//!
//! An edge guest and an aggregator guest each run `fl_vm` (see
//! //garnet/bin/key_manager/fl_vm), with their own development identity on a
//! disk of their own. The edge is the `tbox` test guest and the aggregator
//! `tbox2`, whose configurations attach those disks
//! (//garnet/bin/guest/sos/qemu). This test is the host between them:
//!
//!   edge (tbox)        --vsock <cid>:7447--\
//!                                           zenoh router (here) --loopback 2:7450-- Key Manager
//!   aggregator (tbox2) --vsock <cid>:7447--/
//!
//! The CIDs are the ones the harness gives each guest's host-side endpoint.
//!
//! Both guests take the round key from the Key Manager, which runs at boot in
//! the sys environment, and then exchange only ciphertext through the router.
//! The router taps every message of the round as it passes, which is what lets
//! the test check that no plaintext model data crossed the bus: each plaintext
//! carries a canary string, and no tapped message may contain it. The router
//! also keeps publishing junk on the keys the VMs listen on, which they must
//! skip: the bus is untrusted, and a stray message may not end the round.
//!
//! The edge trains over several rounds and prints its loss on its local data
//! before each round and for the final model; the test requires the loss to
//! fall every round, so the model really learns from the encrypted exchange.
//! Each test trains one of fl_vm's models: the tiny LoRA adapter `lora8`;
//! `llama`, stories260K fine-tuned by llama.cpp (fl_llama) in the guest, whose
//! edge also reports its loss on held-out text; or `llama-ffi`, the same with
//! llama.cpp linked into fl_vm. The tests boot the same
//! guests, so run them one at a time: name one with --exact, as each CI entry
//! does, or pass --test-threads=1. The binary cannot serialize them itself:
//! built with -Zpanic_abort_tests, it runs each test in a process of its own.
//!
//! Each guest is driven from its own thread on its own `fuchsia_async`
//! executor, and the router runs on a tokio runtime, as in
//! zenoh_vsock_e2e_test. Guests are told to start only once both have reached
//! their shell and the router is listening on their endpoints.
//!
//! The two guests boot one after the other, as in zenoh_vsock_e2e_test's
//! two_vm.rs: both load their kernel and root filesystem from the same
//! ramdisks, through a block fifo the device hands to one client at a time, so
//! the aggregator is not launched until the edge has reached its shell. They
//! then run the round at the same time.

use std::{
    sync::{mpsc as std_mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::anyhow;
use fidl::endpoints::{create_endpoints, ClientEnd};
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HOST_CID};
use fuchsia_async as fasync;
use fuchsia_async::TimeoutExt;
use fuchsia_zircon as zx;
use futures::future::TryFutureExt;
use guest_test::{EnclosedGuest, GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest};
use tokio::runtime::Builder;
use zenoh::sample::Locality;

/// The port the router listens on for guests, which `fl_vm` dials by default.
const GUEST_PORT: u32 = 7447;

/// The Key Manager's port on the loopback endpoint; see
/// //garnet/bin/key_manager/src/main.rs.
const KEY_MANAGER_PORT: u32 = key_manager::VSOCK_PORT;


/// Everything the round publishes.
const ROUND_TAP: &str = "otg/fl/**";
const EDGE_DELTA_KEY: &str = "otg/fl/delta/edge";
const GLOBAL_KEY: &str = "otg/fl/global";

/// Where the router keeps publishing junk while the round runs: the bus is
/// untrusted, so a stray frame on any key the VMs listen on must be skipped,
/// not end the round. One looks like a frame and one does not.
const JUNK_KEYS: [&str; 3] = ["otg/fl/delta/intruder", GLOBAL_KEY, "otg/fl/done/edge"];
const JUNK_PERIOD: Duration = Duration::from_millis(500);

/// What `fl_vm` puts in every plaintext; see its main.rs.
const CANARY: &[u8] = b"SDT41-PLAINTEXT-CANARY";
/// Training rounds `fl_vm` runs; both roles are told so on the command line.
const ROUNDS: usize = 3;

/// The whole test: two guests booting one after the other under TCG, each
/// paging a zenoh build off a romfs, and the round. Every wait below takes what
/// is left of it, and it stays 120 s inside the CI entry's 900 s, which is
/// what stopping both guests and printing the diagnostics after a hang are
/// given, so a hang ends here rather than in a kill.
const DEADLINE: Duration = Duration::from_secs(780);
/// As DEADLINE, for the llama models, whose edge trains for minutes each round
/// under TCG; it stays 120 s inside their CI entries' 1500 s.
const LLAMA_DEADLINE: Duration = Duration::from_secs(1380);
/// For stopping a guest once the test is over. The two guests stop on their
/// own threads at once, inside what DEADLINE leaves of the CI entry.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
/// For a single router step that should be quick.
const TIMEOUT: Duration = Duration::from_secs(60);

/// What is left of `deadline`.
fn left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// A router step's timeout: [`TIMEOUT`], but never past `deadline`.
fn step_timeout(deadline: Instant) -> Duration {
    TIMEOUT.min(left(deadline))
}

/// zenoh's Config overflows a default stack; see the session test.
const STACK_SIZE: usize = 16 * 1024 * 1024;

/// The two VMs of a federated-learning round and the test guests that play
/// them; see //garnet/bin/guest_manager/data/guest_manager_ci.pb.txt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vm {
    /// The edge, in the guest table's `tbox` entry (tbox_test.lua: the edge's
    /// identity).
    Edge,
    /// The aggregator, in the guest table's `tbox2` entry (tbox2_test.lua: the
    /// aggregator's identity).
    Aggregator,
}

impl Vm {
    /// The role `fl_vm` plays (its --role) and prints.
    fn role(&self) -> &'static str {
        match self {
            Vm::Edge => "edge",
            Vm::Aggregator => "aggregator",
        }
    }

    fn guest(&self) -> LinuxGuest {
        match self {
            Vm::Edge => LinuxGuest::tbox(),
            Vm::Aggregator => LinuxGuest::tbox2(),
        }
    }

    /// Whether `line` is the last one `fl_vm` prints in this role.
    fn is_done(&self, line: &str) -> bool {
        line == format!("fl-vm: {}: done", self.role())
    }
}

extern "C" {
    // zx_status_t fdio_service_connect(const char* path, zx_handle_t request);
    fn fdio_service_connect(path: *const std::os::raw::c_char, request: zx::sys::zx_handle_t)
        -> zx::sys::zx_status_t;
}

/// The vsock loopback endpoint in this test's environment, on which the Key
/// Manager listens. Not bound to an executor: the vsock shim binds it.
fn loopback_endpoint() -> Result<ClientEnd<HostVsockEndpointMarker>, String> {
    use zx::HandleBased;
    let (client, server) = create_endpoints::<HostVsockEndpointMarker>()
        .map_err(|e| format!("channel pair: {:?}", e))?;
    let path = std::ffi::CString::new("/svc/fuchsia.virtualization.HostVsockEndpoint")
        .expect("the path has no NUL");
    // SAFETY: fdio_service_connect takes ownership of the channel handle.
    let status =
        unsafe { fdio_service_connect(path.as_ptr(), server.into_channel().into_raw()) };
    zx::Status::ok(status)
        .map_err(|e| format!("connect to the loopback HostVsockEndpoint: {:?}", e))?;
    Ok(client)
}

/// The host's router: listens for both guests and connects to the Key Manager.
fn router_config(cids: &[u32]) -> Result<zenoh::Config, String> {
    let mut config = zenoh::Config::default();
    let listen: Vec<String> =
        cids.iter().map(|cid| format!("\"vsock/{}:{}\"", cid, GUEST_PORT)).collect();
    let listen = format!("[{}]", listen.join(", "));
    let connect = format!("[\"vsock/{}:{}\"]", HOST_CID, KEY_MANAGER_PORT);
    for (key, value) in [
        ("mode", "\"router\""),
        ("listen/endpoints", listen.as_str()),
        ("connect/endpoints", connect.as_str()),
        ("scouting/multicast/enabled", "false"),
        ("scouting/gossip/enabled", "false"),
    ] {
        config.insert_json5(key, value).map_err(|e| format!("set {}: {}", key, e))?;
    }
    Ok(config)
}

/// What a guest thread tells the router thread.
enum FromGuest {
    Endpoint(ClientEnd<HostVsockEndpointMarker>, u32),
    /// The guest reached its shell and waits to be told to start.
    Ready,
    /// The guest's part of the round finished; the console lines it printed.
    Done(Vm, Vec<String>),
    Failed(String),
}

/// Boots `vm`'s guest, runs `fl_vm` in it once the router is listening, and
/// reports what it printed. Returns once told the test is over, having stopped
/// the guest. Nothing here may panic: these binaries abort on a panic, which
/// would leave both guests running.
///
/// A guest given `gated` launches only once something arrives on it, and one
/// given `booted` sends on it once it has reached its shell: that is how the
/// aggregator is kept off the ramdisks the edge is still reading.
fn drive_guest(
    vm: Vm,
    model: &'static str,
    deadline: Instant,
    to_router: std_mpsc::Sender<FromGuest>,
    gated: Option<std_mpsc::Receiver<()>>,
    booted: Option<std_mpsc::Sender<()>>,
    start: std_mpsc::Receiver<()>,
    finish: std_mpsc::Receiver<()>,
) {
    if let Some(gated) = gated {
        if gated.recv_timeout(left(deadline)).is_err() {
            let _ = to_router.send(FromGuest::Failed(format!(
                "{}: the other guest never booted",
                vm.role()
            )));
            return;
        }
    }
    let mut executor = fasync::LocalExecutor::new().expect("guest harness executor");
    executor.run_singlethreaded(async move {
        let fail = |what: String| {
            let _ = to_router.send(FromGuest::Failed(format!("{}: {}", vm.role(), what)));
        };
        let guest = vm.guest();
        // Each step goes to stderr, which the test prints only if it fails.
        let started = std::time::Instant::now();
        let step = |what: &str| eprintln!("{}: {} after {:?}", vm.role(), what, started.elapsed());
        let launch = GuestInstance::start_with(GuestBackendKind::GuestManager, &guest)
            .on_timeout(left(deadline), || Err(anyhow!("timed out")));
        let mut instance = match launch.await {
            Ok(instance) => instance,
            Err(err) => return fail(format!("launch: {:?}", err)),
        };
        step("launched");

        // Attach to the console before anything else, so that nothing the
        // guest prints while the test sets up is missed.
        let cid = instance.guest_cid();
        let result = async {
            let mut console = instance
                .console()
                .on_timeout(left(deadline), || Err(anyhow!("no console from the vmm")))
                .await?;
            step("console attached");
            let endpoint = instance
                .get_host_vsock_endpoint_client()
                .on_timeout(left(deadline), || Err(anyhow!("timed out")))
                .await
                .map_err(|e| anyhow!("endpoint: {:?}", e))?;
            to_router
                .send(FromGuest::Endpoint(endpoint, cid))
                .map_err(|_| anyhow!("the router went away"))?;
            step("endpoint handed to the router");
            console.wait_for_shell(left(deadline)).await?;
            step("shell ready");
            if let Some(booted) = &booted {
                let _ = booted.send(());
            }
            to_router.send(FromGuest::Ready).map_err(|_| anyhow!("the router went away"))?;
            start.recv_timeout(left(deadline)).map_err(|_| anyhow!("the router never started"))?;
            let rounds = ROUNDS.to_string();
            let command = guest
                .test_util_command("fl_vm", &["--role", vm.role(), "--model", model, "--rounds", &rounds])
                .join(" ");
            console.send_command(&command).map_err(|e| anyhow!("send command: {:?}", e)).await?;
            step("fl_vm started");
            read_until_done(&mut console, vm, deadline).await
        }
        .await;
        match result {
            Ok(lines) => {
                let _ = to_router.send(FromGuest::Done(vm, lines));
            }
            Err(err) => fail(format!("{:?}", err)),
        }

        // The other guest may still need this one's router connection, so stop
        // only when the test is over: when told, or when the test drops the
        // sender. A guest left running fails every later launch of its entry.
        let _ = finish.recv();
        let _ = instance.stop().on_timeout(STOP_TIMEOUT, || Err(anyhow!("timed out"))).await;
    });
}

/// Reads `fl_vm`'s console lines until its last line, or a failure. Every line
/// also goes to stderr, which libtest prints only for a failing test.
async fn read_until_done(
    console: &mut GuestConsole,
    vm: Vm,
    deadline: Instant,
) -> Result<Vec<String>, anyhow::Error> {
    let mut lines = Vec::new();
    // The console arrives a byte at a time; hold a partial line here.
    let mut pending = String::new();
    while Instant::now() < deadline {
        let chunk = console
            .read_some()
            .map_ok(Some)
            .on_timeout(Duration::from_millis(500), || Ok(None))
            .await
            .map_err(|e| anyhow!("console closed: {:?}", e))?;
        if let Some(text) = chunk {
            pending.push_str(&text);
        }
        while let Some(end) = pending.find('\n') {
            let line: String = pending.drain(..=end).collect();
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            eprintln!("{}: {}", vm.role(), line);
            let failed = line.contains("fl-vm: FAILED") || line.contains("panicked");
            let done = vm.is_done(&line);
            lines.push(line);
            if failed {
                return Err(anyhow!("fl_vm failed: {:?}", lines));
            }
            if done {
                return Ok(lines);
            }
        }
    }
    Err(anyhow!("fl_vm did not finish by the test's deadline: {:?}", lines))
}

/// Runs fl_vm's whole training with `model` in both guests, and checks what
/// holds for every model: the edge's loss falls every round, the aggregator
/// decrypted every update, and only ciphertext crossed the bus. Returns the
/// edge's losses (before each round, then of the final model) and its lines.
fn run_rounds(model: &'static str, budget: Duration) -> (Vec<f32>, Vec<String>) {
    // The router says why it refused a link or a session only in its log.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "warn,zenoh_link_vsock=debug,zenoh_transport::unicast::establishment=debug,zenoh_transport::unicast::manager=debug",
        ))
        .with_ansi(false)
        .with_writer(std::io::stdout)
        .try_init()
        .ok();
    let deadline = Instant::now() + budget;
    let (to_router, from_guests) = std_mpsc::channel();
    let mut starts = Vec::new();
    let mut finishes = Vec::new();
    let mut guests = Vec::new();
    // The edge boots first and releases the aggregator once it has a shell.
    let (booted, gated) = std_mpsc::channel();
    let mut booted = Some(booted);
    let mut gated = Some(gated);
    for vm in [Vm::Edge, Vm::Aggregator] {
        let (start_tx, start_rx) = std_mpsc::channel();
        let (finish_tx, finish_rx) = std_mpsc::channel();
        starts.push(start_tx);
        finishes.push(finish_tx);
        let to_router = to_router.clone();
        let (gate, release) = if vm == Vm::Aggregator { (gated.take(), None) } else { (None, booted.take()) };
        guests.push(
            std::thread::Builder::new()
                .name(format!("guest-{}", vm.role()))
                .spawn(move || {
                    drive_guest(vm, model, deadline, to_router, gate, release, start_rx, finish_rx)
                })
                .expect("spawn a guest thread"),
        );
    }
    drop(to_router);

    let router = std::thread::Builder::new()
        .name("router".to_string())
        .stack_size(STACK_SIZE)
        .spawn(move || run_router(deadline, from_guests, starts))
        .expect("spawn the router thread");

    let result = router.join();
    for finish in finishes {
        let _ = finish.send(());
    }
    // Join the guests either way, so their shutdown runs before anything here
    // panics and leaves no vmm behind.
    for guest in guests {
        let _ = guest.join();
    }
    let (edge, aggregator, tapped) = match result {
        Ok(Ok(round)) => round,
        Ok(Err(err)) => panic!("{}", err),
        Err(_) => panic!("the router thread panicked"),
    };

    // The edge's loss before each round and for the final model: it must fall
    // every time.
    let losses: Vec<f32> = edge
        .iter()
        .filter_map(|l| {
            let rest = l.strip_prefix("fl-vm: edge: ")?;
            let loss = rest.strip_prefix("final loss ").or_else(|| {
                rest.strip_prefix("round ").and_then(|r| r.split_once(" loss ")).map(|(_, x)| x)
            })?;
            loss.parse().ok()
        })
        .collect();
    // The test prints nothing when it passes, so the edge's figures go to the
    // debug log, which reaches the serial console either way.
    for line in edge.iter().filter(|l| l.contains(" loss ") || l.contains(" trained in ")) {
        fuchsia_syslog::debug_write(&format!("fl_encrypted_round_test: {}: {}\n", model, line));
    }
    assert_eq!(losses.len(), ROUNDS + 1, "loss lines: {:?}", losses);
    assert!(losses.windows(2).all(|w| w[1] < w[0]), "the loss did not fall: {:?}", losses);
    let updates = aggregator
        .iter()
        .filter(|l| {
            l.starts_with("fl-vm: aggregator: round ") && l.contains(": decrypted the update")
        })
        .count();
    assert_eq!(updates, ROUNDS, "the aggregator decrypted {} updates", updates);

    let delta = tapped.iter().find(|(key, _)| key == EDGE_DELTA_KEY);
    let global = tapped.iter().find(|(key, _)| key == GLOBAL_KEY);
    assert!(delta.is_some(), "no update crossed the bus: {:?}", keys(&tapped));
    assert!(global.is_some(), "no global model crossed the bus: {:?}", keys(&tapped));
    for (key, plaintext) in &tapped {
        assert!(!plaintext, "plaintext crossed the bus on {}", key);
    }
    (losses, edge)
}

#[test]
fn edge_and_aggregator_complete_an_encrypted_round() {
    let (losses, _) = run_rounds("lora8", DEADLINE);
    // The adapter fits its local data almost exactly.
    assert!(losses[ROUNDS] < 0.1 * losses[0], "the model hardly learned: {:?}", losses);
}

#[test]
fn llama_model_learns_over_encrypted_rounds() {
    check_llama_rounds("llama");
}

#[test]
fn llama_ffi_model_learns_over_encrypted_rounds() {
    check_llama_rounds("llama-ffi");
}

/// Runs the rounds with one of the two llama models, which differ only in how
/// fl_vm calls llama.cpp, and checks that it learned.
fn check_llama_rounds(model: &'static str) {
    let (losses, edge) = run_rounds(model, LLAMA_DEADLINE);
    // stories260K fine-tuned on the edge's stories: from 1.72 to 0.98 (nats per
    // token) when this was written, and the same on every run, as it
    // trains on one thread, through the windows in order.
    assert!(losses[ROUNDS] < 0.75 * losses[0], "the model hardly learned: {:?}", losses);
    // The edge also measured every global model on stories it never trains
    // on. That loss need not fall every round (the model starts to overfit by
    // the last one), so it is reported rather than required to fall.
    let heldout: Vec<&String> =
        edge.iter().filter(|l| l.starts_with("fl-vm: edge: held-out loss ")).collect();
    assert_eq!(heldout.len(), ROUNDS + 1, "held-out lines: {:?}", heldout);
}

fn keys(tapped: &[(String, bool)]) -> Vec<&str> {
    tapped.iter().map(|(key, _)| key.as_str()).collect()
}

/// Installs both guests' endpoints and the loopback one, runs the router until
/// both guests report, and returns their console lines and everything tapped.
/// Errors are returned rather than panicked, for the reason in [`drive_guest`].
fn run_router(
    deadline: Instant,
    from_guests: std_mpsc::Receiver<FromGuest>,
    starts: Vec<std_mpsc::Sender<()>>,
) -> Result<(Vec<String>, Vec<String>, Vec<(String, bool)>), String> {
    // Neither guest is started until both have a shell. The aggregator boots
    // only after the edge, and fl_vm's own timeouts cover its round, not the
    // other guest's boot.
    let mut cids = Vec::new();
    let mut ready = 0;
    while cids.len() < 2 || ready < 2 {
        match from_guests.recv_timeout(left(deadline)) {
            Ok(FromGuest::Endpoint(endpoint, cid)) => {
                tokio_vsock::install_endpoint(cid, endpoint);
                cids.push(cid);
            }
            Ok(FromGuest::Ready) => ready += 1,
            Ok(FromGuest::Failed(err)) => return Err(format!("a guest failed: {}", err)),
            Ok(FromGuest::Done(..)) => return Err("a guest finished before it started".into()),
            Err(err) => return Err(format!("waiting for the guests to boot: {:?}", err)),
        }
    }
    tokio_vsock::install_endpoint(HOST_CID, loopback_endpoint()?);

    let runtime = Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(STACK_SIZE)
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {}", e))?;
    runtime.block_on(async move {
        let open = zenoh::open(router_config(&cids)?);
        let session = tokio::time::timeout(step_timeout(deadline), open)
            .await
            .map_err(|_| "opening the router hung".to_string())?
            .map_err(|e| format!("open the router: {}", e))?;

        let tapped = Arc::new(Mutex::new(Vec::new()));
        let tap = tapped.clone();
        let _tap = tokio::time::timeout(
            step_timeout(deadline),
            session.declare_subscriber(ROUND_TAP).callback(move |sample| {
                // Look for the canary now and keep only the answer: a llama
                // round sends the 1.2 MB model many times, and keeping every
                // copy would exhaust the emulated target's memory.
                let payload = sample.payload().to_bytes();
                let plaintext = payload.windows(CANARY.len()).any(|w| w == CANARY);
                tap.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((sample.key_expr().as_str().to_string(), plaintext));
            }),
        )
        .await
        .map_err(|_| "declaring the tap hung".to_string())?
        .map_err(|e| format!("declare the tap: {}", e))?;

        for start in &starts {
            start.send(()).map_err(|_| "a guest thread went away".to_string())?;
        }

        let junk_session = session.clone();
        let junk = tokio::spawn(async move {
            let mut frame = vec![1u8; 64];
            loop {
                // To the guests only: the router's own tap must see only what
                // crossed the bus, or junk on GLOBAL_KEY would stand in for
                // the global model the test requires to cross.
                for key in JUNK_KEYS {
                    let _ = junk_session
                        .put(key, b"not a frame".to_vec())
                        .allowed_destination(Locality::Remote)
                        .await;
                    let _ = junk_session
                        .put(key, frame.clone())
                        .allowed_destination(Locality::Remote)
                        .await;
                }
                frame.rotate_left(1);
                frame[0] = 1;
                tokio::time::sleep(JUNK_PERIOD).await;
            }
        });

        let mut edge = None;
        let mut aggregator = None;
        while edge.is_none() || aggregator.is_none() {
            match from_guests.recv_timeout(left(deadline)) {
                Ok(FromGuest::Done(vm, lines)) => {
                    if vm == Vm::Edge {
                        edge = Some(lines);
                    } else {
                        aggregator = Some(lines);
                    }
                }
                Ok(FromGuest::Failed(err)) => return Err(format!("a guest failed: {}", err)),
                Ok(FromGuest::Ready) => return Err("a guest booted twice".into()),
                Ok(FromGuest::Endpoint(..)) => {
                    return Err("a guest sent its endpoint twice".into())
                }
                Err(err) => return Err(format!("waiting for the round: {:?}", err)),
            }
        }

        junk.abort();
        let _ = tokio::time::timeout(step_timeout(deadline), session.close()).await;
        let tapped = tapped.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        Ok((edge.unwrap_or_default(), aggregator.unwrap_or_default(), tapped))
    })
}
