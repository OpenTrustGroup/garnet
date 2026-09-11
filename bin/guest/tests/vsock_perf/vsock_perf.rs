// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Guest vsock micro-benchmark driver: a port of F31
//! `src/virtualization/lib/cli/src/vsockperf.rs`. It boots a Linux guest via the
//! harness, triggers the guest util's `micro_benchmark` over the console
//! (mirroring F31's `get_console` + command write), accepts the guest's nine
//! vsock streams on `HOST_PORT`, and measures round-trip latency and throughput.
//! It does that once per guest manager in the tree, so the numbers can be read
//! against the manager that set the guest up.
//!
//! This is a perf tool, not a routine CI gate: the guest moves ~tens of GiB
//! (128 MiB x N per stream), which is impractical under emulation. It asserts the
//! data-corruption check passes and logs the measured percentiles as plain lines
//! (upstream's prettytable is not available here).

use anyhow::{anyhow, Error};
use fidl::endpoints::create_request_stream;
use fidl_fuchsia_virtualization::{HostVsockAcceptorMarker, HostVsockAcceptorRequest};
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_syslog as syslog;
use fuchsia_zircon::{self as zx, HandleBased};
use futures::io::{AsyncReadExt, AsyncWriteExt};
use futures::{select, try_join, FutureExt, TryStreamExt};
use guest_test::{EnclosedGuest, GuestBackendKind, GuestInstance, LinuxGuest};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;

const LATENCY_CHECK_SIZE_BYTES: usize = 4096;
const THROUGHPUT_SIZE_BYTES: usize = (1 << 20) * 128;

const HOST_PORT: u32 = 8500;
const CONTROL_STREAM: u32 = 8501;
const LATENCY_CHECK_STREAM: u32 = 8502;
const SINGLE_STREAM_THROUGHPUT: u32 = 8503;
const SINGLE_STREAM_MAGIC_NUM: u8 = 123;
const MULTI_STREAM_THROUGHPUT1: u32 = 8504;
const MULTI_STREAM_MAGIC_NUM1: u8 = 124;
const MULTI_STREAM_THROUGHPUT2: u32 = 8505;
const MULTI_STREAM_MAGIC_NUM2: u8 = 125;
const MULTI_STREAM_THROUGHPUT3: u32 = 8506;
const MULTI_STREAM_MAGIC_NUM3: u8 = 126;
const MULTI_STREAM_THROUGHPUT4: u32 = 8507;
const MULTI_STREAM_MAGIC_NUM4: u8 = 127;
const MULTI_STREAM_THROUGHPUT5: u32 = 8508;
const MULTI_STREAM_MAGIC_NUM5: u8 = 128;
const SINGLE_STREAM_BIDIRECTIONAL: u32 = 8509;
const SINGLE_STREAM_BIDIRECTIONAL_MAGIC_NUM: u8 = 129;

const SHELL_READY_MARKER: &str = "=== LINUX_GUEST SHELL READY ===";
/// The test utility the guest runs, and its subcommand.
const UTIL: &str = "virtio_vsock_test_util";
const UTIL_ARG: &str = "micro_benchmark";

#[derive(Clone, Copy)]
enum PercentileUnit {
    Nanoseconds,
    MebibytesPerSecond,
}

struct Percentiles {
    min: f64,
    p_25th: f64,
    p_50th: f64,
    p_75th: f64,
    p_99th: f64,
    max: f64,
    unit: PercentileUnit,
}

impl fmt::Display for Percentiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let u = |v: f64| -> String {
            match self.unit {
                PercentileUnit::Nanoseconds => format!("{}ns ({:.3}ms)", v as u64, v / 1_000_000.0),
                PercentileUnit::MebibytesPerSecond => format!("{:.2}MiB/s", v),
            }
        };
        write!(
            f,
            "min {} | 25th {} | 50th {} | 75th {} | 99th {} | max {}",
            u(self.min),
            u(self.p_25th),
            u(self.p_50th),
            u(self.p_75th),
            u(self.p_99th),
            u(self.max),
        )
    }
}

