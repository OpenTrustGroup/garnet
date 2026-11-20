// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A `fuchsia.virtualization.HostVsockEndpoint` with no guest behind it.
//!
//! A real endpoint bridges a guest's connections to host listeners. This one
//! bridges host processes to each other: a `Connect` to a port reaches the
//! acceptor some client registered for that port with `Listen`, whichever
//! connection to this component it came from. Both sides then hold opposite
//! halves of one `zx::socket`, and a zenoh vsock link runs over it exactly as
//! it would to a guest, so a host service such as the Key Manager can be
//! tested across processes without booting a guest.
//!
//! A `Connect` that arrives before its port's `Listen` is held until the
//! listener appears, or until the client that sent it goes away. A service
//! started at boot and a test started later then meet regardless of which
//! reaches this component first.
//!
//! This is test-only: offered in an environment that also hosts guests, it
//! would answer for a real endpoint.

use anyhow::Error;
use fidl::endpoints::Proxy;
use fidl_fuchsia_virtualization::{
    HostVsockAcceptorProxy, HostVsockEndpointConnectResponder, HostVsockEndpointRequest,
    HostVsockEndpointRequestStream, HOST_CID,
};
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use fuchsia_zircon as zx;
use futures::StreamExt;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Where the source ports handed to acceptors start, as if each connecting
/// side had taken an ephemeral host port.
const FIRST_EPHEMERAL_PORT: u32 = 49152;

/// Identifies one client connection to this component.
type ClientId = u64;

#[derive(Default)]
struct Ports {
    listeners: HashMap<u32, HostVsockAcceptorProxy>,
    waiting: HashMap<u32, Vec<(ClientId, HostVsockEndpointConnectResponder)>>,
    next_ephemeral: u32,
    next_client: ClientId,
}

impl Ports {
    fn ephemeral(&mut self) -> u32 {
        let port = FIRST_EPHEMERAL_PORT + self.next_ephemeral;
        self.next_ephemeral = (self.next_ephemeral + 1) % (u32::MAX - FIRST_EPHEMERAL_PORT);
        port
    }

    /// The live listener on `port`. One whose acceptor has closed, because the
    /// service behind it exited, is forgotten here, so a restarted service can
    /// listen on its port again.
    fn listener(&mut self, port: u32) -> Option<HostVsockAcceptorProxy> {
        if self.listeners.get(&port).map_or(false, |acceptor| acceptor.is_closed()) {
            self.listeners.remove(&port);
        }
        self.listeners.get(&port).cloned()
    }
}

/// Hands one `Connect` the far end of a connection the listener on `port`
/// accepts. Runs as its own task, so a slow acceptor holds up only this
/// connection.
async fn connect(
    ports: Rc<RefCell<Ports>>,
    acceptor: HostVsockAcceptorProxy,
    port: u32,
    responder: HostVsockEndpointConnectResponder,
) {
    let src_port = ports.borrow_mut().ephemeral();
    let mut result = match acceptor.accept(HOST_CID, src_port, port).await {
        Ok(result) => result,
        Err(_) => {
            // Forget the listener only if it has really gone; another may
            // have taken the port since this connection started.
            ports.borrow_mut().listener(port);
            Err(zx::Status::CONNECTION_REFUSED.into_raw())
        }
    };
    // The connecting side may have given up; nothing is owed to it then.
    let _ = responder.send(&mut result);
}

fn spawn_connect(
    ports: &Rc<RefCell<Ports>>,
    acceptor: HostVsockAcceptorProxy,
    port: u32,
    responder: HostVsockEndpointConnectResponder,
) {
    fasync::Task::local(connect(ports.clone(), acceptor, port, responder)).detach();
}

async fn serve(ports: Rc<RefCell<Ports>>, mut requests: HostVsockEndpointRequestStream) {
    let client = {
        let mut ports = ports.borrow_mut();
        ports.next_client += 1;
        ports.next_client
    };
    while let Some(Ok(request)) = requests.next().await {
        match request {
            HostVsockEndpointRequest::Listen { port, acceptor, responder } => {
                let acceptor = match acceptor.into_proxy() {
                    Ok(acceptor) => acceptor,
                    Err(_) => {
                        let _ = responder.send(&mut Err(zx::Status::INVALID_ARGS.into_raw()));
                        continue;
                    }
                };
                if ports.borrow_mut().listener(port).is_some() {
                    let _ = responder.send(&mut Err(zx::Status::ALREADY_BOUND.into_raw()));
                    continue;
                }
                let _ = responder.send(&mut Ok(()));
                let waiting = {
                    let mut ports = ports.borrow_mut();
                    ports.listeners.insert(port, acceptor.clone());
                    ports.waiting.remove(&port).unwrap_or_default()
                };
                for (_, responder) in waiting {
                    spawn_connect(&ports, acceptor.clone(), port, responder);
                }
            }
            HostVsockEndpointRequest::Connect { guest_port, responder } => {
                let listener = ports.borrow_mut().listener(guest_port);
                match listener {
                    Some(acceptor) => spawn_connect(&ports, acceptor, guest_port, responder),
                    None => ports
                        .borrow_mut()
                        .waiting
                        .entry(guest_port)
                        .or_default()
                        .push((client, responder)),
                }
            }
        }
    }
    // The client is gone, so nobody holds the other end of its held connects;
    // drop them rather than hand a listener connections that are already dead.
    for held in ports.borrow_mut().waiting.values_mut() {
        held.retain(|(id, _)| *id != client);
    }
}

#[fuchsia::main(logging = false)]
async fn main() -> Result<(), Error> {
    let ports = Rc::new(RefCell::new(Ports::default()));
    let mut fs = ServiceFs::new();
    fs.dir("svc").add_fidl_service(|stream: HostVsockEndpointRequestStream| stream);
    fs.take_and_serve_directory_handle()?;
    fs.for_each_concurrent(None, |requests| serve(ports.clone(), requests)).await;
    Ok(())
}
