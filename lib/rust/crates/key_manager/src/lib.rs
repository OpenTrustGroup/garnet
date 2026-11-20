// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The Key Manager core: round keys for Pattern B key distribution, the policy
//! that decides which VM may use which operation, and the authenticated
//! envelope that carries both over a transport that is not trusted.
//!
//! Nothing here touches Zenoh. The service feeds each request to
//! [`KeyManager::handle`] and sends back the bytes it returns; a VM builds
//! requests with [`VmClient`] and reads the answers with [`PendingRequest`].
//!
//! Every request is signed with the VM's pinned identity key and every
//! response with the Key Manager's, so a peer that answers on the Key
//! Manager's key expression, or a relay that rewrites a message, is detected.
//! A round key travels wrapped to an ephemeral key the request carries, so
//! only the VM that asked can open it. Every operation spends a single-use
//! challenge the Key Manager issued to the VM, so a captured request cannot be
//! replayed.

mod client;
mod envelope;
mod error;
mod policy;
mod root_of_trust;
mod round;
mod server;

pub use crate::client::{Answer, PendingRequest, VmClient};
pub use crate::envelope::{Challenge, Operation, Refusal, PROTOCOL_VERSION};
pub use crate::error::Error;
pub use crate::policy::{Grant, OpKind, Policy, Purpose, VmId};
pub use crate::root_of_trust::{RootOfTrust, StaticRootOfTrust};
pub use crate::round::{Admission, RoundId, RoundKey, ROUND_KEY_LEN};
pub use crate::server::KeyManager;

/// The key expression the Key Manager service answers queries on. A request is
/// the query's payload, and the reply's payload is the response.
pub const KEY_EXPR: &str = "otg/key-manager/v1";

/// The vsock port the Key Manager service listens on.
pub const VSOCK_PORT: u32 = 7450;