#[derive(Default)]
struct Measurements {
    data_corruption: Option<bool>,
    round_trip_page: Option<Percentiles>,
    tx_throughput: Option<Percentiles>,
    rx_throughput: Option<Percentiles>,
    single_stream_unidirectional: Option<Percentiles>,
    multi_stream_unidirectional: Option<Percentiles>,
}

impl Measurements {
    fn log(&self) {
        let line = |name: &str, p: &Option<Percentiles>| match p {
            None => log::info!("  {}: NOT RUN", name),
            Some(p) => log::info!("  {}: {}", name, p),
        };
        log::info!("vsock_perf microbenchmark results:");
        log::info!(
            "  data corruption check: {}",
            match self.data_corruption {
                None => "NOT RUN",
                Some(true) => "PASSED",
                Some(false) => "FAILED",
            }
        );
        line("round-trip page latency", &self.round_trip_page);
        line("bidirectional tx throughput", &self.tx_throughput);
        line("bidirectional rx throughput", &self.rx_throughput);
        line("single-stream throughput", &self.single_stream_unidirectional);
        line("multi-stream throughput", &self.multi_stream_unidirectional);
    }
}

fn now() -> zx::Time {
    zx::Time::get_monotonic()
}

fn delta_nanos(before: zx::Time, after: zx::Time) -> u64 {
    std::cmp::max((after - before).into_nanos(), 1) as u64
}

fn percentile(durations: &[u64], percentile: u8) -> u64 {
    assert!(percentile <= 100 && !durations.is_empty());
    let location = (((percentile as f64) / 100.0) * ((durations.len() - 1) as f64)) as usize;
    durations[location]
}

fn latency_percentile(durations: &[u64]) -> Percentiles {
    Percentiles {
        min: percentile(durations, 0) as f64,
        p_25th: percentile(durations, 25) as f64,
        p_50th: percentile(durations, 50) as f64,
        p_75th: percentile(durations, 75) as f64,
        p_99th: percentile(durations, 99) as f64,
        max: percentile(durations, 100) as f64,
        unit: PercentileUnit::Nanoseconds,
    }
}

fn throughput_percentile(durations: &[u64], bytes: usize) -> Percentiles {
    let mib_per_s = |nanos: u64| -> f64 {
        let seconds = nanos as f64 / 1_000_000_000.0;
        ((bytes as f64) / seconds) / (1 << 20) as f64
    };
    Percentiles {
        min: mib_per_s(percentile(durations, 0)),
        p_25th: mib_per_s(percentile(durations, 25)),
        p_50th: mib_per_s(percentile(durations, 50)),
        p_75th: mib_per_s(percentile(durations, 75)),
        p_99th: mib_per_s(percentile(durations, 99)),
        max: mib_per_s(percentile(durations, 100)),
        unit: PercentileUnit::MebibytesPerSecond,
    }
}

async fn warmup_and_data_corruption_check(socket: &mut fasync::Socket) -> Result<bool, Error> {
    // Send and receive 100 messages, checking for a known but changing pattern.
    let mut buffer = vec![0u8; LATENCY_CHECK_SIZE_BYTES];
    for i in 0..100 {
        let pattern = format!("DAVID{:0>3}", i).repeat(512);
        let packet = pattern.into_bytes();
        assert_eq!(packet.len(), buffer.len());
        socket.write_all(&packet).await?;

        let deadline = now() + zx::Duration::from_millis(100);
        select! {
            () = fasync::Timer::new(deadline).fuse() => {
                return Err(anyhow!("warmup timed out waiting 100ms for a packet echoed"));
            }
            result = socket.read_exact(&mut buffer).fuse() => {
                result.map_err(|err| anyhow!("failed to read during warmup: {}", err))?;
            }
        }

        if buffer != packet {
            return Ok(false);
        }
    }
    Ok(true)
}

