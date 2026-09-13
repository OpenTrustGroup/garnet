// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Guest vsock micro-benchmark driver: a port of F31
//! `src/virtualization/lib/cli/src/vsockperf.rs`. It attaches to a Linux guest
//! via the harness, triggers the guest util's `micro_benchmark` over the console
//! (mirroring F31's `get_console` + command write), accepts the guest's nine
//! vsock streams on `HOST_PORT`, and measures round-trip latency and throughput.
//! It does that once per guest manager in the tree, so the numbers can be read
//! against the manager that set the guest up.
//!
//! Upstream moves tens of GiB (128 MiB x 100 per stream), which is impractical
//! under emulation, so the transfer is sized from THROUGHPUT_SIZE_BYTES and
//! THROUGHPUT_ITERATIONS below and the util is told to match. What CI gets from
//! the run is the nine concurrent streams and the flow control they exercise,
//! not the rate; it asserts the data-corruption check passes and logs the
//! measured percentiles as plain lines (upstream's prettytable is not available
//! here).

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

// Each throughput iteration moves THROUGHPUT_SIZE_BYTES in each direction, and
// each test runs THROUGHPUT_ITERATIONS of them (the multi-stream test half as
// many, as upstream does). Upstream moves 128 MiB a hundred times, which a guest
// under emulation cannot finish inside a CI timeout, so the util takes both
// numbers as arguments and both sides are sized from here. The rates the run
// reports are therefore emulation rates; what is worth gating on is the
// concurrency and the flow control the transfers exercise.
const THROUGHPUT_SIZE_BYTES: usize = 1 << 20;
const THROUGHPUT_ITERATIONS: usize = 6;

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
    for _ in 0..THROUGHPUT_ITERATIONS {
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
    for _ in 0..THROUGHPUT_ITERATIONS {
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
    for _ in 0..(THROUGHPUT_ITERATIONS / 2) {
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
    syslog::init().expect("failed to initialize syslog");

    // Run the benchmark on a thread of its own with a large stack. The future
    // this builds nests the whole benchmark, and the multi-stream test joins
    // five transfers each holding a page-sized buffer across an await, so the
    // composed future is far larger than the 256 KiB a thread is given by
    // default; on the default stack it faults on the guard page partway through.
    let thread = std::thread::Builder::new()
        .name("vsock_perf".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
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
        })
        .expect("failed to spawn the benchmark thread");
    thread.join().expect("benchmark thread panicked");
}

/// Launches a guest through `backend`, runs the benchmark over it, logs the
/// numbers and destroys the guest again. The numbers then describe a guest that
/// has just booted rather than one an earlier test has already loaded.
async fn measure(backend: GuestBackendKind) {
    let guest = LinuxGuest::new();
    let mut instance = GuestInstance::start_with(backend, &guest)
        .await
        .expect("GuestInstance::start_with (launching the guest) failed");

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

    // Reach the shell, then start the micro benchmark over the console.
    let mut console = instance
        .console()
        .on_timeout(Duration::from_secs(120), || Err(anyhow!("timed out awaiting console")))
        .await
        .expect("guest console served by the vmm");
    console
        .wait_for_shell(Duration::from_secs(180))
        .await
        .expect("guest shell ready");
    // The util sizes its transfers from what the host asks for, so both ends
    // agree on how much a throughput iteration moves.
    let iterations = THROUGHPUT_ITERATIONS.to_string();
    let bytes = THROUGHPUT_SIZE_BYTES.to_string();
    let command = guest
        .test_util_command(UTIL, &[UTIL_ARG, "--iterations", &iterations, "--bytes", &bytes])
        .join(" ");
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

    let mut control = active.remove(&CONTROL_STREAM).unwrap();
    let latency = active.remove(&LATENCY_CHECK_STREAM).unwrap();
    let bidirectional = active.remove(&SINGLE_STREAM_BIDIRECTIONAL).unwrap();
    let single_stream = active.remove(&SINGLE_STREAM_THROUGHPUT).unwrap();
    let multi_stream1 = active.remove(&MULTI_STREAM_THROUGHPUT1).unwrap();
    let multi_stream2 = active.remove(&MULTI_STREAM_THROUGHPUT2).unwrap();
    let multi_stream3 = active.remove(&MULTI_STREAM_THROUGHPUT3).unwrap();
    let multi_stream4 = active.remove(&MULTI_STREAM_THROUGHPUT4).unwrap();
    let multi_stream5 = active.remove(&MULTI_STREAM_THROUGHPUT5).unwrap();

    // Each throughput test takes its socket by value, so the connection would be
    // closed the moment that test returned. The device announces the end of its
    // send direction as soon as it sees the client close, even while bytes it
    // has not yet handed to the guest are still buffered; a guest reader that
    // drains its own queue first then takes that announcement for end of file
    // and stops short of the transfer. Under emulation the device is the slow
    // side and loses that race every time. Only the latency check needs the
    // close, because it echoes until end of file; the throughput tests each move
    // an agreed number of bytes and end on their own. So hold a duplicate handle
    // of every throughput socket until the whole benchmark is done.
    let keep_open: Vec<zx::Socket> = [
        &bidirectional,
        &single_stream,
        &multi_stream1,
        &multi_stream2,
        &multi_stream3,
        &multi_stream4,
        &multi_stream5,
    ]
    .iter()
    .map(|socket| {
        socket
            .as_ref()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("duplicate benchmark socket")
    })
    .collect();

    let mut m = Measurements::default();
    let bench = async {
        run_latency_test(latency, &mut m).await?;
        run_single_stream_bidirectional_test(bidirectional, &mut control, &mut m).await?;
        run_single_stream_unidirectional_round_trip_test(single_stream, &mut control, &mut m)
            .await?;
        run_multi_stream_unidirectional_round_trip_test(
            multi_stream1,
            multi_stream2,
            multi_stream3,
            multi_stream4,
            multi_stream5,
            &mut control,
            &mut m,
        )
        .await?;
        Ok::<(), Error>(())
    };
    if let Err(err) = bench.await {
        // A host-side failure here is usually the consequence of the guest util
        // giving up: it prints its own error and exits, which closes every
        // stream and leaves the host reporting only the end of a socket. The
        // console is the one place the util's message appears, so report it
        // alongside the host error rather than failing with half the story.
        let guest_output = console
            .read_some()
            .on_timeout(Duration::from_secs(5), || Ok("<nothing within 5s>".to_string()))
            .await
            .unwrap_or_else(|err| format!("<unavailable: {}>", err));
        panic!("vsock microbenchmark: {:#}; guest console said: {:?}", err, guest_output);
    }

    // The benchmark is over, so let the guest util see every stream close and
    // exit.
    drop(keep_open);
    drop(control);

    // Destroy the guest before the assertions, so that a benchmark which misses
    // its target still leaves the next test a guest of its own to launch.
    instance.stop().await.expect("stopping the guest");

    m.log();
    assert_eq!(m.data_corruption, Some(true), "vsock data-corruption check passed");
}
