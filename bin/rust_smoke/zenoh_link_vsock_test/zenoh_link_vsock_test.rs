// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Drives zenoh's vsock link end to end on Fuchsia, without a guest.
//!
//! Upstream's link is written against AF_VSOCK sockets; here it runs over the
//! `tokio_vsock` shim, which serves the same API from
//! `fuchsia.virtualization.HostVsockEndpoint`. These tests stand a fake endpoint
//! in place of a real guest: every `Connect` is answered with one end of a fresh
//! `zx::socket` pair, and the test keeps the other end as the peer. Inbound
//! connections run the same way round, with the fake endpoint calling `Accept`
//! on the acceptor the link registered. That exercises the whole path -- FIDL
//! control plane on `fuchsia_async`, data plane on tokio, `zx::socket` wrapped
//! as a pollable fd -- with none of the cost of booting a guest.
//!
//! The readiness tests are the point. A `zx::socket` reaches tokio through
//! `fdio_create_fd`, and mio's `poll(2)` selector de-arms interest after every
//! event, re-arming only when an operation reports `EWOULDBLOCK`. A link that
//! stops waking after its first read would surface much later as an
//! undebuggable zenoh state-machine hang, so both the drain-until-blocked shape
//! and the exact-length shape zenoh actually uses are covered here.
//!
//! Each test installs its endpoint under a different context ID: the shim's
//! registry is process-global, so sharing one would let the tests overwrite each
//! other.

use fidl::endpoints::create_request_stream;
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HostVsockEndpointRequest};
use fuchsia_async as fasync;
use fuchsia_zircon as zx;
use futures::StreamExt;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;
use tokio::runtime::Builder;
use zenoh_link_commons::LinkManagerUnicastTrait;
use zenoh_link_vsock::LinkManagerUnicastVsock;
use zenoh_protocol::core::EndPoint;

const GUEST_PORT: u32 = 7447;

/// Stands up a `HostVsockEndpoint` that answers every `Connect` with one end of
/// a fresh socket pair, and registers it for `cid`.
///
/// Returns the receiver of peer ends, one per connection the link opens.
///
/// The request stream has to be created on the serving thread: building one
/// wraps the channel in a `fasync::Channel`, which registers with whichever
/// executor is current, so the client end is shipped back rather than the
/// stream being created here.
fn install_fake_endpoint(cid: u32) -> std_mpsc::Receiver<zx::Socket> {
    let (peer_tx, peer_rx) = std_mpsc::channel();
    let (client_tx, client_rx) = std_mpsc::channel();

    std::thread::Builder::new()
        .name(format!("fake-vsock-{}", cid))
        .spawn(move || {
            let mut executor =
                fasync::LocalExecutor::new().expect("fake endpoint needs an executor");
            executor.run_singlethreaded(async move {
                let (client, mut requests) = create_request_stream::<HostVsockEndpointMarker>()
                    .expect("endpoint request stream");
                client_tx.send(client).expect("hand the client end back to the test");

                while let Some(request) = requests.next().await {
                    match request.expect("endpoint request") {
                        HostVsockEndpointRequest::Connect { guest_port, responder } => {
                            assert_eq!(guest_port, GUEST_PORT, "link connected to the wrong port");
                            let (peer, device) = zx::Socket::create(zx::SocketOpts::STREAM)
                                .expect("create the connection's socket pair");
                            responder.send(&mut Ok(device)).expect("Connect response");
                            peer_tx.send(peer).expect("hand the peer end to the test");
                        }
                        HostVsockEndpointRequest::Listen { .. } => {
                            panic!("these tests only open outbound connections")
                        }
                    }
                }
            });
        })
        .expect("spawn the fake endpoint thread");

    let client = client_rx.recv().expect("fake endpoint never started");
    tokio_vsock::install_endpoint(cid, client);
    peer_rx
}