// Read one magic byte per expected number from the guest's control stream to know
// each sub-test is ready.
async fn wait_for_magic_numbers(
    mut numbers: HashSet<u8>,
    control_socket: &mut fasync::Socket,
) -> Result<(), Error> {
    let deadline = now() + zx::Duration::from_seconds(5);
    let mut magic = [0u8];
    while !numbers.is_empty() {
        select! {
            () = fasync::Timer::new(deadline).fuse() => {
                return Err(anyhow!("timeout waiting 5s to get the test ready"));
            }
            result = control_socket.read_exact(&mut magic).fuse() => {
                result.map_err(|err| anyhow!("failed to read magic value: {}", err))?;
                if !numbers.remove(&magic[0]) {
                    return Err(anyhow!("unexpected magic number from guest: {}", magic[0]));
                }
            }
        }
    }
    Ok(())
}

async fn read_single_stream(total_size: usize, socket: &mut fasync::Socket) -> Result<zx::Time, Error> {
    let deadline = now() + zx::Duration::from_seconds(10);
    let mut buffer = [0u8; LATENCY_CHECK_SIZE_BYTES];
    for _ in 0..(total_size / buffer.len()) {
        select! {
            () = fasync::Timer::new(deadline).fuse() => {
                return Err(anyhow!("timeout waiting 10s for a test iteration read"));
            }
            result = socket.read_exact(&mut buffer).fuse() => {
                result.map_err(|err| anyhow!("failed to read segment: {}", err))?;
            }
        }
    }
    Ok(now())
}

async fn write_single_stream(total_size: usize, socket: &mut fasync::Socket) -> Result<zx::Time, Error> {
    let deadline = now() + zx::Duration::from_seconds(10);
    let buffer = [0u8; LATENCY_CHECK_SIZE_BYTES];
    for _ in 0..(total_size / buffer.len()) {
        select! {
            () = fasync::Timer::new(deadline).fuse() => {
                return Err(anyhow!("timeout waiting 10s for a test iteration write"));
            }
            result = socket.write_all(&buffer).fuse() => {
                result.map_err(|err| anyhow!("failed to write segment: {}", err))?;
            }
        }
    }
    Ok(now())
}

async fn write_read_high_throughput(total_size: usize, socket: &mut fasync::Socket) -> Result<(), Error> {
    // Sequential to measure round-trip throughput from the host's perspective.
    write_single_stream(total_size, socket).await?;
    read_single_stream(total_size, socket).await?;
    Ok(())
}

async fn run_single_stream_bidirectional_test(
    mut read_socket: fasync::Socket,
    control_socket: &mut fasync::Socket,
    measurements: &mut Measurements,
) -> Result<(), Error> {
    log::info!("vsock_perf: single-stream bidirectional throughput test");
    let mut write_socket = fasync::Socket::from_socket(
        read_socket.as_ref().duplicate_handle(zx::Rights::SAME_RIGHTS)?,
    );
    wait_for_magic_numbers(HashSet::from([SINGLE_STREAM_BIDIRECTIONAL_MAGIC_NUM]), control_socket)
        .await?;

    let total_size = THROUGHPUT_SIZE_BYTES;
    let mut rx: Vec<u64> = Vec::new();
    let mut tx: Vec<u64> = Vec::new();
    for _ in 0..100 {
        let before = now();
        let (write_finish, read_finish) = try_join!(
            write_single_stream(total_size, &mut write_socket),
            read_single_stream(total_size, &mut read_socket)
        )?;
        rx.push(delta_nanos(before, write_finish));
        tx.push(delta_nanos(before, read_finish));
    }
    rx.sort_unstable();
    rx.reverse();
    tx.sort_unstable();
    tx.reverse();
    measurements.tx_throughput = Some(throughput_percentile(&tx, total_size));
    measurements.rx_throughput = Some(throughput_percentile(&rx, total_size));
    Ok(())
}

async fn run_single_stream_unidirectional_round_trip_test(
    mut data_socket: fasync::Socket,
    control_socket: &mut fasync::Socket,
    measurements: &mut Measurements,
) -> Result<(), Error> {
    log::info!("vsock_perf: single-stream unidirectional round-trip test");
    wait_for_magic_numbers(HashSet::from([SINGLE_STREAM_MAGIC_NUM]), control_socket).await?;
    let total_size = THROUGHPUT_SIZE_BYTES;
    let mut durations: Vec<u64> = Vec::new();
    for _ in 0..100 {
        let before = now();
        write_read_high_throughput(total_size, &mut data_socket).await?;
        durations.push(delta_nanos(before, now()));
    }
    durations.sort_unstable();
    durations.reverse();
    measurements.single_stream_unidirectional =
        Some(throughput_percentile(&durations, total_size * 2));
    Ok(())
}

