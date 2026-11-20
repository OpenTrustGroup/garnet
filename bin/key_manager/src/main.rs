// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The Key Manager service: serves `key_manager::KeyManager` as a zenoh
//! queryable on `key_manager::KEY_EXPR`.
//!
//! It runs zenoh over a vsock link, listening on `key_manager::VSOCK_PORT` of
//! the `fuchsia.virtualization.HostVsockEndpoint` in its environment. All it
//! holds is a `zx::socket` per connection, so the same code serves a guest
//! through a real endpoint and a host process through the loopback endpoint;
//! a host zenoh router will take the endpoint's place later. Each query's
//! payload is one signed request, and the reply carries the signed response.
//!
//! The keys and the policy come from the package: `key_manager_keys.json`,
//! written by the build-time key generator, and `policy.json`.

use anyhow::{anyhow, Context, Error};
use fidl::endpoints::{create_endpoints, ClientEnd};
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HOST_CID};
use fuchsia_zircon as zx;
use key_manager::{KeyManager, Policy, StaticRootOfTrust, KEY_EXPR, VSOCK_PORT};
use std::sync::{Arc, Mutex};
use zenoh::Wait;

const KEYS: &str = "/pkg/data/key_manager_keys.json";
const POLICY: &str = "/pkg/data/policy.json";

/// zenoh's config types are deep enough to overflow a default stack; see
/// zenoh_session_vsock_test.
const STACK_SIZE: usize = 16 * 1024 * 1024;

extern "C" {
    // zx_status_t fdio_service_connect(const char* path, zx_handle_t request);
    fn fdio_service_connect(path: *const std::os::raw::c_char, request: zx::sys::zx_handle_t)
        -> zx::sys::zx_status_t;
}

/// Connects to the endpoint without binding the channel to an executor: the
/// vsock shim binds it on its own thread.
fn host_vsock_endpoint() -> Result<ClientEnd<HostVsockEndpointMarker>, Error> {
    use zx::HandleBased;
    let (client, server) = create_endpoints::<HostVsockEndpointMarker>()?;
    let path = std::ffi::CString::new("/svc/fuchsia.virtualization.HostVsockEndpoint")?;
    // SAFETY: fdio_service_connect takes ownership of the channel handle.
    let status =
        unsafe { fdio_service_connect(path.as_ptr(), server.into_channel().into_raw()) };
    zx::Status::ok(status).context("connect to HostVsockEndpoint")?;
    Ok(client)
}

fn config() -> Result<zenoh::Config, Error> {
    let mut config = zenoh::Config::default();
    let set = |config: &mut zenoh::Config, key: &str, value: &str| {
        config.insert_json5(key, value).map_err(|e| anyhow!("set {}: {}", key, e))
    };
    set(&mut config, "mode", "\"peer\"")?;
    set(&mut config, "listen/endpoints", &format!("[\"vsock/{}:{}\"]", HOST_CID, VSOCK_PORT))?;
    // vsock is the only link this build has.
    set(&mut config, "scouting/multicast/enabled", "false")?;
    set(&mut config, "scouting/gossip/enabled", "false")?;
    Ok(config)
}

async fn serve(key_manager: KeyManager<StaticRootOfTrust>) -> Result<(), Error> {
    let key_manager = Arc::new(Mutex::new(key_manager));
    let session = zenoh::open(config()?).await.map_err(|e| anyhow!("open zenoh: {}", e))?;
    let _queryable = session
        .declare_queryable(KEY_EXPR)
        .callback(move |query| {
            let response = match query.payload() {
                // A panic in an earlier query must not take every later one
                // with it. Each step of handle leaves the Key Manager whole:
                // a challenge is spent or not, a round is in the table or not.
                Some(request) => key_manager
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .handle(&request.to_bytes())
                    .map_err(|e| e.to_string()),
                None => Err("a request needs a payload".to_string()),
            };
            // A requester that has gone away is not an error worth stopping for.
            let _ = match response {
                Ok(response) => query.reply(KEY_EXPR, response).wait(),
                Err(error) => query.reply_err(error).wait(),
            };
        })
        .await
        .map_err(|e| anyhow!("declare the queryable: {}", e))?;
    futures::future::pending::<()>().await;
    Ok(())
}

fn run() -> Result<(), Error> {
    let root = StaticRootOfTrust::from_json(&std::fs::read(KEYS).context(KEYS)?)
        .context(KEYS)?;
    let policy = Policy::from_json(&std::fs::read(POLICY).context(POLICY)?).context(POLICY)?;
    tokio_vsock::install_endpoint(HOST_CID, host_vsock_endpoint()?);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(STACK_SIZE)
        .enable_all()
        .build()?;
    runtime.block_on(serve(KeyManager::new(root, policy)))
}

fn main() {
    let result = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(run)
        .expect("spawn the Key Manager thread")
        .join()
        .expect("the Key Manager thread panicked");
    if let Err(e) = result {
        eprintln!("key_manager: {:#}", e);
        std::process::exit(1);
    }
}
