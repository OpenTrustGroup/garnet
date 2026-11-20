// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::envelope::from_json;
use crate::error::Error;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    OpenRound,
    ProvisionKey,
    CloseRound,
}

/// What one VM may do: these operations, on rounds of these purposes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// The policy table. A VM without an entry is refused everything. Reading one
/// fails on a field it does not know, so a misspelled key is an error rather
/// than a silently missing grant.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    grants: BTreeMap<VmId, Grant>,
}

impl Policy {
    pub fn new() -> Self {
        Policy::default()
    }

    /// Reads a policy written as
    /// `{"grants": {"<vm>": {"operations": [...], "purposes": [...]}}}`.
    pub fn from_json(bytes: &[u8]) -> Result<Self, Error> {
        from_json(bytes)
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
    fn reads_json() {
        let policy = Policy::from_json(
            br#"{"grants": {"edge": {"operations": ["provision_key"], "purposes": ["fl-update"]}}}"#,
        )
        .unwrap();
        assert!(policy.allows(&"edge".into(), OpKind::ProvisionKey, &"fl-update".into()));
        assert!(!policy.allows(&"edge".into(), OpKind::OpenRound, &"fl-update".into()));
        assert!(Policy::from_json(br#"{"grants": {"edge": {"operations": ["fly"]}}}"#).is_err());
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let grant = br#"{"grants": {"edge": {"operations": [], "purposes": [], "purpose": []}}}"#;
        assert!(Policy::from_json(grant).is_err());
        assert!(Policy::from_json(br#"{"grants": {}, "grant": {}}"#).is_err());
    }

    #[test]
    fn unknown_vm_is_refused() {
        let policy = Policy::new();
        assert!(!policy.allows(&"edge".into(), OpKind::ProvisionKey, &"fl-update".into()));
    }
}
