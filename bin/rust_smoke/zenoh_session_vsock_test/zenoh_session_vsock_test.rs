// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Opens a zenoh session over the Fuchsia vsock link, with no guest.
//!
//! The transport test next door stops at `TransportManager`. This drives the
//! whole `zenoh` facade: two sessions complete the handshake over vsock, one
//! declares a subscriber and the other publishes to it, so the routing and key
//! expression layers run too. A second pair answers a query, covering the
//! query and reply path a service such as the Key Manager is built on.
//!
//! Everything but vsock is off in the config. This build has no TCP, UDP or
//! multicast link, so leaving scouting enabled would have each session hunting
//! for peers over transports that do not exist.

use std::{
    sync::{mpsc as std_mpsc, Arc, Mutex},
    time::Duration,
};

use fidl::endpoints::create_request_stream;
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HostVsockEndpointRequest};
use fuchsia_async as fasync;
use futures::StreamExt;
use tokio::runtime::Builder;

const GUEST_PORT: u32 = 7447;
const CID: u32 = 11;

/// Long enough that a slow QEMU never trips it, short enough that a genuine
/// hang still ends the test rather than the CI job.
const TIMEOUT: Duration = Duration::from_secs(60);

const KEY: &str = "otg/zenoh/vsock/test";
const PAYLOAD: &str = "zenoh session over virtio-vsock";

// The query test gets its own context ID, and so its own loopback endpoint, so
// it cannot meet the sample test's sessions if both run in one process.
const QUERY_CID: u32 = 12;
const QUERY_KEY: &str = "otg/zenoh/vsock/query";
const UNANSWERED_KEY: &str = "otg/zenoh/vsock/nobody";
const QUESTION: &str = "ping";
const ANSWER: &str = "zenoh reply over virtio-vsock";

