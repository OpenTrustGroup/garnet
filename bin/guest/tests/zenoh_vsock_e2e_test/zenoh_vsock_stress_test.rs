// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The zenoh transaction matrix again, and again, under sustained traffic.
//!
//! The end-to-end test beside this one proves the path works once. This proves
//! it keeps working: a guest is launched, run through the whole matrix, made to
//! publish a long run of sequence-numbered samples, and destroyed — and then the
//! next cycle launches its own guest and does it all again. What it looks for is
//! what a single pass cannot see: a vsock endpoint or a vmm that survives its
//! guest, a transport that degrades once it has carried a 4 MiB fragment, a
//! session that will not reopen over a link that has already been used, and
//! samples dropped or reordered once there are more of them than a channel
//! holds.
//!
//! Every count here is fixed and nothing is attempted twice. A cycle that fails
//! fails the test: the run is not repeated until it passes, and nothing is
//! waited for beyond the point where its absence is a defect.
//!
//! It shares `harness.rs` and `matrix.rs` with the end-to-end test, so the two
//! exercise one wire protocol rather than two that drift apart.

use guest_test::GuestBackendKind;

// The two test binaries here use different parts of that protocol: the
// per-case assertions the end-to-end test makes are reached only through
// `failures` here, so some of the matrix is dead code in this binary.
#[allow(dead_code)]
mod harness;
#[allow(dead_code)]
mod matrix;

/// How many times a guest is launched, exercised and destroyed.
const CYCLES: usize = 5;

/// How many bursts each guest carries, each one from a peer process of its own,
/// so the link is opened, closed and opened again within the cycle.
const BURSTS: usize = 2;

/// How many samples a burst carries. Enough to outrun any single channel or
/// window in the path, which is what makes a drop or a reorder visible.
const BURST_SAMPLES: usize = 2000;

#[test]
fn the_zenoh_link_survives_repeated_use() {
    for backend in guest_test::ALL_BACKENDS {
        for cycle in 0..CYCLES {
            // Printed before the cycle rather than after it, because a cycle
            // that fails takes the process down with it: the last line printed
            // is the one that says which cycle to look at.
            eprintln!(
                "zenoh_vsock_stress_test: cycle {} of {} against the {:?} manager",
                cycle + 1,
                CYCLES,
                backend
            );
            run_one(backend);
        }
    }
}

/// One launch, one matrix, `BURSTS` bursts, one destroyed guest.
fn run_one(backend: GuestBackendKind) {
    harness::run_cycle(backend, &[BURST_SAMPLES; BURSTS]);
}
