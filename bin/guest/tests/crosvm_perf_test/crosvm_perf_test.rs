// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target benchmarks for the crosvm MVP's exit report (Jira OT-283). Each
//! boots the tbox guest, which plays the SOS under venus-ci, and logs its
//! numbers to the kernel debug log, which CI keeps with the serial console:
//!
//! * `perf_ioreq_floor`: hsm_probe's timed mode, whose stub reads one MMIO
//!   register 10,000 times with no device model behind the probe. The gaps
//!   between the reads, timed by the probe as it picks each up, are the
//!   floor of an MMIO round trip through nebula and the HSM.
//! * `perf_mmio`: a user VM under crosvm reads a register of its virtio-pci
//!   console's common configuration 10,000 times, timing each read itself,
//!   so the same round trip with crosvm serving it.
//! * `perf_blk`: the same user VM writes, syncs and reads back its raw
//!   virtio disk, timing both directions.
//!
//! Each measurement is made three times. The tests pass when the numbers
//! come back; they assert no threshold, since QEMU TCG timings are not a
//! hardware's. Every user VM is ended with `guest_test::end_user_vm`,
//! whether or not its measurement worked, before the tbox guest stops.

use anyhow::{Context, Error};
use fuchsia_async as fasync;
use fuchsia_syslog as syslog;
use guest_test::guest_session::{console_at_shell, with_linux_guest};
use guest_test::user_vm::{
    make_disk_image, wait_for_uos_hvc0, wait_for_uos_init, UART_EARLYCON, UOS_INITRD, UOS_KERNEL,
    VIRTIO_CONSOLE,
};
use guest_test::{
    crosvm_run_command, end_user_vm, log_transcript, retype_until_answered, EnclosedGuest,
    GuestBackendKind, GuestConsole, GuestInstance, LinuxGuest, ShellCommand,
};
use std::time::Duration;

/// How many times each measurement is made.
const RUNS: usize = 3;
/// The MMIO reads each floor or MMIO measurement times.
const ROUNDS: u32 = 10_000;

// The virtio console's PCI address, which MMIO_RESOURCE names (crosvm's
// pvpanic device takes the first free one).
const VIRTIO_CONSOLE_PCI_ADDRESS: &str = "00:0e.0";
// The first command typed at hvc0, retyped until it is answered.
const ALIVE_COMMAND: &str = "echo UOS_ALIVE_$((20+22))";
const ALIVE: &str = "UOS_ALIVE_42";
const RESULT_TIMEOUT: Duration = Duration::from_secs(900);
const RESULT_LINE_TIMEOUT: Duration = Duration::from_secs(10);

const FLOOR_MARKER: &str = "HSM_PROBE_ROUNDS ";
const MMIO_MARKER: &str = "UOS_MMIO_BENCH ";
const BLK_MARKER: &str = "UOS_BLK_BENCH ";
// The virtio console, at 00:0e.0 where VIRTIO_CONSOLE_PCI_ADDRESS puts it
// (pvpanic takes 00:01.0): offset 0 of its BAR 0 is the common configuration's
// device_feature_select, a plain register crosvm serves synchronously.
const MMIO_RESOURCE: &str = "/sys/bus/pci/devices/0000:00:0e.0/resource0";
const MMIO_OFFSET: &str = "0";
const DISK: &str = "/tmp/uos_bench.img";
const BLK_MIB: &str = "8";
const BLK_BLOCK_KIB: &str = "64";

#[derive(Clone, Copy, Debug)]
enum Bench {
    Floor,
    Mmio,
    Blk,
}

impl Bench {
    /// The name its lines are logged under.
    fn label(self) -> &'static str {
        match self {
            Bench::Floor => "perf_ioreq_floor",
            Bench::Mmio => "perf_mmio",
            Bench::Blk => "perf_blk",
        }
    }

    /// What its result line starts with.
    fn marker(self) -> &'static str {
        match self {
            Bench::Floor => FLOOR_MARKER,
            Bench::Mmio => MMIO_MARKER,
            Bench::Blk => BLK_MARKER,
        }
    }
}

/// What the lines of run `name` are logged under.
fn log_prefix(name: &str) -> String {
    format!("crosvm_perf_test: {}", name)
}

// Waits for `marker`, logs what came before it, and logs and returns the
// rest of its line.
async fn result_line(
    console: &mut GuestConsole,
    name: &str,
    marker: &str,
) -> Result<String, Error> {
    let transcript = console
        .wait_for_marker_with_timeout(marker, RESULT_TIMEOUT)
        .await
        .with_context(|| format!("waiting for {}", marker.trim_end()))?;
    log_transcript(&log_prefix(name), transcript.trim_end_matches(marker));
    let rest = console
        .wait_for_marker_with_timeout("\n", RESULT_LINE_TIMEOUT)
        .await
        .context("reading the result line")?;
    let line = format!("{}{}", marker, rest.trim_end());
    syslog::debug_write(&format!("crosvm_perf_test: {}: RESULT {}\n", name, line));
    Ok(line)
}

