// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Generates the Key Manager's development identity keys at build time.
//!
//! Usage: `key_manager_keygen POLICY KEY_MANAGER_KEYS VM_KEYS [IDENTITY_DIR VM...]`
//!
//! Every VM named in the policy gets a fresh P-256 identity key, and so does
//! the Key Manager. The two outputs split the keys the way the trust model
//! needs: KEY_MANAGER_KEYS holds the Key Manager's private key and each VM's
//! public key, and VM_KEYS holds each VM's private key and the Key Manager's
//! public key. Neither side gets the other's private key.
//!
//! With IDENTITY_DIR, every VM also gets `<vm>.img` there: a disk image holding
//! that VM's own private key and the Key Manager's public key, and nothing
//! else, for a guest to read from a block device. It is the JSON object
//! `{"vm_id", "identity", "key_manager"}` padded with zero bytes to a whole
//! number of 4 KiB blocks, so a reader takes the bytes up to the first zero.
//! The VMs after IDENTITY_DIR are the images the build expects; the tool fails
//! unless they are exactly the policy's VMs, so the two lists cannot drift.
//!
//! These are development keys for a software root of trust, never committed.
//! The build runs this only when the policy or this tool changes, so a build
//! directory keeps its keys until then or until a clean build.

use p256::ecdsa::SigningKey;
use p256::elliptic_curve::rand_core::OsRng;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::exit;

fn public_key(key: &SigningKey) -> Vec<u8> {
    key.verifying_key().to_encoded_point(false).as_bytes().to_vec()
}

fn write(path: &str, value: &Value) {
    let text = serde_json::to_string_pretty(value).expect("keys always serialize");
    if let Err(e) = std::fs::write(path, text + "\n") {
        eprintln!("key_manager_keygen: cannot write {}: {}", path, e);
        exit(1);
    }
}

/// The block size identity images are padded to.
const IDENTITY_BLOCK: usize = 4096;

fn write_identity(path: &str, vm: &str, identity: &[u8], key_manager: &[u8]) {
    let mut bytes = serde_json::to_vec(
        &json!({ "vm_id": vm, "identity": identity, "key_manager": key_manager }),
    )
    .expect("an identity always serializes");
    bytes.resize((bytes.len() / IDENTITY_BLOCK + 1) * IDENTITY_BLOCK, 0);
    if let Err(e) = std::fs::write(path, &bytes) {
        eprintln!("key_manager_keygen: cannot write {}: {}", path, e);
        exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: key_manager_keygen POLICY KEY_MANAGER_KEYS VM_KEYS [IDENTITY_DIR VM...]");
        exit(2);
    }
    let policy: Value = match std::fs::read(&args[1]).map(|b| serde_json::from_slice(&b)) {
        Ok(Ok(policy)) => policy,
        Ok(Err(e)) => {
            eprintln!("key_manager_keygen: {} is not JSON: {}", args[1], e);
            exit(1);
        }
        Err(e) => {
            eprintln!("key_manager_keygen: cannot read {}: {}", args[1], e);
            exit(1);
        }
    };
    let vms = match policy.get("grants").and_then(Value::as_object) {
        Some(grants) => grants.keys().cloned().collect::<Vec<_>>(),
        None => {
            eprintln!("key_manager_keygen: {} has no \"grants\" object", args[1]);
            exit(1);
        }
    };

    if args.len() > 4 {
        let mut expected: Vec<String> = args[5..].to_vec();
        let mut policy_vms = vms.clone();
        expected.sort();
        policy_vms.sort();
        if expected != policy_vms {
            eprintln!(
                "key_manager_keygen: the build expects identity images for {:?}, but {} \
                 grants {:?}",
                expected, args[1], policy_vms
            );
            exit(1);
        }
    }

    let key_manager = SigningKey::random(&mut OsRng);
    let mut vm_public = BTreeMap::new();
    let mut vm_private = BTreeMap::new();
    for vm in vms {
        let key = SigningKey::random(&mut OsRng);
        vm_public.insert(vm.clone(), public_key(&key));
        vm_private.insert(vm, key.to_bytes().to_vec());
    }

    write(
        &args[2],
        &json!({ "identity": key_manager.to_bytes().to_vec(), "vms": vm_public }),
    );
    if let Some(dir) = args.get(4) {
        for (vm, key) in &vm_private {
            let path = format!("{}/{}.img", dir, vm);
            write_identity(&path, vm, key, &public_key(&key_manager));
        }
    }
    write(&args[3], &json!({ "key_manager": public_key(&key_manager), "vms": vm_private }));
}
