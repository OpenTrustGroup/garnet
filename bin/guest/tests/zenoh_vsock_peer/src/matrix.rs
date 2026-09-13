// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The guest half of the zenoh transaction matrix.
//!
//! One case per kind of thing that crosses a zenoh session, run in order
//! against the Fuchsia side of the vsock link. The guest drives: it performs
//! its half of a case, decides whether that half succeeded, and publishes the
//! verdict on `otg/e2e/report/<case>`. The Fuchsia side records what reached
//! it and asserts on the whole set once the guest says it is done, so a case
//! is only green when both ends agree.
//!
//! The key names and payloads here are a wire protocol shared with
//! `//garnet/bin/guest/tests/zenoh_vsock_e2e_test`, which cannot import them:
//! that test builds for Fuchsia and this binary for the Linux guest, and no
//! crate in the tree is built for both. The two copies must be changed
//! together.
//!
//! # Why there is no retry anywhere
//!
//! Zenoh sends declarations at `Priority::Control` and data at
//! `Priority::Data`, which are separate channels of one transport, so a
//! `Declare` sent before a `Push` is not guaranteed to be *processed* before
//! it. Every case would then race the declaration it depends on, and a test
//! that sometimes passes is worse than none (see the flaky-test rule in
//! AGENTS.md).
//!
//! Both ends therefore shake hands before any case runs. Each declares its
//! entities in a fixed order and declares a `ready` queryable *last*;
//! declarations from one session travel the control channel in order, so a
//! reply to `ready` proves every earlier declaration of that peer has been
//! processed. Each end polls the other's `ready` until it answers, and from
//! then on every case is ordered by construction and runs exactly once.

// Zenoh's builders resolve into futures rather than being futures, so every
// one of them has to be turned into a future before it can be given a timeout.
use std::{future::IntoFuture, time::Duration};

use zenoh::{
    bytes::{Encoding, ZBytes},
    qos::{CongestionControl, Priority},
    query::{ConsolidationMode, QueryTarget},
    sample::SampleKind,
    Session,
};

/// Where the guest asks the Fuchsia side to perform its half of a case.
const CTL: &str = "otg/e2e/ctl";
/// Where the guest publishes its verdict for a case.
const REPORT: &str = "otg/e2e/report";
/// Where the guest publishes the data the Fuchsia side records.
const REC: &str = "otg/e2e/rec";
/// The keys the wildcard case publishes on.
const NARROW: &str = "otg/e2e/narrow";
/// The Fuchsia side's queryables.
const Q: &str = "otg/e2e/q";
/// What the Fuchsia side publishes to the guest.
const H2G: &str = "otg/e2e/h2g";
/// The guest's queryable, which the Fuchsia side queries.
const G2H_QUERY: &str = "otg/e2e/g2h/q";
/// The liveliness keys, one token per end.
const LIVE_GUEST: &str = "otg/e2e/live/guest";
const LIVE_HOST: &str = "otg/e2e/live/host";
const LIVE_ALL: &str = "otg/e2e/live/**";
/// The queryable each end declares last, and the other polls until it answers.
const READY_HOST: &str = "otg/e2e/ready/host";
const READY_GUEST: &str = "otg/e2e/ready/guest";
/// Where the guest says the matrix is over.
const DONE: &str = "otg/e2e/done";

/// The payloads the two ends agree on, so that a corrupted one is a failure
/// rather than a difference nobody looks at.
const PUT_PAYLOAD: &str = "put-from-the-guest";
const PUBLISHER_PAYLOAD_ONE: &str = "publisher-one";
const PUBLISHER_PAYLOAD_TWO: &str = "publisher-two";
const RICH_PAYLOAD: &str = "{\"from\":\"guest\"}";
const RICH_ATTACHMENT: &str = "rich-attachment";
const QUERY_PAYLOAD: &str = "query-from-the-guest";
const QUERY_ATTACHMENT: &str = "query-attachment";
const QUERY_PARAMETERS: &str = "left=1;right=2";
const REPLY_OK_PAYLOAD: &str = "reply-ok-from-the-host";
const REPLY_ERR_PAYLOAD: &str = "reply-err-from-the-host";
const H2G_PAYLOAD: &str = "put-from-the-host";
const H2G_ATTACHMENT: &str = "host-attachment";
const REOPEN_PAYLOAD: &str = "put-after-reopen";