async fn bench_in_sos(
    guest: &LinuxGuest,
    instance: &mut GuestInstance,
    bench: Bench,
) -> Result<(), Error> {
    let mut console = console_at_shell(instance).await?;

    match bench {
        Bench::Floor => measure_ioreq_floor(guest, &mut console).await,
        Bench::Mmio => {
            let command = format!("/init mmio-bench {} {} {}", MMIO_RESOURCE, MMIO_OFFSET, ROUNDS);
            measure_in_user_vm(guest, &mut console, bench, &[], &command).await
        }
        Bench::Blk => {
            make_disk_image(&mut console, DISK).await?;
            let block = format!("path={}", DISK);
            let command = format!("/init blk-bench {} {}", BLK_MIB, BLK_BLOCK_KIB);
            measure_in_user_vm(guest, &mut console, bench, &["--block", &block], &command).await
        }
    }
}

/// The timed hsm_probe runs, each with a user VM of its own.
async fn measure_ioreq_floor(guest: &LinuxGuest, console: &mut GuestConsole) -> Result<(), Error> {
    let rounds = ROUNDS.to_string();
    let command = guest.test_util_command("hsm_probe", &["--rounds", &rounds]).join(" ");
    for run in 1..=RUNS {
        console.send_command(&command).await.context("send the probe command")?;
        // From here a user VM exists. End it whether or not the
        // measurement worked, so the next run can start one.
        let name = format!("{} run {}", Bench::Floor.label(), run);
        let measured = result_line(console, &name, Bench::Floor.marker()).await;
        let ended = end_user_vm(console).await.context("ending the probe's user VM");
        measured.and(ended)?;
    }
    Ok(())
}

/// Starts a user VM under crosvm with `devices` besides its consoles, runs
/// `command` in it, and ends it again whether or not the runs worked.
async fn measure_in_user_vm(
    guest: &LinuxGuest,
    console: &mut GuestConsole,
    bench: Bench,
    devices: &[&str],
    command: &str,
) -> Result<(), Error> {
    // crosvm's 8250 for the kernel's earlycon, and a virtio-pci console for
    // the kernel and the shell.
    let virtio_console = format!("{},pci-address={}", VIRTIO_CONSOLE, VIRTIO_CONSOLE_PCI_ADDRESS);
    let mut args = vec!["--serial", UART_EARLYCON, "--serial", virtio_console.as_str()];
    args.extend_from_slice(devices);
    args.extend_from_slice(&["--initrd", UOS_INITRD, UOS_KERNEL]);
    let crosvm = crosvm_run_command(guest, &args);
    console.send_command(&crosvm).await.context("send crosvm run over console")?;

    // From here on a user VM exists. End it whether or not the checks
    // pass, so that the next test in the same boot can start one.
    let measured = wait_for_shell_and_measure(console, bench, command).await;
    let ended = end_user_vm(console).await.context("ending crosvm's user VM");
    measured.and(ended)
}

/// Waits for the user VM's shell on hvc0, then makes the runs.
async fn wait_for_shell_and_measure(
    console: &mut GuestConsole,
    bench: Bench,
    command: &str,
) -> Result<(), Error> {
    let label = bench.label();
    let boot_log_prefix = log_prefix(label);
    wait_for_uos_init(console, &boot_log_prefix).await?;
    wait_for_uos_hvc0(console, &boot_log_prefix).await?;
    let alive = ShellCommand {
        command: ALIVE_COMMAND,
        answer: ALIVE,
        typing_context: "type at hvc0",
        waiting_context: "waiting for the hvc0 shell",
    };
    retype_until_answered(console, &alive).await?;

    for run in 1..=RUNS {
        let name = format!("{} run {}", label, run);
        console.send_command(command).await.with_context(|| format!("sending {}", command))?;
        result_line(console, &name, bench.marker()).await?;
    }
    Ok(())
}

async fn run_bench(bench: Bench, backend: GuestBackendKind) -> Result<(), Error> {
    // bench_in_sos ends every user VM whether or not its measurement worked;
    // stopping the SOS guest also ends any uos vmm left behind.
    with_linux_guest(backend, move |guest, instance| Box::pin(bench_in_sos(guest, instance, bench)))
        .await
}

fn run(bench: Bench) {
    let mut executor = fasync::LocalExecutor::new().expect("failed to create executor");
    syslog::init().expect("failed to initialize syslog");
    executor.run_singlethreaded(async {
        guest_test::run_on_every_backend(|backend| run_bench(bench, backend))
            .await
            .unwrap_or_else(|err| panic!("{:?}: {:#}", bench, err));
    });
}

#[test]
fn perf_ioreq_floor() {
    run(Bench::Floor);
}

#[test]
fn perf_mmio() {
    run(Bench::Mmio);
}

#[test]
fn perf_blk() {
    run(Bench::Blk);
}
