// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Opens a zenoh transport over the Fuchsia vsock link, with no guest.
//!
//! The link tests next door prove that a `LinkUnicast` built on
//! `HostVsockEndpoint` moves bytes. This goes a layer up: two real
//! `TransportManager`s complete zenoh's InitSyn/InitAck/OpenSyn/OpenAck
//! handshake across that link and then carry a network message, which exercises
//! zenoh-transport, zenoh-link, zenoh-config and the batching and sequencing in
//! between on this tree for the first time.
//!
//! The fake device below is what makes it work without a guest. A real
//! `HostVsockEndpoint` bridges a guest's connection to a host listener; this one
//! bridges the two managers in this process, by handing the socket that the
//! listener's acceptor returns straight back as the connecting side's `Connect`
//! response. Both ends then hold opposite halves of a single `zx::socket` pair,
//! so no byte pumping is needed in the middle.

use std::{
    convert::TryFrom,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc as std_mpsc, Arc,
    },
    time::Duration,
};

use fidl::endpoints::create_request_stream;
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HostVsockEndpointRequest};
use fuchsia_async as fasync;
use futures::StreamExt;
use tokio::runtime::Builder;
use zenoh_protocol::{
    core::{CongestionControl, Encoding, EndPoint, Priority, WhatAmI, ZenohIdProto},
    network::{push::ext::QoSType, NetworkBody, NetworkMessage, NetworkMessageMut, Push},
    zenoh::{PushBody, Put},
};
use zenoh_result::ZResult;
use zenoh_transport::{
    multicast::TransportMulticast, unicast::TransportUnicast, TransportEventHandler,
    TransportManager, TransportMulticastEventHandler, TransportPeer, TransportPeerEventHandler,
};

const GUEST_PORT: u32 = 7447;
const CID: u32 = 9;

/// Long enough that a slow QEMU never trips it, short enough that a genuine
/// hang still ends the test rather than the CI job.
const TIMEOUT: Duration = Duration::from_secs(60);

const MSG_COUNT: usize = 8;
const MSG_SIZE: usize = 1_024;

/// Stands up a `HostVsockEndpoint` that loops a `Connect` back into the
/// listener registered by an earlier `Listen`.
///
/// A `Connect` that arrives before any `Listen` is held rather than refused:
/// the listening manager registers its acceptor without waiting for the `Listen`
/// round trip to complete, so the two requests race even though the test starts
/// the listener first.
fn install_loopback_endpoint(cid: u32) {
    let (client_tx, client_rx) = std_mpsc::channel();

    std::thread::Builder::new()
        .name(format!("fake-vsock-loopback-{}", cid))
        .spawn(move || {
            let mut executor =
                fasync::LocalExecutor::new().expect("fake endpoint needs an executor");
            executor.run_singlethreaded(async move {
                let (client, mut requests) = create_request_stream::<HostVsockEndpointMarker>()
                    .expect("endpoint request stream");
                client_tx.send(client).expect("hand the client end back to the test");

                // The device holds the acceptor for as long as the listener
                // lives; dropping it would end the listener's accept loop.
                let mut acceptor = None;
                let mut pending = Vec::new();

                while let Some(request) = requests.next().await {
                    match request.expect("endpoint request") {
                        HostVsockEndpointRequest::Listen { port, acceptor: a, responder } => {
                            assert_eq!(port, GUEST_PORT, "listened on the wrong port");
                            responder.send(&mut Ok(())).expect("Listen response");
                            let a = a.into_proxy().expect("acceptor proxy");
                            for responder in pending.drain(..) {
                                connect_through(&a, responder).await;
                            }
                            acceptor = Some(a);
                        }
                        HostVsockEndpointRequest::Connect { guest_port, responder } => {
                            assert_eq!(guest_port, GUEST_PORT, "connected to the wrong port");
                            match acceptor.as_ref() {
                                Some(a) => connect_through(a, responder).await,
                                None => pending.push(responder),
                            }
                        }
                    }
                }
            });
        })
        .expect("spawn the fake endpoint thread");

    tokio_vsock::install_endpoint(cid, client_rx.recv().expect("fake endpoint never started"));
}

/// Answers one `Connect` with the far end of a connection the listener accepts.
///
/// The acceptor builds a socket pair and keeps one half for the listening side,
/// so the half it returns is exactly what the connecting side should hold.
async fn connect_through(
    acceptor: &fidl_fuchsia_virtualization::HostVsockAcceptorProxy,
    responder: fidl_fuchsia_virtualization::HostVsockEndpointConnectResponder,
) {
    let socket = acceptor
        .accept(CID, GUEST_PORT, GUEST_PORT)
        .await
        .expect("Accept FIDL call")
        .expect("the acceptor refused the connection");
    responder.send(&mut Ok(socket)).expect("Connect response");
}

