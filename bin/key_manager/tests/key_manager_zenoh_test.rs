// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Drives the running Key Manager component over zenoh from another process.
//!
//! The component starts at boot and listens on the vsock loopback endpoint;
//! this test reaches it through the same endpoint, so the requests cross a
//! process boundary and a real zenoh session, but no guest. It plays both VMs
//! of a round with the development keys the build generated for them.

use fidl::endpoints::{create_endpoints, ClientEnd};
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HOST_CID};
use fuchsia_zircon as zx;
use key_manager::{
    Answer, Challenge, Operation, PendingRequest, Refusal, RoundId, VmClient, KEY_EXPR, VSOCK_PORT,
};
use p256::ecdsa::{SigningKey, VerifyingKey};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const VM_KEYS: &str = "/system/data/key_manager_test/vm_keys.json";

/// Long enough that a slow QEMU never trips it, short enough that a genuine
/// hang still ends the test rather than the CI job.
const TIMEOUT: Duration = Duration::from_secs(60);

/// zenoh's config types are deep enough to overflow a default stack; see
/// zenoh_session_vsock_test.
const STACK_SIZE: usize = 16 * 1024 * 1024;

extern "C" {
    // zx_status_t fdio_service_connect(const char* path, zx_handle_t request);
    fn fdio_service_connect(path: *const std::os::raw::c_char, request: zx::sys::zx_handle_t)
        -> zx::sys::zx_status_t;
}

fn host_vsock_endpoint() -> ClientEnd<HostVsockEndpointMarker> {
    use zx::HandleBased;
    let (client, server) = create_endpoints::<HostVsockEndpointMarker>().expect("channel pair");
    let path = std::ffi::CString::new("/svc/fuchsia.virtualization.HostVsockEndpoint").unwrap();
    // SAFETY: fdio_service_connect takes ownership of the channel handle.
    let status =
        unsafe { fdio_service_connect(path.as_ptr(), server.into_channel().into_raw()) };
    zx::Status::ok(status).expect("connect to HostVsockEndpoint");
    client
}

/// The VMs' side of the development keys.
fn clients() -> (VmClient, VmClient) {
    #[derive(Deserialize)]
    struct VmKeys {
        key_manager: Vec<u8>,
        vms: BTreeMap<String, Vec<u8>>,
    }
    let keys: VmKeys =
        serde_json::from_slice(&std::fs::read(VM_KEYS).expect(VM_KEYS)).expect("parse VM keys");
    let key_manager =
        VerifyingKey::from_sec1_bytes(&keys.key_manager).expect("the Key Manager public key");
    let client = |name: &str| {
        let identity = SigningKey::from_slice(&keys.vms[name]).expect("a VM private key");
        VmClient::new(name.into(), identity, key_manager)
    };
    (client("aggregator"), client("edge"))
}

fn config() -> zenoh::Config {
    let mut config = zenoh::Config::default();
    config.insert_json5("mode", "\"client\"").expect("set the session mode");
    config
        .insert_json5("connect/endpoints", &format!("[\"vsock/{}:{}\"]", HOST_CID, VSOCK_PORT))
        .expect("set the vsock endpoint");
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .expect("disable multicast scouting");
    config.insert_json5("scouting/gossip/enabled", "false").expect("disable gossip scouting");
    config
}

/// Sends one request and reads the answer. `None` means the query reached no
/// queryable, which only happens before the Key Manager's declaration has
/// crossed to this session.
///
/// Any peer may reply on KEY_EXPR, so every reply is tried in turn and the
/// first that verifies is the answer.
async fn send(
    session: &zenoh::Session,
    pending: PendingRequest,
    request: Vec<u8>,
) -> Option<Answer> {
    let replies = tokio::time::timeout(
        TIMEOUT,
        session.get(KEY_EXPR).payload(request).timeout(Duration::from_secs(5)),
    )
    .await
    .expect("issuing the get hung")
    .expect("issue a get");
    let mut rejected = Vec::new();
    while let Ok(reply) = tokio::time::timeout(TIMEOUT, replies.recv_async())
        .await
        .expect("the get never completed")
    {
        let verdict = match reply.result() {
            Ok(response) => {
                pending.finish(&response.payload().to_bytes()).map_err(|e| e.to_string())
            }
            Err(_) => Err("an error reply".to_string()),
        };
        match verdict {
            Ok(answer) => return Some(answer),
            Err(why) => rejected.push(why),
        }
    }
    assert!(rejected.is_empty(), "no reply verified: {:?}", rejected);
    None
}

/// Gets a challenge for `client`'s next operation.
async fn challenge(session: &zenoh::Session, client: &VmClient) -> Option<Challenge> {
    let (pending, request) = client.challenge_request();
    match send(session, pending, request).await? {
        Answer::Challenge(challenge) => Some(challenge),
        other => panic!("a challenge request answered {:?}", other),
    }
}

/// Spends a fresh challenge on `op`. Only for once the Key Manager answers.
async fn call(session: &zenoh::Session, client: &VmClient, op: Operation) -> Answer {
    let challenge = challenge(session, client).await.expect("the Key Manager stopped answering");
    let (pending, request) = client.request(challenge, op);
    send(session, pending, request).await.expect("the Key Manager stopped answering")
}

#[test]
fn key_manager_serves_a_round_over_zenoh() {
    let (aggregator, edge) = clients();
    tokio_vsock::install_endpoint(HOST_CID, host_vsock_endpoint());

    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(STACK_SIZE)
                .enable_all()
                .build()
                .expect("build tokio runtime")
                .block_on(async move {
                    let session = tokio::time::timeout(TIMEOUT, zenoh::open(config()))
                        .await
                        .expect("opening the session hung")
                        .expect("open the session");

                    // Wait for the queryable's declaration to cross. Only
                    // challenge requests are repeated: one that is answered
                    // too late leaves an unspent challenge, which expires,
                    // while a repeated operation could leave a round behind.
                    let deadline = Instant::now() + TIMEOUT;
                    while challenge(&session, &aggregator).await.is_none() {
                        assert!(Instant::now() < deadline, "the Key Manager never answered");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }

                    let open = || Operation::OpenRound { purpose: "fl-update".into() };
                    let round: RoundId = match call(&session, &aggregator, open()).await {
                        Answer::RoundOpened(round) => round,
                        other => panic!("open_round answered {:?}", other),
                    };

                    let provision = Operation::ProvisionKey { round_id: round };
                    let key = |answer| match answer {
                        Answer::Key(id, key) if id == round => key,
                        other => panic!("provision_key answered {:?}", other),
                    };
                    let edge_key = key(call(&session, &edge, provision.clone()).await);
                    let aggregator_key = key(call(&session, &aggregator, provision.clone()).await);
                    assert_eq!(edge_key.as_bytes(), aggregator_key.as_bytes());

                    match call(&session, &edge, open()).await {
                        Answer::Refused(Refusal::NotPermitted) => {}
                        other => panic!("an edge VM opening a round got {:?}", other),
                    }

                    match call(&session, &aggregator, Operation::CloseRound { round_id: round }).await {
                        Answer::RoundClosed(id) => assert_eq!(id, round),
                        other => panic!("close_round answered {:?}", other),
                    }
                    match call(&session, &edge, provision).await {
                        Answer::Refused(Refusal::UnknownRound) => {}
                        other => panic!("provisioning a closed round got {:?}", other),
                    }

                    tokio::time::timeout(TIMEOUT, session.close())
                        .await
                        .expect("closing the session hung")
                        .expect("close the session");
                })
        })
        .expect("spawn the test thread")
        .join()
        .expect("the test thread panicked");
}