/// How long one get waits for replies before it completes. A get that misses
/// the queryable because its declaration has not crossed yet comes back empty
/// after this long, and so does the get nobody answers. Long enough for a reply
/// over a slow QEMU, short enough to keep the retry loop and that last get
/// quick.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Stands up a `HostVsockEndpoint` that loops a `Connect` back into the
/// listener registered by an earlier `Listen`.
///
/// A real endpoint bridges a guest's connection to a host listener. This one
/// bridges the two sessions in this process: the socket the acceptor returns is
/// handed straight back as the connecting side's `Connect` response, so both
/// ends hold opposite halves of one `zx::socket` pair and nothing in the middle
/// has to move bytes. A `Connect` that arrives first is held, because a
/// listener registers its acceptor without waiting for the `Listen` round trip.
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

                let mut acceptor = None;
                let mut pending = Vec::new();

                while let Some(request) = requests.next().await {
                    match request.expect("endpoint request") {
                        HostVsockEndpointRequest::Listen { port, acceptor: a, responder } => {
                            assert_eq!(port, GUEST_PORT, "listened on the wrong port");
                            responder.send(&mut Ok(())).expect("Listen response");
                            let a = a.into_proxy().expect("acceptor proxy");
                            for responder in pending.drain(..) {
                                connect_through(&a, cid, responder).await;
                            }
                            acceptor = Some(a);
                        }
                        HostVsockEndpointRequest::Connect { guest_port, responder } => {
                            assert_eq!(guest_port, GUEST_PORT, "connected to the wrong port");
                            match acceptor.as_ref() {
                                Some(a) => connect_through(a, cid, responder).await,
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
async fn connect_through(
    acceptor: &fidl_fuchsia_virtualization::HostVsockAcceptorProxy,
    cid: u32,
    responder: fidl_fuchsia_virtualization::HostVsockEndpointConnectResponder,
) {
    let socket = acceptor
        .accept(cid, GUEST_PORT, GUEST_PORT)
        .await
        .expect("Accept FIDL call")
        .expect("the acceptor refused the connection");
    responder.send(&mut Ok(socket)).expect("Connect response");
}

/// A config with every transport but vsock switched off.
fn config(role: &str, endpoints: &str, cid: u32) -> zenoh::Config {
    let mut config = zenoh::Config::default();
    config.insert_json5("mode", &format!("\"{}\"", role)).expect("set the session mode");
    config
        .insert_json5(endpoints, &format!("[\"vsock/{}:{}\"]", cid, GUEST_PORT))
        .expect("set the vsock endpoint");
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .expect("disable multicast scouting");
    config.insert_json5("scouting/gossip/enabled", "false").expect("disable gossip scouting");
    config
}

/// zenoh's config types are deep enough to overflow a default stack.
///
/// `Config` is a `validated_struct` tree that serde walks recursively, and
/// building or deserializing one needs far more stack than the 2018 default.
/// Under `-Zpanic_abort_tests` libtest runs the test body on the initial
/// thread, which overflows there: the process takes a data abort whose faulting
/// address is the stack pointer itself.
const STACK_SIZE: usize = 16 * 1024 * 1024;

fn runtime() -> tokio::runtime::Runtime {
    Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(STACK_SIZE)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

/// Runs `body` on a thread with a stack big enough for the above.
fn with_big_stack(body: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(body)
        .expect("spawn the test thread")
        .join()
        .expect("the test thread panicked");
}

/// A subscriber on one session receives what the other session publishes.
#[test]
fn session_carries_a_sample_over_vsock() {
    install_loopback_endpoint(CID);

    with_big_stack(|| runtime().block_on(async {
        let listener = tokio::time::timeout(
            TIMEOUT,
            zenoh::open(config("peer", "listen/endpoints", CID)),
        )
        .await
        .expect("opening the listening session hung")
        .expect("open the listening session");

        let received = Arc::new(Mutex::new(Vec::new()));
        let seen = received.clone();
        let subscriber = tokio::time::timeout(
            TIMEOUT,
            listener.declare_subscriber(KEY).callback(move |sample| {
                let text = sample.payload().try_to_string().expect("payload is not text");
                seen.lock().expect("the sample list is poisoned").push(text.into_owned());
            }),
        )
        .await
        .expect("declaring the subscriber hung")
        .expect("declare a subscriber");

        let publisher =
            tokio::time::timeout(TIMEOUT, zenoh::open(config("client", "connect/endpoints", CID)))
                .await
                .expect("opening the publishing session hung")
                .expect("open the publishing session");

        // The subscriber's declaration has to reach the publishing side before a
        // put can be routed to it, and that happens over the session rather than
        // in step with open(), so publish until one lands.
        let deadline = std::time::Instant::now() + TIMEOUT;
        loop {
            tokio::time::timeout(TIMEOUT, publisher.put(KEY, PAYLOAD))
                .await
                .expect("publishing hung")
                .expect("publish a sample");

            if !received.lock().expect("the sample list is poisoned").is_empty() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no sample ever reached the subscriber");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let samples = received.lock().expect("the sample list is poisoned").clone();
        assert_eq!(samples[0], PAYLOAD, "payload corrupted on the way through");

        drop(subscriber);
        tokio::time::timeout(TIMEOUT, publisher.close())
            .await
            .expect("closing the publishing session hung")
            .expect("close the publishing session");
        tokio::time::timeout(TIMEOUT, listener.close())
            .await
            .expect("closing the listening session hung")
            .expect("close the listening session");
    }));
}

/// A queryable on one session answers a get from the other, and a get that no
/// queryable matches completes with no reply rather than waiting forever.
#[test]
fn session_answers_a_query_over_vsock() {
    use zenoh::Wait;

    install_loopback_endpoint(QUERY_CID);

    with_big_stack(|| runtime().block_on(async {
        let responder = tokio::time::timeout(
            TIMEOUT,
            zenoh::open(config("peer", "listen/endpoints", QUERY_CID)),
        )
        .await
        .expect("opening the responding session hung")
        .expect("open the responding session");

        let queryable = tokio::time::timeout(
            TIMEOUT,
            // This runs on a zenoh thread, where a panic would not reach the
            // test, so trouble goes back to the requester as an error reply
            // and the test fails on that instead.
            responder.declare_queryable(QUERY_KEY).callback(|query| {
                let key = query.key_expr().clone();
                let question = query.payload().map(|p| p.try_to_string());
                let sent = match question {
                    Some(Ok(question)) => {
                        query.reply(key, format!("{}:{}", ANSWER, question)).wait()
                    }
                    _ => query.reply_err("the query carried no text payload").wait(),
                };
                if let Err(e) = sent {
                    eprintln!("sending the reply failed: {}", e);
                }
            }),
        )
        .await
        .expect("declaring the queryable hung")
        .expect("declare a queryable");

        let requester =
            tokio::time::timeout(TIMEOUT, zenoh::open(config("client", "connect/endpoints", QUERY_CID)))
                .await
                .expect("opening the requesting session hung")
                .expect("open the requesting session");

        // Collects every reply to one get. The get completes, and the channel
        // closes, once each matching queryable has answered or the query has
        // timed out.
        let ask = |key: &'static str| {
            let requester = &requester;
            async move {
                let replies = tokio::time::timeout(
                    TIMEOUT,
                    requester.get(key).payload(QUESTION).timeout(QUERY_TIMEOUT),
                )
                .await
                .expect("issuing the get hung")
                .expect("issue a get");
                let mut answers = Vec::new();
                while let Ok(reply) = tokio::time::timeout(TIMEOUT, replies.recv_async())
                    .await
                    .expect("the get never completed")
                {
                    let sample = reply.result().expect("the queryable replied with an error");
                    let text = sample.payload().try_to_string().expect("reply is not text");
                    answers.push(text.into_owned());
                }
                answers
            }
        };

        // As with a put, a get reaches the queryable only once its declaration
        // has crossed to the requesting side, so ask until an answer comes back.
        let deadline = std::time::Instant::now() + TIMEOUT;
        let answers = loop {
            let answers = ask(QUERY_KEY).await;
            if !answers.is_empty() {
                break answers;
            }
            assert!(std::time::Instant::now() < deadline, "no reply ever reached the requester");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(answers, vec![format!("{}:{}", ANSWER, QUESTION)], "reply corrupted or repeated");

        assert!(ask(UNANSWERED_KEY).await.is_empty(), "a get nobody answers got a reply");

        tokio::time::timeout(TIMEOUT, queryable.undeclare())
            .await
            .expect("undeclaring the queryable hung")
            .expect("undeclare the queryable");
        tokio::time::timeout(TIMEOUT, requester.close())
            .await
            .expect("closing the requesting session hung")
            .expect("close the requesting session");
        tokio::time::timeout(TIMEOUT, responder.close())
            .await
            .expect("closing the responding session hung")
            .expect("close the responding session");
    }));
}