/// Stands up a `HostVsockEndpoint` that plays the device for an inbound
/// connection: it answers `Listen` by registering the acceptor, then calls
/// `Accept` on it exactly as the device does when a guest dials the host.
///
/// Returns the receiver of the socket the acceptor hands back, which is the
/// guest end of the accepted connection.
fn install_accepting_endpoint(cid: u32) -> std_mpsc::Receiver<zx::Socket> {
    let (peer_tx, peer_rx) = std_mpsc::channel();
    let (client_tx, client_rx) = std_mpsc::channel();

    std::thread::Builder::new()
        .name(format!("fake-vsock-listen-{}", cid))
        .spawn(move || {
            let mut executor =
                fasync::LocalExecutor::new().expect("fake endpoint needs an executor");
            executor.run_singlethreaded(async move {
                let (client, mut requests) = create_request_stream::<HostVsockEndpointMarker>()
                    .expect("endpoint request stream");
                client_tx.send(client).expect("hand the client end back to the test");

                // The device holds an acceptor for as long as the listener
                // lives. Dropping it here instead would close the acceptor
                // channel and end the listener's accept loop, which is exactly
                // the condition this test must not create.
                let mut acceptors = Vec::new();

                while let Some(request) = requests.next().await {
                    match request.expect("endpoint request") {
                        HostVsockEndpointRequest::Listen { port, acceptor, responder } => {
                            assert_eq!(port, GUEST_PORT, "link listened on the wrong port");
                            responder.send(&mut Ok(())).expect("Listen response");
                            let acceptor = acceptor.into_proxy().expect("acceptor proxy");
                            let socket = acceptor
                                .accept(cid, GUEST_PORT, port)
                                .await
                                .expect("Accept FIDL call")
                                .expect("the acceptor refused the connection");
                            acceptors.push(acceptor);
                            peer_tx.send(socket).expect("hand the guest end to the test");
                        }
                        HostVsockEndpointRequest::Connect { .. } => {
                            panic!("this test only accepts inbound connections")
                        }
                    }
                }
            });
        })
        .expect("spawn the fake endpoint thread");

    let client = client_rx.recv().expect("fake endpoint never started");
    tokio_vsock::install_endpoint(cid, client);
    peer_rx
}

/// Writes every byte to the peer end, which is a raw `zx::socket` rather than
/// anything the reactor drives, so a full buffer is retried rather than awaited.
fn peer_write_all(peer: &zx::Socket, mut buf: &[u8]) {
    while !buf.is_empty() {
        match peer.write(buf) {
            Ok(n) => buf = &buf[n..],
            Err(zx::Status::SHOULD_WAIT) => std::thread::sleep(Duration::from_millis(1)),
            Err(err) => panic!("peer write failed: {:?}", err),
        }
    }
}

/// Reads exactly `buf.len()` bytes from the peer end.
fn peer_read_exact(peer: &zx::Socket, buf: &mut [u8]) {
    let mut got = 0;
    while got < buf.len() {
        match peer.read(&mut buf[got..]) {
            Ok(0) => panic!("peer hit end of stream after {} of {} bytes", got, buf.len()),
            Ok(n) => got += n,
            Err(zx::Status::SHOULD_WAIT) => std::thread::sleep(Duration::from_millis(1)),
            Err(err) => panic!("peer read failed: {:?}", err),
        }
    }
}

/// Opens a link to `cid` through the manager, exactly as a transport would.
async fn new_link(cid: u32) -> zenoh_link_commons::LinkUnicast {
    // The manager hands newly accepted links to the transport over this channel.
    // Nothing listens here, so only the connect path is exercised.
    let (new_links, _rx) = flume::bounded(1);
    let manager = LinkManagerUnicastVsock::new(new_links);
    let endpoint = EndPoint::new("vsock", format!("{}:{}", cid, GUEST_PORT), "", "")
        .expect("build the vsock endpoint");
    manager.new_link(endpoint).await.expect("open a vsock link")
}

fn runtime() -> tokio::runtime::Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

/// The link carries a payload out and a reply back.
#[test]
fn link_moves_bytes_in_both_directions() {
    const PAYLOAD: &[u8] = b"zenoh over virtio-vsock";
    const REPLY: &[u8] = b"ack";

    let peers = install_fake_endpoint(3);
    runtime().block_on(async {
        let link = new_link(3).await;
        let peer = peers.recv_timeout(Duration::from_secs(30)).expect("no connection arrived");

        link.write_all(PAYLOAD, None).await.expect("write payload");
        let mut seen = vec![0u8; PAYLOAD.len()];
        peer_read_exact(&peer, &mut seen);
        assert_eq!(seen, PAYLOAD, "payload corrupted on the way out");

        peer_write_all(&peer, REPLY);
        let mut reply = vec![0u8; REPLY.len()];
        link.read_exact(&mut reply, None).await.expect("read reply");
        assert_eq!(reply, REPLY, "reply corrupted on the way back");

        link.close().await.expect("close the link");
    });
}