/// The size of the fragmented payload. Zenoh's vsock link has a batch far
/// below this, so a payload this size can only arrive as a `Fragment`
/// sequence, which is the point of the case.
const FRAGMENT_LEN: usize = 4 * 1024 * 1024;
/// A prime step, so the pattern does not repeat on a power-of-two boundary and
/// a misplaced fragment shows up as a mismatch rather than lining up.
const FRAGMENT_PERIOD: usize = 251;

/// Every case, in the order they run. The Fuchsia side expects a verdict for
/// each of these and no others.
pub const CASES: &[&str] = &[
    "session_put",
    "publisher_put",
    "delete",
    "encoding_attachment",
    "wildcard",
    "get_ok",
    "get_err",
    "get_del",
    "get_payload_params",
    "consolidation_none",
    "consolidation_latest",
    "consolidation_monotonic",
    "querier",
    "fragment",
    "qos",
    "liveliness",
    "host_to_guest_put",
    "host_to_guest_delete",
    "host_to_guest_query",
    "reopen",
];

/// Every priority the API exposes. `Priority::Control` is not among them: it
/// is the channel zenoh reserves for its own declarations.
const PRIORITIES: &[(&str, Priority)] = &[
    ("realtime", Priority::RealTime),
    ("interactive_high", Priority::InteractiveHigh),
    ("interactive_low", Priority::InteractiveLow),
    ("data_high", Priority::DataHigh),
    ("data", Priority::Data),
    ("data_low", Priority::DataLow),
    ("background", Priority::Background),
];

/// How long any single exchange may take before the case fails. Generous
/// because the guest runs under TCG, but finite because a case that hangs must
/// fail rather than run out the CI timeout with nothing to show.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the two ends may take to see each other's declarations.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the readiness poll asks again.
const HANDSHAKE_INTERVAL: Duration = Duration::from_millis(200);

/// A case's outcome: `Ok(())`, or the sentence the report carries.
type Case = Result<(), String>;

/// Fails a case with a formatted message, the way `?` would.
macro_rules! fail {
    ($($arg:tt)*) => { return Err(format!($($arg)*)) };
}

/// Awaits `fut`, failing the case if it takes longer than a step.
async fn step<T>(what: &str, fut: impl std::future::Future<Output = T>) -> Result<T, String> {
    tokio::time::timeout(STEP_TIMEOUT, fut)
        .await
        .map_err(|_| format!("{} did not finish in {:?}", what, STEP_TIMEOUT))
}

/// Publishes `payload` on `key` and waits for zenoh to have taken it.
///
/// Every publication in the matrix blocks rather than dropping: zenoh's
/// default congestion control discards a sample when the transport queue is
/// full, which would make an assertion on what arrived depend on timing.
async fn put(session: &Session, key: &str, payload: impl Into<ZBytes>) -> Case {
    step(
        "the put",
        session
            .put(key, payload)
            .congestion_control(CongestionControl::Block)
            .into_future(),
    )
    .await?
    .map_err(|err| format!("put {}: {}", key, err))
}

/// Reads a sample's payload as text, or says why it could not.
fn text(payload: &ZBytes) -> Result<String, String> {
    payload
        .try_to_string()
        .map(|text| text.into_owned())
        .map_err(|err| format!("payload is not text: {}", err))
}

/// The bytes the fragmented payload carries.
fn fragment_payload() -> Vec<u8> {
    (0..FRAGMENT_LEN).map(|i| (i % FRAGMENT_PERIOD) as u8).collect()
}

