// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The zenoh transaction matrix, crossing from a Linux guest to Fuchsia over
//! real vsock.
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
//! What crosses it is every kind of transaction a zenoh session carries, in
//! both directions: see `matrix.rs` here and its counterpart in the guest peer,
//! which are two halves of one wire protocol. `harness.rs` boots the guest,
//! steps it through the run and destroys it; the stress test next door repeats
//! the same cycle.
//!
//! The run is repeated against every guest manager in the tree. Which manager
//! launched the guest decides how the endpoint reaches this process — the modern
//! one binds it from the vmm's `Guest` channel, while the open-ddk one forwards
//! the request channel through the vmm on the old wire — so the whole path above
//! is only proven for the manager it was measured on.

// The two test binaries here share one wire protocol but use different parts of
// it: only the stress test bursts, so its helpers are dead code in this one.
#[allow(dead_code)]
mod harness;
#[allow(dead_code)]
mod matrix;

#[test]
fn guest_runs_the_zenoh_transaction_matrix() {
    // Sequential rather than one `#[test]` per manager, because each manager
    // runs a single guest at a time and the tests in a binary may run
    // concurrently. This drives the loop itself instead of using
    // `guest_test::run_on_every_backend`, which takes an async scenario: the run
    // below is two threads with their own executors, joined synchronously.
    for backend in guest_test::ALL_BACKENDS {
        eprintln!("zenoh_vsock_e2e_test: running against the {:?} manager", backend);
        harness::run_cycle(backend, &[]);
    }
}
