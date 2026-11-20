// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The name a VM is registered under. The Key Manager trusts it only after
/// the request's signature verifies against the key pinned for that name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VmId(pub String);

impl From<&str> for VmId {
    fn from(name: &str) -> Self {
        VmId(name.to_string())
    }
}

/// What a round key is for, such as `fl-update`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Purpose(pub String);

impl From<&str> for Purpose {
    fn from(name: &str) -> Self {
        Purpose(name.to_string())
    }
}

/// An operation a policy can grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OpKind {
    OpenRound,
    ProvisionKey,
    CloseRound,
}

/// What one VM may do: these operations, on rounds of these purposes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grant {
    pub operations: BTreeSet<OpKind>,
    pub purposes: BTreeSet<Purpose>,
}

impl Grant {
    pub fn new(operations: &[OpKind], purposes: &[&str]) -> Self {
        Grant {
            operations: operations.iter().copied().collect(),
            purposes: purposes.iter().map(|&p| Purpose::from(p)).collect(),
        }
    }
}

/// The policy table. A VM without an entry is refused everything.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    grants: BTreeMap<VmId, Grant>,
}

impl Policy {
    pub fn new() -> Self {
        Policy::default()
    }

    /// Sets what `vm` may do, replacing any earlier grant.
    pub fn grant(&mut self, vm: VmId, grant: Grant) -> &mut Self {
        self.grants.insert(vm, grant);
        self
    }

    /// Whether `vm` may perform `op` on a round of `purpose`.
    pub fn allows(&self, vm: &VmId, op: OpKind, purpose: &Purpose) -> bool {
        self.grants
            .get(vm)
            .map_or(false, |g| g.operations.contains(&op) && g.purposes.contains(purpose))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_both_operation_and_purpose() {
        let mut policy = Policy::new();
        policy.grant("edge".into(), Grant::new(&[OpKind::ProvisionKey], &["fl-update"]));

        let edge = VmId::from("edge");
        assert!(policy.allows(&edge, OpKind::ProvisionKey, &"fl-update".into()));
        assert!(!policy.allows(&edge, OpKind::OpenRound, &"fl-update".into()));
        assert!(!policy.allows(&edge, OpKind::ProvisionKey, &"diagnostics".into()));
    }

    #[test]
    fn unknown_vm_is_refused() {
        let policy = Policy::new();
        assert!(!policy.allows(&"edge".into(), OpKind::ProvisionKey, &"fl-update".into()));
    }
}
