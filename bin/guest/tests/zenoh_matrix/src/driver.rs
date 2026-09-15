// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The driving half of the zenoh transaction matrix.
//!
//! Runs the cases in order against the responding half: it performs its half of
//! a case, decides whether that half succeeded, and publishes the verdict on
//! `otg/e2e/report/<case>`. The responder records what reached it and asserts
//! on the whole set once this half says it is done. The wire protocol the two
//! halves share is in the crate root, as is why neither half ever retries.

// Zenoh's builders resolve into futures rather than being futures, so every
// one of them has to be turned into a future before it can be given a timeout.
use std::{
    future::IntoFuture,
    sync::{Arc, Mutex},
    time::Duration,
};

use zenoh::{
    bytes::{Encoding, ZBytes},
    qos::{CongestionControl, Priority},
    query::{ConsolidationMode, QueryTarget},
    sample::SampleKind,
    Session,
};

use crate::*;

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
/// How often the readiness poll asks again, and how long a probe is given
/// before another one is published.
const HANDSHAKE_INTERVAL: Duration = Duration::from_millis(200);
/// How often an acknowledgement is looked for.
const ACK_INTERVAL: Duration = Duration::from_millis(20);
/// How long the responder may take to acknowledge the word that a run is over,
/// which is behind everything that run published.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(120);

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

/// Waits until the peer's `ready` queryable answers, which proves its session
/// is up and answering on this link.
///
/// It proves no more than that. The reply travels the data channel and may
/// overtake the declarations the peer sent on the control channel, so what
/// says that a sample published here will reach that peer is [`barrier`].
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

/// What the responder has acknowledged on this session.
///
/// Declared before anything is published, because an acknowledgement may
/// arrive at any time after the sample it answers for, and one that arrives
/// before this subscriber exists is discarded like any other unrouted sample.
struct Acks {
    heard: Arc<Mutex<Vec<String>>>,
}

impl Acks {
    /// Subscribes to the responder's acknowledgements.
    async fn declare(session: &Session) -> Result<Acks, String> {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let seen = heard.clone();
        session
            .declare_subscriber(ACK)
            .callback(move |sample| {
                let said = String::from_utf8_lossy(&sample.payload().to_bytes()).into_owned();
                seen.lock().expect("poisoned").push(said);
            })
            .background()
            .await
            .map_err(|err| format!("declare the ack subscriber: {}", err))?;
        Ok(Acks { heard })
    }

    /// Whether `tag` has been acknowledged.
    fn has(&self, tag: &str) -> bool {
        self.heard.lock().expect("poisoned").iter().any(|said| said == tag)
    }
}

/// Publishes `tag` on the probe key until the responder acknowledges it, which
/// proves that a sample published here now reaches the responder, and that
/// everything published before the acknowledgement already has.
///
/// A push with no route is discarded where it is published, so nothing that is
/// asserted on may be published before this returns. Each turn of the loop
/// publishes again, because the first probes are themselves discarded for want
/// of the very route they test, and because an acknowledgement needs this
/// session's `ack` subscriber to have reached the responder in turn. Pass a
/// `tag` that is used once, so that an acknowledgement of an earlier barrier
/// cannot answer this one.
async fn barrier(session: &Session, acks: &Acks, tag: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let mut probes = 0;
    loop {
        probes += 1;
        put(session, PROBE, tag.to_string()).await?;
        if wait_for_ack(acks, tag, HANDSHAKE_INTERVAL).await.is_ok() {
            // Said only when a probe went unanswered, which is the race this
            // barrier exists for: whoever reads the log can see that it
            // happened and that it was absorbed here.
            if probes > 1 {
                println!("zenoh-vsock-peer: the {} barrier took {} probes", tag, probes);
            }
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the probe {:?} was never acknowledged in {:?}",
                tag, HANDSHAKE_TIMEOUT
            ));
        }
    }
}