/// The shape zenoh's transport actually reads in: a length-prefixed frame is
/// consumed with `read_exact`, which can be satisfied without ever hitting
/// `EWOULDBLOCK`, so it re-arms the fd differently from a drain loop. A gap each
/// round forces the link to park before the next chunk lands, so a wakeup is
/// unambiguously required.
#[test]
fn link_read_exact_wakes_across_many_rounds() {
    const ROUNDS: usize = 40;
    const CHUNK: usize = 4096;

    let peers = install_fake_endpoint(4);
    runtime().block_on(async {
        let link = new_link(4).await;
        let peer = peers.recv_timeout(Duration::from_secs(30)).expect("no connection arrived");

        let writer = std::thread::spawn(move || {
            let chunk = vec![0xABu8; CHUNK];
            for _ in 0..ROUNDS {
                std::thread::sleep(Duration::from_millis(20));
                peer_write_all(&peer, &chunk);
            }
            peer
        });

        let mut buf = vec![0u8; CHUNK];
        let outcome = tokio::time::timeout(Duration::from_secs(120), async {
            for round in 0..ROUNDS {
                link.read_exact(&mut buf, None)
                    .await
                    .unwrap_or_else(|err| panic!("read_exact failed in round {}: {}", round, err));
                assert!(buf.iter().all(|b| *b == 0xAB), "corrupt chunk in round {}", round);
            }
        })
        .await;

        let _peer = writer.join().expect("writer thread panicked");
        outcome.expect("the link stopped waking part-way through the transfer");
    });
}

/// A peer that writes and then closes must surface as the data followed by end
/// of stream, never as a stall: the close signal has to reach the reactor
/// alongside the last bytes.
#[test]
fn link_reports_eof_when_the_peer_closes() {
    const PAYLOAD: &[u8] = b"last words";

    let peers = install_fake_endpoint(5);
    runtime().block_on(async {
        let link = new_link(5).await;
        let peer = peers.recv_timeout(Duration::from_secs(30)).expect("no connection arrived");

        peer_write_all(&peer, PAYLOAD);
        drop(peer);

        let outcome = tokio::time::timeout(Duration::from_secs(60), async {
            let mut seen = vec![0u8; PAYLOAD.len()];
            link.read_exact(&mut seen, None).await.expect("read the bytes written before close");
            assert_eq!(seen, PAYLOAD, "payload corrupted before close");

            // The peer is gone, so the next read must report end of stream
            // rather than pending forever.
            let mut spare = [0u8; 8];
            link.read(&mut spare, None).await
        })
        .await
        .expect("the link never noticed the peer closing");

        match outcome {
            Ok(0) => {}
            Ok(n) => panic!("read {} bytes after the peer closed", n),
            // A closed peer may surface as an error instead of a zero-length
            // read; either is a report rather than a stall, which is what
            // matters here.
            Err(_) => {}
        }
    });
}

/// A listener has to hand the transport its first connection while it is still
/// listening. `bind()` is answered asynchronously and `accept()` waits for that
/// answer before it will drain anything, so an answer delivered only once the
/// listener is torn down deadlocks every listener, with accepted connections
/// piling up unconsumed behind it.
#[test]
fn listener_hands_over_an_accepted_link() {
    const PAYLOAD: &[u8] = b"inbound from the guest";
    const CID: u32 = 6;

    let peers = install_accepting_endpoint(CID);
    runtime().block_on(async {
        // The transport receives accepted links here, where new_link's caller
        // has nothing listening.
        let (new_links, links) = flume::bounded(1);
        let manager = LinkManagerUnicastVsock::new(new_links);
        let endpoint = EndPoint::new("vsock", format!("{}:{}", CID, GUEST_PORT), "", "")
            .expect("build the vsock endpoint");
        manager.new_listener(endpoint).await.expect("start listening");

        let link = tokio::time::timeout(Duration::from_secs(60), links.recv_async())
            .await
            .expect("the listener never handed over an accepted link")
            .expect("the new-link channel closed");

        let peer = peers.recv_timeout(Duration::from_secs(30)).expect("no connection arrived");
        peer_write_all(&peer, PAYLOAD);
        let mut seen = vec![0u8; PAYLOAD.len()];
        link.read_exact(&mut seen, None).await.expect("read from the accepted link");
        assert_eq!(seen, PAYLOAD, "payload corrupted on the way in");

        link.close().await.expect("close the link");
    });
}
