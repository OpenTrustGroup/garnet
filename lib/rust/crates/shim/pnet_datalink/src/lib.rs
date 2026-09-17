// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The slice of `pnet_datalink` that `zenoh-util` needs in order to compile.
//!
//! `zenoh-util` reaches for `pnet_datalink` exactly once, to populate its
//! `IFACES` list from `pnet_datalink::interfaces()`; every interface query it
//! offers is then answered from that list. The real crate picks a link-layer
//! backend by target OS and has none for Fuchsia, so it fails to compile here
//! with `cannot find module or crate backend`.
//!
//! A real backend is not something this tree can supply: `pnet_datalink` wants
//! raw link-layer access, and the 2018 Fuchsia libc exposes no packet socket to
//! build it on. So this stands in for the crate and reports **no interfaces**,
//! which leaves every `zenoh_util::net` query returning an empty answer rather
//! than a guess. That is honest for the vsock link, where interfaces are
//! meaningless, and it is why the TCP and UDP links are not built against it.
//!
//! Only the surface `zenoh-util` names is provided. The real crate also carries
//! the channel/datalink API, which nothing here calls.
//!
//! TODO(OT-69): supply real interface enumeration if a zenoh link that needs it
//! is ever built on Fuchsia.

use std::net::IpAddr;

/// An address assigned to an interface, with the surface `zenoh-util` uses.
///
/// The real crate re-exports `ipnetwork::IpNetwork`, which also carries the
/// prefix length. `zenoh-util` only ever asks for the address and its family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpNetwork {
    ip: IpAddr,
}

impl IpNetwork {
    /// The address itself.
    pub fn ip(&self) -> IpAddr {
        self.ip
    }

    /// Whether the address is IPv4.
    pub fn is_ipv4(&self) -> bool {
        self.ip.is_ipv4()
    }
}

/// A network interface, with the surface `zenoh-util` uses.
///
/// The real crate additionally carries the MAC address, the flags word and the
/// description; `zenoh-util` reads only the name, the index and the addresses,
/// and asks the three state questions below.
#[derive(Clone, Debug)]
pub struct NetworkInterface {
    pub name: String,
    pub index: u32,
    pub ips: Vec<IpNetwork>,
}

impl NetworkInterface {
    /// Whether the interface is administratively up.
    pub fn is_up(&self) -> bool {
        false
    }

    /// Whether the interface is operationally running.
    pub fn is_running(&self) -> bool {
        false
    }

    /// Whether the interface supports multicast.
    pub fn is_multicast(&self) -> bool {
        false
    }
}

/// Always empty: Fuchsia interface enumeration is not wired up here.
///
/// Returning empty rather than erroring keeps the callers in `zenoh-util`
/// unchanged -- each of them folds an empty list into an empty result, which is
/// what they already do on a host with no matching interface.
pub fn interfaces() -> Vec<NetworkInterface> {
    Vec::new()
}
