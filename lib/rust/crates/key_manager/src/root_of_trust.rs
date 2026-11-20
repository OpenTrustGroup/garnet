// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::envelope::from_json;
use crate::error::Error;
use crate::policy::VmId;
use p256::ecdsa::{SigningKey, VerifyingKey};
use p256::elliptic_curve::zeroize::Zeroize;
use serde::Deserialize;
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

    /// Reads the keys the build-time key generator writes:
    /// `{"identity": <P-256 private key>, "vms": {"<vm>": <SEC1 public key>}}`,
    /// with every key a JSON array of bytes.
    pub fn from_json(bytes: &[u8]) -> Result<Self, Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct KeyFile {
            identity: Vec<u8>,
            vms: BTreeMap<VmId, Vec<u8>>,
        }
        let mut file: KeyFile = from_json(bytes)?;
        let identity = SigningKey::from_slice(&file.identity);
        file.identity.zeroize();
        let identity = identity
            .map_err(|_| Error::Malformed("identity is not a P-256 private key".to_string()))?;
        let mut root = StaticRootOfTrust::new(identity);
        for (vm, key) in file.vms {
            let key = VerifyingKey::from_sec1_bytes(&key).map_err(|_| {
                Error::Malformed(format!("the key for {} is not a P-256 public key", vm.0))
            })?;
            root.pin(vm, key);
        }
        Ok(root)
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

#[cfg(test)]
mod tests {
    use super::*;
    use p256::elliptic_curve::rand_core::OsRng;

    #[test]
    fn reads_json() {
        let identity = SigningKey::random(&mut OsRng);
        let edge = SigningKey::random(&mut OsRng);
        let edge_public = edge.verifying_key().to_encoded_point(false).as_bytes().to_vec();
        let json = serde_json::json!({
            "identity": identity.to_bytes().to_vec(),
            "vms": { "edge": edge_public },
        });
        let root = StaticRootOfTrust::from_json(json.to_string().as_bytes()).unwrap();
        assert_eq!(root.identity().to_bytes(), identity.to_bytes());
        assert_eq!(root.vm_key(&"edge".into()), Some(edge.verifying_key()));
        assert_eq!(root.vm_key(&"aggregator".into()), None);
    }

    #[test]
    fn rejects_a_bad_public_key() {
        let identity = SigningKey::random(&mut OsRng);
        let json = serde_json::json!({
            "identity": identity.to_bytes().to_vec(),
            "vms": { "edge": [4, 1, 2, 3] },
        });
        assert!(StaticRootOfTrust::from_json(json.to_string().as_bytes()).is_err());
    }
}
