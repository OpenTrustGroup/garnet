// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::policy::VmId;
use p256::ecdsa::{SigningKey, VerifyingKey};
use std::collections::BTreeMap;

/// Where the Key Manager's long-term keys come from. The keys reach it out of
/// band, never over the transport it serves, so a peer on that transport
/// cannot substitute its own.
///
/// The demo uses [`StaticRootOfTrust`]; a hardware root of trust is another
/// implementation of the same trait.
pub trait RootOfTrust {
    /// The Key Manager's identity key. VMs pin its public half.
    fn identity(&self) -> &SigningKey;

    /// The identity public key pinned for `vm`, or `None` for an unknown VM.
    fn vm_key(&self, vm: &VmId) -> Option<&VerifyingKey>;
}

/// A root of trust held in memory: an identity key and the pinned VM keys.
pub struct StaticRootOfTrust {
    identity: SigningKey,
    vms: BTreeMap<VmId, VerifyingKey>,
}

impl StaticRootOfTrust {
    pub fn new(identity: SigningKey) -> Self {
        StaticRootOfTrust { identity, vms: BTreeMap::new() }
    }

    /// Pins `key` as the identity of `vm`, replacing any earlier key.
    pub fn pin(&mut self, vm: VmId, key: VerifyingKey) -> &mut Self {
        self.vms.insert(vm, key);
        self
    }
}

impl RootOfTrust for StaticRootOfTrust {
    fn identity(&self) -> &SigningKey {
        &self.identity
    }

    fn vm_key(&self, vm: &VmId) -> Option<&VerifyingKey> {
        self.vms.get(vm)
    }
}