async fn run_multi_stream_unidirectional_round_trip_test(
    mut s1: fasync::Socket,
    mut s2: fasync::Socket,
    mut s3: fasync::Socket,
    mut s4: fasync::Socket,
    mut s5: fasync::Socket,
    control_socket: &mut fasync::Socket,
    measurements: &mut Measurements,
) -> Result<(), Error> {
    log::info!("vsock_perf: multi-stream unidirectional round-trip test");
    wait_for_magic_numbers(
        HashSet::from([
            MULTI_STREAM_MAGIC_NUM1,
            MULTI_STREAM_MAGIC_NUM2,
            MULTI_STREAM_MAGIC_NUM3,
            MULTI_STREAM_MAGIC_NUM4,
            MULTI_STREAM_MAGIC_NUM5,
        ]),
        control_socket,
    )
    .await?;
    let total_size = THROUGHPUT_SIZE_BYTES;
    let mut durations: Vec<u64> = Vec::new();
    for _ in 0..50 {
        let before = now();
        try_join!(
            write_read_high_throughput(total_size, &mut s1),
            write_read_high_throughput(total_size, &mut s2),
            write_read_high_throughput(total_size, &mut s3),
            write_read_high_throughput(total_size, &mut s4),
            write_read_high_throughput(total_size, &mut s5)
        )?;
        durations.push(delta_nanos(before, now()));
    }
    durations.sort_unstable();
    durations.reverse();
    measurements.multi_stream_unidirectional =
        Some(throughput_percentile(&durations, total_size * 2));
    Ok(())
}

async fn run_latency_test(
    mut socket: fasync::Socket,
    measurements: &mut Measurements,
) -> Result<(), Error> {
    log::info!("vsock_perf: data corruption check");
    measurements.data_corruption = Some(warmup_and_data_corruption_check(&mut socket).await?);

    log::info!("vsock_perf: round-trip page latency test");
    let packet = [42u8; LATENCY_CHECK_SIZE_BYTES];
    let mut buffer = vec![0u8; packet.len()];
    let mut latencies: Vec<u64> = Vec::new();
    for _ in 0..10000 {
        let before = now();
        let deadline = before + zx::Duration::from_millis(100);
        socket.write_all(&packet).await?;
        select! {
            () = fasync::Timer::new(deadline).fuse() => {
                return Err(anyhow!("latency test timed out waiting 100ms for a packet echoed"));
            }
            result = socket.read_exact(&mut buffer).fuse() => {
                result.map_err(|err| anyhow!("failed to read during latency test: {}", err))?;
            }
        }
        latencies.push(delta_nanos(before, now()));
    }
    latencies.sort_unstable();
    measurements.round_trip_page = Some(latency_percentile(&latencies));
    Ok(())
}

#[test]
fn linux_guest_vsock_perf() {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");

    executor.run_singlethreaded(async {
        // Measured once per guest manager. The managers only set the guest up;
        // once the endpoint is bound the samples cross the same device and the
        // same guest, so two similar sets of numbers is the expected result and
        // a pair that differ is the finding.
        for backend in guest_test::ALL_BACKENDS {
            log::info!("vsock_perf: measuring against the {:?} manager", backend);
            measure(backend).await;
        }
    });
}