/// Counts the network messages the listening side is handed.
struct CountingHandler {
    count: Arc<AtomicUsize>,
}

impl CountingHandler {
    fn new() -> Self {
        Self { count: Arc::new(AtomicUsize::new(0)) }
    }
}

impl TransportEventHandler for CountingHandler {
    fn new_unicast(
        &self,
        _peer: TransportPeer,
        _transport: TransportUnicast,
    ) -> ZResult<Arc<dyn TransportPeerEventHandler>> {
        Ok(Arc::new(CountingPeerHandler { count: self.count.clone() }))
    }

    fn new_multicast(
        &self,
        _transport: TransportMulticast,
    ) -> ZResult<Arc<dyn TransportMulticastEventHandler>> {
        panic!("the vsock link has no multicast")
    }
}

struct CountingPeerHandler {
    count: Arc<AtomicUsize>,
}

impl TransportPeerEventHandler for CountingPeerHandler {
    fn handle_message(&self, _msg: NetworkMessageMut) -> ZResult<()> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn new_link(&self, _link: zenoh_link::Link) {}
    fn del_link(&self, _link: zenoh_link::Link) {}
    fn closed(&self) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn runtime() -> tokio::runtime::Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

fn endpoint() -> EndPoint {
    EndPoint::new("vsock", format!("{}:{}", CID, GUEST_PORT), "", "")
        .expect("build the vsock endpoint")
}

/// Two managers open a transport over vsock and carry messages across it.
#[test]
fn transport_opens_and_carries_messages_over_vsock() {
    install_loopback_endpoint(CID);

    runtime().block_on(async {
        let listener_handler = Arc::new(CountingHandler::new());
        let received = listener_handler.count.clone();

        let listener = TransportManager::builder()
            .whatami(WhatAmI::Router)
            .zid(ZenohIdProto::try_from([1]).expect("router zid"))
            .build_test(listener_handler)
            .expect("build the listening manager");

        let client = TransportManager::builder()
            .whatami(WhatAmI::Client)
            .zid(ZenohIdProto::try_from([2]).expect("client zid"))
            .build_test(Arc::new(CountingHandler::new()))
            .expect("build the connecting manager");

        tokio::time::timeout(TIMEOUT, listener.add_listener(endpoint()))
            .await
            .expect("the listener never came up")
            .expect("add a vsock listener");

        let transport = tokio::time::timeout(TIMEOUT, client.open_transport_unicast(endpoint()))
            .await
            .expect("the transport handshake never completed")
            .expect("open a transport over vsock");

        assert_eq!(
            transport.get_zid().expect("the transport has no peer zid"),
            ZenohIdProto::try_from([1]).expect("router zid"),
            "the transport opened against the wrong peer",
        );

        // Built from the plain From impls rather than the Vec<u8> and Push
        // shorthands upstream's own transport tests use: those live behind
        // zenoh-protocol's "test" feature, which is a dev-dependency there but
        // would have to be turned on for every consumer of the crate here.
        let put = Put {
            timestamp: None,
            encoding: Encoding::default(),
            ext_sinfo: None,
            ext_attachment: None,
            ext_unknown: Vec::new(),
            payload: vec![0u8; MSG_SIZE].into(),
        };
        let message = NetworkMessage::from(NetworkBody::Push(Push {
            wire_expr: "test".into(),
            ext_qos: QoSType::new(Priority::Control, CongestionControl::Block, false),
            ..Push::from(PushBody::Put(put))
        }));
        for _ in 0..MSG_COUNT {
            transport.schedule(message.clone().as_mut()).expect("schedule a message");
        }

        // The messages are batched and written by the transport's own task, so
        // the count rises some time after schedule returns.
        let deadline = std::time::Instant::now() + TIMEOUT;
        while received.load(Ordering::SeqCst) < MSG_COUNT {
            assert!(
                std::time::Instant::now() < deadline,
                "only {} of {} messages arrived",
                received.load(Ordering::SeqCst),
                MSG_COUNT,
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        tokio::time::timeout(TIMEOUT, client.close()).await.expect("closing the client hung");
        tokio::time::timeout(TIMEOUT, listener.close()).await.expect("closing the listener hung");
    });
}