/// Waits up to `patience` for the responder to acknowledge `tag`.
async fn wait_for_ack(acks: &Acks, tag: &str, patience: Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        if acks.has(tag) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{:?} was not acknowledged in {:?}", tag, patience));
        }
        tokio::time::sleep(ACK_INTERVAL).await;
    }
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
    // Declared before any case runs, and in a fixed order with the
    // acknowledgement subscriber last, so that an acknowledged probe proves
    // the responder has processed all of them: the responder publishes the
    // acknowledgement, and it can only reach a subscriber it knows about.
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
    let acks = match Acks::declare(&session).await {
        Ok(acks) => acks,
        Err(err) => {
            println!("zenoh-vsock-peer: {}", err);
            return cases.len();
        }
    };

    if let Err(err) = wait_for_peer(&session, READY_HOST).await {
        println!("zenoh-vsock-peer: the Fuchsia side never became ready: {}", err);
        return cases.len();
    }
    if let Err(err) = barrier(&session, &acks, "matrix").await {
        println!("zenoh-vsock-peer: nothing published here reaches the responder: {}", err);
        return cases.len();
    }
    println!("zenoh-vsock-peer: both ends are ready, running {} cases", cases.len());

    let mut failed = 0;
    let mut session = session;
    let mut acks = acks;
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
                // put in its place. The new session acknowledges on a
                // subscriber of its own, so the two travel together.
                let reopened = reopen(&session, &acks, port, &config).await;
                match reopened {
                    Ok((reopened, reopened_acks)) => {
                        session = reopened;
                        acks = reopened_acks;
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

    let done = format!("{}", cases.len());
    if let Err(err) = put(&session, DONE, done.clone()).await {
        println!("zenoh-vsock-peer: cannot say the matrix is done: {}", err);
        failed += 1;
    }
    if let Err(err) = wait_for_ack(&acks, &done, DELIVERY_TIMEOUT).await {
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
    let acks = match Acks::declare(&session).await {
        Ok(acks) => acks,
        Err(err) => {
            println!("zenoh-vsock-peer: {}", err);
            return 1;
        }
    };
    if let Err(err) = wait_for_peer(&session, READY_HOST).await {
        println!("zenoh-vsock-peer: the Fuchsia side never became ready: {}", err);
        return 1;
    }
    // A burst published before the responder's recorder is known here would be
    // discarded sample by sample, and the word that it is over with it.
    if let Err(err) = barrier(&session, &acks, "burst").await {
        println!("zenoh-vsock-peer: nothing published here reaches the responder: {}", err);
        return 1;
    }
    let key = format!("{}/burst", REC);
    for sequence in 0..count {
        if let Err(err) = put(&session, &key, burst_payload(sequence)).await {
            println!("zenoh-vsock-peer: burst stopped at {}: {}", sequence, err);
            return 1;
        }
    }
    let done = burst_done(count);
    if let Err(err) = put(&session, DONE, done.clone()).await {
        println!("zenoh-vsock-peer: cannot say the burst is done: {}", err);
        return 1;
    }
    if let Err(err) = wait_for_ack(&acks, &done, DELIVERY_TIMEOUT).await {
        println!("zenoh-vsock-peer: the burst never reached the Fuchsia side: {}", err);
        return 1;
    }
    println!("zenoh-vsock-peer: burst of {} finished", count);
    let _ = session.close().await;
    0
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
    acks: &Acks,
    port: u32,
    config: impl Fn(u32) -> zenoh::Config,
) -> Result<(Session, Acks), String> {
    // Whatever the cases before this one published is still on the old
    // session's queue, and closing it would discard the tail. An acknowledged
    // probe is behind all of it, so it says the tail has left.
    barrier(session, acks, "reopen/flush").await?;
    step("closing the session", session.close().into_future())
        .await?
        .map_err(|err| format!("close the session: {}", err))?;

    let session = step("reopening the session", zenoh::open(config(port)).into_future())
        .await?
        .map_err(|err| format!("reopen a session: {}", err))?;

    // The responder's declarations have to reach the new session before
    // anything published on it can be routed, and nothing but an acknowledged
    // probe says they have.
    let acks = Acks::declare(&session).await?;
    wait_for_peer(&session, READY_HOST).await?;
    barrier(&session, &acks, "reopen").await?;
    put(&session, &format!("{}/reopen", REC), REOPEN_PAYLOAD).await?;
    Ok((session, acks))
}