/// Boots a guest through `backend`, runs the benchmark over it and logs the
/// numbers.
async fn measure(backend: GuestBackendKind) {
    let guest = LinuxGuest::new();
    let mut instance = GuestInstance::start_with(backend, &guest)
        .await
        .expect("GuestInstance::start_with (GuestManager.Launch) failed");

    // Listen on 8500 for the guest's nine benchmark streams before triggering it.
    let endpoint = instance.get_host_vsock_endpoint().await.expect("host vsock endpoint");
    let (acceptor, mut client_stream) =
        create_request_stream::<HostVsockAcceptorMarker>().expect("acceptor request stream");
    endpoint
        .listen(HOST_PORT, acceptor)
        .await
        .expect("Listen FIDL call")
        .map_err(zx::Status::from_raw)
        .expect("Listen returned an error");

    // Boot to the shell, then start the micro benchmark over the console.
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .expect("guest console served by the vmm");
    console
        .wait_for_marker(SHELL_READY_MARKER)
        .on_timeout(Duration::from_secs(180), || Err(anyhow!("guest never reached its shell")))
        .await
        .expect("guest shell ready");
    let command = guest.test_util_command(UTIL, &[UTIL_ARG]).join(" ");
    console.send_command(&command).await.expect("send micro_benchmark command");

    // Accept the nine expected streams, keyed by the guest's source port.
    let mut expected: HashSet<u32> = HashSet::from([
        CONTROL_STREAM,
        LATENCY_CHECK_STREAM,
        SINGLE_STREAM_THROUGHPUT,
        MULTI_STREAM_THROUGHPUT1,
        MULTI_STREAM_THROUGHPUT2,
        MULTI_STREAM_THROUGHPUT3,
        MULTI_STREAM_THROUGHPUT4,
        MULTI_STREAM_THROUGHPUT5,
        SINGLE_STREAM_BIDIRECTIONAL,
    ]);
    let mut active: HashMap<u32, fasync::Socket> = HashMap::new();
    let accept_all = async {
        while !expected.is_empty() {
            let request = client_stream
                .try_next()
                .await
                .map_err(|err| anyhow!("acceptor request: {}", err))?
                .ok_or_else(|| anyhow!("acceptor stream closed early"))?;
            let HostVsockAcceptorRequest::Accept { src_port, responder, .. } = request;
            if !expected.remove(&src_port) {
                return Err(anyhow!("unexpected connection from guest port {}", src_port));
            }
            let (host_end, device_end) =
                zx::Socket::create(zx::SocketOpts::STREAM).map_err(|s| anyhow!("socket: {}", s))?;
            responder.send(&mut Ok(device_end)).map_err(|err| anyhow!("Accept resp: {}", err))?;
            active.insert(src_port, fasync::Socket::from_socket(host_end));
        }
        Ok::<(), Error>(())
    };
    accept_all
        .on_timeout(Duration::from_secs(30), || Err(anyhow!("timed out awaiting vsock streams")))
        .await
        .expect("accepted all benchmark streams");

    let mut m = Measurements::default();
    let bench = async {
        run_latency_test(active.remove(&LATENCY_CHECK_STREAM).unwrap(), &mut m).await?;
        run_single_stream_bidirectional_test(
            active.remove(&SINGLE_STREAM_BIDIRECTIONAL).unwrap(),
            active.get_mut(&CONTROL_STREAM).unwrap(),
            &mut m,
        )
        .await?;
        run_single_stream_unidirectional_round_trip_test(
            active.remove(&SINGLE_STREAM_THROUGHPUT).unwrap(),
            active.get_mut(&CONTROL_STREAM).unwrap(),
            &mut m,
        )
        .await?;
        run_multi_stream_unidirectional_round_trip_test(
            active.remove(&MULTI_STREAM_THROUGHPUT1).unwrap(),
            active.remove(&MULTI_STREAM_THROUGHPUT2).unwrap(),
            active.remove(&MULTI_STREAM_THROUGHPUT3).unwrap(),
            active.remove(&MULTI_STREAM_THROUGHPUT4).unwrap(),
            active.remove(&MULTI_STREAM_THROUGHPUT5).unwrap(),
            active.get_mut(&CONTROL_STREAM).unwrap(),
            &mut m,
        )
        .await?;
        Ok::<(), Error>(())
    };
    bench.await.expect("vsock microbenchmark");

    // Return the manager to idle so the next backend, and the next
    // sequentially-run guest test, can Launch.
    instance.stop().await.expect("guest stopped cleanly via ForceShutdown");

    m.log();
    assert_eq!(m.data_corruption, Some(true), "vsock data-corruption check passed");
}
