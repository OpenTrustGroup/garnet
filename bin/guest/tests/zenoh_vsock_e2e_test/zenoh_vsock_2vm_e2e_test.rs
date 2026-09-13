// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! zenoh between two Linux guests, routed by Fuchsia.
//!
//! The end-to-end test next door proves the path from one guest to a zenoh
//! session on Fuchsia. This one proves the path Fuchsia exists to serve: two
//! guests, each with a vsock device and a client session of its own, running
//! the whole transaction matrix against each other through a router that
//! consumes none of it, once in each direction.
//!
//!   guest zenoh_vsock_peer -> AF_VSOCK -> virtio_vsock device (vmid 1)
//!     -> HostVsockEndpoint -> tokio_vsock shim -> zenoh router on Fuchsia
//!     -> tokio_vsock shim -> HostVsockEndpoint -> virtio_vsock device (vmid 0)
//!     -> AF_VSOCK -> guest zenoh_vsock_peer
//!
//! `two_vm.rs` boots both guests, opens the router between them and destroys
//! them again.

#[allow(dead_code)]
mod two_vm;

#[test]
fn the_matrix_crosses_from_one_guest_to_the_other() {
    // Sequential rather than one `#[test]` per manager: each manager runs one
    // guest per table entry, and the tests in a binary may run concurrently.
    for backend in guest_test::ALL_BACKENDS {
        eprintln!("zenoh_vsock_2vm_e2e_test: running against the {:?} manager", backend);
        two_vm::run(backend);
    }
}