/// Waits until the peer's `ready` queryable answers, which proves every
/// declaration it made before that queryable has been processed here.
pub async fn wait_for_peer(session: &Session, key: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        let replies = session
            .get(key)
            .timeout(HANDSHAKE_INTERVAL)
            .await
            .map_err(|err| format!("query {}: {}", key, err))?;
        if replies.recv_async().await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{} never answered in {:?}", key, HANDSHAKE_TIMEOUT));
        }
        tokio::time::sleep(HANDSHAKE_INTERVAL).await;
    }
}

/// Waits until everything published so far has reached the Fuchsia side.
///
/// A `put` resolves once the sample has been handed to the session's send
/// pipeline, not once it has left the link, and closing a session drops
/// whatever is still queued on it. After a long run of samples that queue is
/// deep, and the last thing published -- the word that the run is over -- is
/// exactly what the close then throws away. A query travels the same priority
/// channel as the puts before it, so a reply to one is proof that all of them
/// have been delivered.
async fn flush(session: &Session) -> Result<(), String> {
    wait_for_peer(session, READY_HOST).await
}

/// Runs `cases` and returns the number of them that failed.
///
/// `cases` is `CASES` for a whole run; a subset is for debugging one case by
/// hand, where the Fuchsia side still declares everything but asserts nothing.
/// `reopen` comes last because it closes the session the others run on; it
/// reports and says the matrix is done over the session it opened.
pub async fn run(
    session: Session,
    port: u32,
    config: impl Fn(u32) -> zenoh::Config,
    cases: &[&str],
) -> usize {
    // Declared before the readiness handshake, so that the reply to
    // `ready/guest` tells the Fuchsia side these exist.
    let host_to_guest = match session.declare_subscriber(format!("{}/**", H2G)).await {
        Ok(subscriber) => subscriber,
        Err(err) => {
            println!("zenoh-vsock-peer: cannot subscribe to {}: {}", H2G, err);
            return cases.len();
        }
    };
    let queried = match session.declare_queryable(G2H_QUERY).await {
        Ok(queryable) => queryable,
        Err(err) => {
            println!("zenoh-vsock-peer: cannot declare {}: {}", G2H_QUERY, err);
            return cases.len();
        }
    };
    let ready = match session.declare_queryable(READY_GUEST).await {
        Ok(queryable) => queryable,
        Err(err) => {
            println!("zenoh-vsock-peer: cannot declare {}: {}", READY_GUEST, err);
            return cases.len();
        }
    };
    // Answer readiness queries for as long as the session lives. Nothing reads
    // this handle again; dropping it would undeclare the queryable.
    let ready_session = session.clone();
    tokio::spawn(async move {
        while let Ok(query) = ready.recv_async().await {
            let _ = query.reply(READY_GUEST, "ready").await;
        }
        drop(ready_session);
    });

    if let Err(err) = wait_for_peer(&session, READY_HOST).await {
        println!("zenoh-vsock-peer: the Fuchsia side never became ready: {}", err);
        return cases.len();
    }
    println!("zenoh-vsock-peer: both ends are ready, running {} cases", cases.len());

    let mut failed = 0;
    let mut session = session;
    for name in cases {
        let verdict = match *name {
            "session_put" => session_put(&session).await,
            "publisher_put" => publisher_put(&session).await,
            "delete" => delete(&session).await,
            "encoding_attachment" => encoding_attachment(&session).await,
            "wildcard" => wildcard(&session).await,
            "get_ok" => get_ok(&session).await,
            "get_err" => get_err(&session).await,
            "get_del" => get_del(&session).await,
            "get_payload_params" => get_payload_params(&session).await,
            "consolidation_none" => consolidation_none(&session).await,
            "consolidation_latest" => consolidation_latest(&session).await,
            "consolidation_monotonic" => consolidation_monotonic(&session).await,
            "querier" => querier(&session).await,
            "fragment" => fragment(&session).await,
            "qos" => qos(&session).await,
            "liveliness" => liveliness(&session).await,
            "host_to_guest_put" => host_to_guest_put(&session, &host_to_guest).await,
            "host_to_guest_delete" => host_to_guest_delete(&session, &host_to_guest).await,
            "host_to_guest_query" => host_to_guest_query(&session, &queried).await,
            "reopen" => {
                // Bound the borrow of the old session before the new one is
                // put in its place.
                let reopened = reopen(&session, port, &config).await;
                match reopened {
                    Ok(reopened) => {
                        session = reopened;
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
            other => Err(format!("no such case: {}", other)),
        };

        // The console line is for whoever reads the log; the report is what
        // the Fuchsia side asserts on.
        match &verdict {
            Ok(()) => println!("zenoh-vsock-peer: case {} pass", name),
            Err(err) => {
                println!("zenoh-vsock-peer: case {} fail: {}", name, err);
                failed += 1;
            }
        }
        let report = match &verdict {
            Ok(()) => "pass".to_string(),
            Err(err) => format!("fail: {}", err),
        };
        if let Err(err) = put(&session, &format!("{}/{}", REPORT, name), report).await {
            println!("zenoh-vsock-peer: cannot report {}: {}", name, err);
            failed += 1;
        }
    }

    if let Err(err) = put(&session, DONE, format!("{}", cases.len())).await {
        println!("zenoh-vsock-peer: cannot say the matrix is done: {}", err);
        failed += 1;
    }
    if let Err(err) = flush(&session).await {
        println!("zenoh-vsock-peer: the reports never reached the Fuchsia side: {}", err);
        failed += 1;
    }
    println!("zenoh-vsock-peer: matrix finished, {} case(s) failed", failed);
    let _ = session.close().await;
    failed
}

/// Publishes `count` sequence-numbered samples on one key as fast as the
/// transport takes them, and then says the burst is over.
///
/// This is the sustained half of the stress entry: one priority, one key, one
/// session, so the Fuchsia side may assert that every sample arrived exactly
/// once and in order. Nothing else in the matrix says anything about a long
/// run of samples.
pub async fn run_burst(session: Session, count: usize) -> usize {
    if let Err(err) = wait_for_peer(&session, READY_HOST).await {
        println!("zenoh-vsock-peer: the Fuchsia side never became ready: {}", err);
        return 1;
    }
    let key = format!("{}/burst", REC);
    for sequence in 0..count {
        if let Err(err) = put(&session, &key, burst_payload(sequence)).await {
            println!("zenoh-vsock-peer: burst stopped at {}: {}", sequence, err);
            return 1;
        }
    }
    if let Err(err) = put(&session, DONE, burst_done(count)).await {
        println!("zenoh-vsock-peer: cannot say the burst is done: {}", err);
        return 1;
    }
    if let Err(err) = flush(&session).await {
        println!("zenoh-vsock-peer: the burst never reached the Fuchsia side: {}", err);
        return 1;
    }
    println!("zenoh-vsock-peer: burst of {} finished", count);
    let _ = session.close().await;
    0
}

/// The payload of one burst sample: its sequence number, zero-padded so that
/// every sample is the same size on the wire.
fn burst_payload(sequence: usize) -> String {
    format!("{:08}", sequence)
}

/// What the guest says when a burst is over, which is not what it says when the
/// matrix is over.
fn burst_done(count: usize) -> String {
    format!("burst:{}", count)
}

/// A sample published straight from the session.
async fn session_put(session: &Session) -> Case {
    put(session, &format!("{}/session_put", REC), PUT_PAYLOAD).await
}

/// A publisher declared once and used twice, which is a `Declare(Publisher)`
/// followed by two pushes rather than two independent pushes.
async fn publisher_put(session: &Session) -> Case {
    let publisher = step(
        "declaring the publisher",
        session
            .declare_publisher(format!("{}/publisher_put", REC))
            .congestion_control(CongestionControl::Block)
            .into_future(),
    )
    .await?
    .map_err(|err| format!("declare a publisher: {}", err))?;
    step("the first publisher put", publisher.put(PUBLISHER_PAYLOAD_ONE).into_future())
        .await?
        .map_err(|err| format!("first publisher put: {}", err))?;
    step("the second publisher put", publisher.put(PUBLISHER_PAYLOAD_TWO).into_future())
        .await?
        .map_err(|err| format!("second publisher put: {}", err))
}

/// A put and then a delete on the same key, so the Fuchsia side sees both
/// sample kinds on one key expression.
async fn delete(session: &Session) -> Case {
    let key = format!("{}/delete", REC);
    put(session, &key, PUT_PAYLOAD).await?;
    step(
        "the delete",
        session.delete(&key).congestion_control(CongestionControl::Block).into_future(),
    )
    .await?
    .map_err(|err| format!("delete {}: {}", key, err))
}

/// A put through a key expression declared once, carrying an encoding and an
/// attachment, which is the fullest form a sample takes on the wire.
async fn encoding_attachment(session: &Session) -> Case {
    let declared = step(
        "declaring the key expression",
        session.declare_keyexpr(format!("{}/rich", REC)).into_future(),
    )
    .await?
    .map_err(|err| format!("declare a key expression: {}", err))?;
    step(
        "the rich put",
        session
            .put(&declared, RICH_PAYLOAD)
            .encoding(Encoding::APPLICATION_JSON)
            .attachment(RICH_ATTACHMENT)
            .congestion_control(CongestionControl::Block)
            .into_future(),
    )
    .await?
    .map_err(|err| format!("rich put: {}", err))
}

/// Two keys that differ only past the chunk a single `*` covers, so the
/// Fuchsia side's narrow subscriber must receive one and not the other while
/// its `**` recorder receives both.
async fn wildcard(session: &Session) -> Case {
    put(session, &format!("{}/a/one", NARROW), "matches-one-chunk").await?;
    put(session, &format!("{}/a/one/two", NARROW), "matches-two-chunks").await
}

/// A query answered with a value.
async fn get_ok(session: &Session) -> Case {
    let replies = step(
        "the query",
        session.get(format!("{}/ok", Q)).timeout(STEP_TIMEOUT).into_future(),
    )
    .await?
    .map_err(|err| format!("query: {}", err))?;

    let reply = step("the reply", replies.recv_async())
        .await?
        .map_err(|err| format!("no reply: {}", err))?;
    match reply.result() {
        Ok(sample) => {
            let payload = text(sample.payload())?;
            if payload != REPLY_OK_PAYLOAD {
                fail!("reply payload is {:?}, expected {:?}", payload, REPLY_OK_PAYLOAD);
            }
        }
        Err(err) => fail!("the reply is an error: {:?}", text(err.payload())),
    }
    if step("the final response", replies.recv_async()).await?.is_ok() {
        fail!("a second reply arrived where one was expected");
    }
    Ok(())
}

/// A query answered with an error, which travels as a `Response` of its own
/// kind rather than as a sample.
async fn get_err(session: &Session) -> Case {
    let replies = step(
        "the query",
        session.get(format!("{}/err", Q)).timeout(STEP_TIMEOUT).into_future(),
    )
    .await?
    .map_err(|err| format!("query: {}", err))?;

    let reply = step("the reply", replies.recv_async())
        .await?
        .map_err(|err| format!("no reply: {}", err))?;
    match reply.result() {
        Ok(sample) => fail!("expected an error, got {:?}", text(sample.payload())),
        Err(err) => {
            let payload = text(err.payload())?;
            if payload != REPLY_ERR_PAYLOAD {
                fail!("error payload is {:?}, expected {:?}", payload, REPLY_ERR_PAYLOAD);
            }
        }
    }
    Ok(())
}

/// A query answered with a delete, which is a reply whose sample kind is
/// `Delete` rather than `Put`.
async fn get_del(session: &Session) -> Case {
    let replies = step(
        "the query",
        session.get(format!("{}/del", Q)).timeout(STEP_TIMEOUT).into_future(),
    )
    .await?
    .map_err(|err| format!("query: {}", err))?;

    let reply = step("the reply", replies.recv_async())
        .await?
        .map_err(|err| format!("no reply: {}", err))?;
    match reply.result() {
        Ok(sample) => {
            if sample.kind() != SampleKind::Delete {
                fail!("reply kind is {:?}, expected Delete", sample.kind());
            }
        }
        Err(err) => fail!("the reply is an error: {:?}", text(err.payload())),
    }
    Ok(())
}

/// A query that carries a payload, an attachment and selector parameters, all
/// of which the Fuchsia side echoes back so that both directions of the
/// request framing are checked at once.
async fn get_payload_params(session: &Session) -> Case {
    let replies = step(
        "the query",
        session
            .get(format!("{}/echo?{}", Q, QUERY_PARAMETERS))
            .payload(QUERY_PAYLOAD)
            .attachment(QUERY_ATTACHMENT)
            .timeout(STEP_TIMEOUT)
            .into_future(),
    )
    .await?
    .map_err(|err| format!("query: {}", err))?;

    let reply = step("the reply", replies.recv_async())
        .await?
        .map_err(|err| format!("no reply: {}", err))?;
    let sample = match reply.result() {
        Ok(sample) => sample,
        Err(err) => fail!("the reply is an error: {:?}", text(err.payload())),
    };
    // The Fuchsia side echoes what it saw as "<parameters>|<payload>|<attachment>".
    let echoed = text(sample.payload())?;
    let expected = format!("{}|{}|{}", QUERY_PARAMETERS, QUERY_PAYLOAD, QUERY_ATTACHMENT);
    if echoed != expected {
        fail!("the query came back as {:?}, expected {:?}", echoed, expected);
    }
    Ok(())
}

/// Two queryables on one key, with no consolidation, so both replies arrive.
/// `QueryTarget::All` is needed because the default target stops at the
/// complete queryable.
async fn consolidation_none(session: &Session) -> Case {
    let count = count_replies(session, "multi", QueryTarget::All, ConsolidationMode::None).await?;
    if count != 2 {
        fail!("{} replies arrived unconsolidated, expected 2", count);
    }
    Ok(())
}

/// The same two queryables, consolidated to the latest reply per key. Which of
/// the two survives is up to arrival order, so only the count is asserted.
async fn consolidation_latest(session: &Session) -> Case {
    let count = count_replies(session, "multi", QueryTarget::All, ConsolidationMode::Latest).await?;
    if count != 1 {
        fail!("{} replies arrived consolidated, expected 1", count);
    }
    Ok(())
}

/// Monotonic consolidation against a single queryable. Run against the pair it
/// would be the arrival order that decided how many replies survive, which is
/// not something a test may assert on.
async fn consolidation_monotonic(session: &Session) -> Case {
    let count =
        count_replies(session, "single", QueryTarget::All, ConsolidationMode::Monotonic).await?;
    if count != 1 {
        fail!("{} replies arrived, expected 1", count);
    }
    Ok(())
}

/// Queries `Q/<suffix>` and counts the replies, failing on an error reply.
async fn count_replies(
    session: &Session,
    suffix: &str,
    target: QueryTarget,
    consolidation: ConsolidationMode,
) -> Result<usize, String> {
    let replies = step(
        "the query",
        session
            .get(format!("{}/{}", Q, suffix))
            .target(target)
            .consolidation(consolidation)
            .timeout(STEP_TIMEOUT)
            .into_future(),
    )
    .await?
    .map_err(|err| format!("query: {}", err))?;

    let mut count = 0;
    // The handler ends when the final response arrives, so this drains rather
    // than waiting for a reply that is not coming.
    while let Ok(reply) = step("a reply", replies.recv_async()).await? {
        if let Err(err) = reply.result() {
            return Err(format!("a reply is an error: {:?}", text(err.payload())));
        }
        count += 1;
    }
    Ok(count)
}

/// A querier, which declares the interest once and then issues queries against
/// it, rather than declaring interest per query as `Session::get` does.
async fn querier(session: &Session) -> Case {
    let querier = step(
        "declaring the querier",
        session.declare_querier(format!("{}/ok", Q)).timeout(STEP_TIMEOUT).into_future(),
    )
    .await?
    .map_err(|err| format!("declare a querier: {}", err))?;

    for attempt in 1..=2 {
        let replies = step("the querier query", querier.get().into_future())
            .await?
            .map_err(|err| format!("querier get {}: {}", attempt, err))?;
        let reply = step("the querier reply", replies.recv_async())
            .await?
            .map_err(|err| format!("querier get {} had no reply: {}", attempt, err))?;
        match reply.result() {
            Ok(sample) => {
                let payload = text(sample.payload())?;
                if payload != REPLY_OK_PAYLOAD {
                    fail!("querier reply {} is {:?}", attempt, payload);
                }
            }
            Err(err) => fail!("querier reply {} is an error: {:?}", attempt, text(err.payload())),
        }
    }
    Ok(())
}

/// A payload far larger than the link's batch, which the transport has to cut
/// into fragments and the far end has to put back together.
async fn fragment(session: &Session) -> Case {
    put(session, &format!("{}/fragment", REC), fragment_payload()).await
}

/// One put per priority, each sent twice: batched, and expressed, which skips
/// the batch. Ordering across priorities is not defined, so the Fuchsia side
/// asserts on the set of keys rather than on their order.
async fn qos(session: &Session) -> Case {
    for (name, priority) in PRIORITIES {
        for express in [false, true] {
            let key = format!("{}/qos/{}/{}", REC, name, express);
            step(
                "the qos put",
                session
                    .put(&key, *name)
                    .priority(*priority)
                    .express(express)
                    .congestion_control(CongestionControl::Block)
                    .into_future(),
            )
            .await?
            .map_err(|err| format!("put {}: {}", key, err))?;
        }
    }
    Ok(())
}

/// A liveliness token, which the Fuchsia side's liveliness subscriber sees
/// appear and then disappear, and a liveliness query, which finds the token
/// the Fuchsia side declared before the guest connected.
async fn liveliness(session: &Session) -> Case {
    let token = step(
        "declaring the token",
        session.liveliness().declare_token(LIVE_GUEST).into_future(),
    )
    .await?
    .map_err(|err| format!("declare a liveliness token: {}", err))?;

    let replies = step(
        "the liveliness query",
        session.liveliness().get(LIVE_ALL).timeout(STEP_TIMEOUT).into_future(),
    )
    .await?
    .map_err(|err| format!("liveliness get: {}", err))?;

    let mut seen = Vec::new();
    while let Ok(reply) = step("a liveliness reply", replies.recv_async()).await? {
        match reply.result() {
            Ok(sample) => seen.push(sample.key_expr().to_string()),
            Err(err) => fail!("a liveliness reply is an error: {:?}", text(err.payload())),
        }
    }
    if !seen.iter().any(|key| key == LIVE_HOST) {
        fail!("the liveliness query saw {:?}, not {}", seen, LIVE_HOST);
    }
    if !seen.iter().any(|key| key == LIVE_GUEST) {
        fail!("the liveliness query saw {:?}, not its own token {}", seen, LIVE_GUEST);
    }

    // Dropping the token would undeclare it too, but undeclaring says so.
    step("undeclaring the token", token.undeclare().into_future())
        .await?
        .map_err(|err| format!("undeclare the liveliness token: {}", err))
}

/// A sample that starts on Fuchsia and ends here, carrying an encoding and an
/// attachment so the reverse direction is checked as fully as the forward one.
async fn host_to_guest_put(
    session: &Session,
    subscriber: &zenoh::pubsub::Subscriber<
        zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>,
    >,
) -> Case {
    put(session, &format!("{}/host_to_guest_put", CTL), "go").await?;

    let sample = step("the sample from Fuchsia", subscriber.recv_async())
        .await?
        .map_err(|err| format!("the subscriber ended: {}", err))?;
    if sample.kind() != SampleKind::Put {
        fail!("sample kind is {:?}, expected Put", sample.kind());
    }
    let payload = text(sample.payload())?;
    if payload != H2G_PAYLOAD {
        fail!("payload is {:?}, expected {:?}", payload, H2G_PAYLOAD);
    }
    if sample.encoding() != &Encoding::TEXT_PLAIN {
        fail!("encoding is {:?}, expected {:?}", sample.encoding(), Encoding::TEXT_PLAIN);
    }
    match sample.attachment() {
        Some(attachment) => {
            let attachment = text(attachment)?;
            if attachment != H2G_ATTACHMENT {
                fail!("attachment is {:?}, expected {:?}", attachment, H2G_ATTACHMENT);
            }
        }
        None => fail!("the sample carried no attachment"),
    }
    Ok(())
}

/// A delete that starts on Fuchsia, so that both sample kinds are proven in
/// both directions.
async fn host_to_guest_delete(
    session: &Session,
    subscriber: &zenoh::pubsub::Subscriber<
        zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>,
    >,
) -> Case {
    put(session, &format!("{}/host_to_guest_delete", CTL), "go").await?;

    let sample = step("the delete from Fuchsia", subscriber.recv_async())
        .await?
        .map_err(|err| format!("the subscriber ended: {}", err))?;
    if sample.kind() != SampleKind::Delete {
        fail!("sample kind is {:?}, expected Delete", sample.kind());
    }
    Ok(())
}

/// Three queries that start on Fuchsia and are answered here, one per reply
/// kind, so that the guest is proven as a queryable and not only as a querier.
async fn host_to_guest_query(
    session: &Session,
    queryable: &zenoh::query::Queryable<zenoh::handlers::FifoChannelHandler<zenoh::query::Query>>,
) -> Case {
    put(session, &format!("{}/host_to_guest_query", CTL), "go").await?;

    let mut answered = Vec::new();
    while answered.len() < 3 {
        let query = step("a query from Fuchsia", queryable.recv_async())
            .await?
            .map_err(|err| format!("the queryable ended: {}", err))?;
        // The Fuchsia side asks for one reply kind per query and says which in
        // the selector, so that one queryable can prove all three.
        let kind = query
            .parameters()
            .get("reply")
            .ok_or_else(|| format!("a query arrived without a reply kind: {}", query.selector()))?
            .to_string();
        let replied = match kind.as_str() {
            "ok" => query.reply(G2H_QUERY, REPLY_OK_PAYLOAD).await,
            "err" => query.reply_err(REPLY_ERR_PAYLOAD).await,
            "del" => query.reply_del(G2H_QUERY).await,
            other => fail!("the Fuchsia side asked for reply kind {:?}", other),
        };
        replied.map_err(|err| format!("reply {}: {}", kind, err))?;
        answered.push(kind);
    }

    for kind in ["ok", "err", "del"] {
        if !answered.iter().any(|seen| seen == kind) {
            fail!("no {} query arrived; answered {:?}", kind, answered);
        }
    }
    Ok(())
}

/// Closes the session and opens another on the same link, which tears the
/// transport down and builds it again, then publishes over the new one.
///
/// Everything the old session declared goes with it, so this runs last. The
/// report for this case and the end of the matrix both travel the new session,
/// which is what proves it usable.
async fn reopen(
    session: &Session,
    port: u32,
    config: impl Fn(u32) -> zenoh::Config,
) -> Result<Session, String> {
    // Whatever the cases before this one published is still on the old
    // session's queue, and closing it would discard the tail.
    flush(session).await?;
    step("closing the session", session.close().into_future())
        .await?
        .map_err(|err| format!("close the session: {}", err))?;

    let session = step("reopening the session", zenoh::open(config(port)).into_future())
        .await?
        .map_err(|err| format!("reopen a session: {}", err))?;

    // The Fuchsia side's declarations have to reach the new session before
    // anything published on it can be routed, and the same handshake proves it.
    wait_for_peer(&session, READY_HOST).await?;
    put(&session, &format!("{}/reopen", REC), REOPEN_PAYLOAD).await?;
    Ok(session)
}
