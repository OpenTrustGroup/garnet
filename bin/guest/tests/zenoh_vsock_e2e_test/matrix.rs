// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The Fuchsia half of the zenoh transaction matrix.
//!
//! The guest drives the matrix and publishes a verdict per case; this side
//! declares everything the guest talks to, records what reached it, performs
//! the half of a case that has to start on Fuchsia, and asserts on the whole
//! set once the guest says it is done. A case is green only when both ends
//! agree.
//!
//! The key names and payloads here are a wire protocol shared with
//! `//garnet/bin/guest/tests/zenoh_vsock_peer/src/matrix.rs`, which cannot
//! import them: that binary builds for the Linux guest and this test for
//! Fuchsia, and no crate in the tree is built for both. The two copies must be
//! changed together.
//!
//! Both ends shake hands before any case runs, because zenoh sends
//! declarations at `Priority::Control` and data at `Priority::Data`, which are
//! separate channels of one transport: a `Declare` sent before a `Push` is not
//! guaranteed to be processed before it. Each end declares its entities in a
//! fixed order with a `ready` queryable last, and polls the other's `ready`
//! until it answers. A reply proves every earlier declaration of that peer has
//! been processed, so no case has to be retried into passing.

use std::{
    collections::HashMap,
    future::IntoFuture,
    sync::{Arc, Mutex},
    time::Duration,
};

use zenoh::{
    bytes::{Encoding, ZBytes},
    liveliness::LivelinessToken,
    qos::CongestionControl,
    sample::{Sample, SampleKind},
    Session,
};

/// Where the guest asks this side to perform its half of a case.
const CTL: &str = "otg/e2e/ctl";
/// Where the guest publishes its verdict for a case.
const REPORT: &str = "otg/e2e/report";
/// Where the guest publishes the data this side records.
const REC: &str = "otg/e2e/rec";
/// The keys the wildcard case publishes on.
const NARROW: &str = "otg/e2e/narrow";
/// This side's queryables.
const Q: &str = "otg/e2e/q";
/// What this side publishes to the guest.
const H2G: &str = "otg/e2e/h2g";
/// The guest's queryable, which this side queries.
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
const REPLY_OK_PAYLOAD: &str = "reply-ok-from-the-host";
const REPLY_ERR_PAYLOAD: &str = "reply-err-from-the-host";
const H2G_PAYLOAD: &str = "put-from-the-host";
const H2G_ATTACHMENT: &str = "host-attachment";
const REOPEN_PAYLOAD: &str = "put-after-reopen";

/// The size of the fragmented payload, and the prime step of its pattern.
const FRAGMENT_LEN: usize = 4 * 1024 * 1024;
const FRAGMENT_PERIOD: usize = 251;

/// The names of the priorities the guest's `qos` case puts under, in the order
/// it runs them. Each is put twice, batched and expressed.
const PRIORITIES: &[&str] = &[
    "realtime",
    "interactive_high",
    "interactive_low",
    "data_high",
    "data",
    "data_low",
    "background",
];

/// Every case, in the order the guest runs them. The guest's copy of this list
/// decides what runs; this copy decides what is asserted.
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

/// How long any single exchange may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the two ends may take to see each other's declarations.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// How often the readiness poll asks again.
const HANDSHAKE_INTERVAL: Duration = Duration::from_millis(200);
/// How long the whole matrix may take once both ends are ready.
pub const MATRIX_TIMEOUT: Duration = Duration::from_secs(600);
/// How long a sample published before the guest finished may still be in
/// flight afterwards. Puts at a priority below `Data` may lag the report that
/// followed them, because a lower-priority channel may be drained later.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the settling check looks again.
const SETTLE_INTERVAL: Duration = Duration::from_millis(200);

/// One sample as it reached this side.
struct Record {
    key: String,
    kind: SampleKind,
    payload: Vec<u8>,
    encoding: String,
    attachment: Option<String>,
}

impl Record {
    fn of(sample: &Sample) -> Record {
        Record {
            key: sample.key_expr().to_string(),
            kind: sample.kind(),
            payload: sample.payload().to_bytes().into_owned(),
            encoding: sample.encoding().to_string(),
            attachment: sample.attachment().map(lossy),
        }
    }

    /// The payload as text, for the small payloads this side compares.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.payload).into_owned()
    }
}

/// A payload as text, whatever it holds. Only used for reporting and for
/// payloads the protocol says are text.
fn lossy(payload: &ZBytes) -> String {
    String::from_utf8_lossy(&payload.to_bytes()).into_owned()
}

/// What the guest published, what this side performed, and the handles that
/// keep the declarations alive.
pub struct Host {
    session: Session,
    /// Every sample under `rec/**` and `narrow/**`, in arrival order.
    records: Arc<Mutex<Vec<Record>>>,
    /// The keys the narrow subscriber saw, which is the wildcard case.
    narrow: Arc<Mutex<Vec<String>>>,
    /// Liveliness tokens appearing and disappearing.
    liveliness: Arc<Mutex<Vec<(String, SampleKind)>>>,
    /// The guest's verdict per case.
    reports: Arc<Mutex<HashMap<String, String>>>,
    /// This side's verdict for the cases it performs half of.
    verdicts: Arc<Mutex<HashMap<String, Result<(), String>>>>,
    /// The case count the guest sent when it finished.
    done: Arc<Mutex<Option<String>>>,
    /// Undeclared when this is dropped, which is what the guest's liveliness
    /// query expects to find.
    _token: LivelinessToken,
}

/// Declares everything the guest talks to, `ready/host` last.
pub async fn declare(session: Session) -> Result<Host, String> {
    let records = Arc::new(Mutex::new(Vec::new()));
    let narrow = Arc::new(Mutex::new(Vec::new()));
    let liveliness = Arc::new(Mutex::new(Vec::new()));
    let reports = Arc::new(Mutex::new(HashMap::new()));
    let verdicts = Arc::new(Mutex::new(HashMap::new()));
    let done = Arc::new(Mutex::new(None));

    // The recorders. A callback subscriber running in the background lives as
    // long as the session, so nothing here has to be held afterwards.
    for key in [format!("{}/**", REC), format!("{}/**", NARROW)] {
        let seen = records.clone();
        session
            .declare_subscriber(key.clone())
            .callback(move |sample| seen.lock().expect("poisoned").push(Record::of(&sample)))
            .background()
            .await
            .map_err(|err| format!("declare the recorder on {}: {}", key, err))?;
    }

    // The narrow subscriber of the wildcard case: `*` covers one chunk, so this
    // must see `narrow/a/one` and not `narrow/a/one/two`.
    let seen = narrow.clone();
    session
        .declare_subscriber(format!("{}/*/*", NARROW))
        .callback(move |sample| {
            seen.lock().expect("poisoned").push(sample.key_expr().to_string())
        })
        .background()
        .await
        .map_err(|err| format!("declare the narrow subscriber: {}", err))?;

    // The guest's verdicts, and its word that the matrix is over.
    let heard = reports.clone();
    session
        .declare_subscriber(format!("{}/**", REPORT))
        .callback(move |sample| {
            let case = sample
                .key_expr()
                .as_str()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            heard.lock().expect("poisoned").insert(case, lossy(sample.payload()));
        })
        .background()
        .await
        .map_err(|err| format!("declare the report subscriber: {}", err))?;
    let finished = done.clone();
    session
        .declare_subscriber(DONE)
        .callback(move |sample| {
            *finished.lock().expect("poisoned") = Some(lossy(sample.payload()));
        })
        .background()
        .await
        .map_err(|err| format!("declare the done subscriber: {}", err))?;

    // The queryables. Each answers for as long as the session lives; the task
    // owns the handle, so dropping it here would undeclare it.
    declare_replier(&session, format!("{}/ok", Q), Reply::Ok).await?;
    declare_replier(&session, format!("{}/err", Q), Reply::Err).await?;
    declare_replier(&session, format!("{}/del", Q), Reply::Del).await?;
    declare_replier(&session, format!("{}/echo", Q), Reply::Echo).await?;
    // Two queryables on one key, so that an unconsolidated query sees two
    // replies and a consolidated one sees a single reply on that key.
    declare_replier(&session, format!("{}/multi", Q), Reply::Ok).await?;
    declare_replier(&session, format!("{}/multi", Q), Reply::Ok).await?;
    // Complete, so that it answers a query on its own and the guest's
    // monotonic case has exactly one reply to consolidate.
    declare_complete_replier(&session, format!("{}/single", Q), Reply::Ok).await?;

    // The liveliness token the guest's liveliness query expects to find, and
    // the subscriber that watches the guest's own token come and go. History
    // is on so that a token declared before this subscriber is still reported.
    let token = session
        .liveliness()
        .declare_token(LIVE_HOST)
        .await
        .map_err(|err| format!("declare the liveliness token: {}", err))?;
    let live = liveliness.clone();
    session
        .liveliness()
        .declare_subscriber(LIVE_ALL)
        .history(true)
        .callback(move |sample| {
            live.lock()
                .expect("poisoned")
                .push((sample.key_expr().to_string(), sample.kind()));
        })
        .background()
        .await
        .map_err(|err| format!("declare the liveliness subscriber: {}", err))?;

    // The half of the host-to-guest cases that starts here. The guest asks for
    // each one on `ctl` and then waits on its own subscriber or queryable.
    let control = session
        .declare_subscriber(format!("{}/**", CTL))
        .await
        .map_err(|err| format!("declare the control subscriber: {}", err))?;
    let control_session = session.clone();
    let control_verdicts = verdicts.clone();
    tokio::spawn(async move {
        while let Ok(sample) = control.recv_async().await {
            let case = sample
                .key_expr()
                .as_str()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            let verdict = perform(&control_session, &case).await;
            control_verdicts.lock().expect("poisoned").insert(case, verdict);
        }
    });

    // Last, so that a reply to it tells the guest everything above exists.
    let ready = session
        .declare_queryable(READY_HOST)
        .await
        .map_err(|err| format!("declare {}: {}", READY_HOST, err))?;
    tokio::spawn(async move {
        while let Ok(query) = ready.recv_async().await {
            let _ = query.reply(READY_HOST, "ready").await;
        }
    });

    Ok(Host { session, records, narrow, liveliness, reports, verdicts, done, _token: token })
}

/// What a queryable answers with.
#[derive(Clone, Copy)]
enum Reply {
    /// A value.
    Ok,
    /// An error, which travels as a response of its own kind.
    Err,
    /// A sample whose kind is `Delete`.
    Del,
    /// The query's own parameters, payload and attachment, so that the guest
    /// can check the request framing survived the crossing.
    Echo,
}

/// Declares a queryable that answers every query the `reply` way.
async fn declare_replier(session: &Session, key: String, reply: Reply) -> Result<(), String> {
    let queryable = session
        .declare_queryable(key.clone())
        .await
        .map_err(|err| format!("declare {}: {}", key, err))?;
    tokio::spawn(async move {
        while let Ok(query) = queryable.recv_async().await {
            let _ = answer(&query, &key, reply).await;
        }
    });
    Ok(())
}

/// The same, for a queryable that declares itself complete.
async fn declare_complete_replier(
    session: &Session,
    key: String,
    reply: Reply,
) -> Result<(), String> {
    let queryable = session
        .declare_queryable(key.clone())
        .complete(true)
        .await
        .map_err(|err| format!("declare {}: {}", key, err))?;
    tokio::spawn(async move {
        while let Ok(query) = queryable.recv_async().await {
            let _ = answer(&query, &key, reply).await;
        }
    });
    Ok(())
}

/// Answers one query.
async fn answer(
    query: &zenoh::query::Query,
    key: &str,
    reply: Reply,
) -> Result<(), zenoh::Error> {
    match reply {
        Reply::Ok => query.reply(key, REPLY_OK_PAYLOAD).await,
        Reply::Err => query.reply_err(REPLY_ERR_PAYLOAD).await,
        Reply::Del => query.reply_del(key).await,
        Reply::Echo => {
            let payload = query.payload().map(lossy).unwrap_or_default();
            let attachment = query.attachment().map(lossy).unwrap_or_default();
            let echoed =
                format!("{}|{}|{}", query.parameters().as_str(), payload, attachment);
            query.reply(key, echoed).await
        }
    }
}

/// Performs this side's half of one host-to-guest case.
async fn perform(session: &Session, case: &str) -> Result<(), String> {
    match case {
        "host_to_guest_put" => step(
            "the put to the guest",
            session
                .put(format!("{}/put", H2G), H2G_PAYLOAD)
                .encoding(Encoding::TEXT_PLAIN)
                .attachment(H2G_ATTACHMENT)
                .congestion_control(CongestionControl::Block)
                .into_future(),
        )
        .await?
        .map_err(|err| format!("put to the guest: {}", err)),
        "host_to_guest_delete" => step(
            "the delete to the guest",
            session
                .delete(format!("{}/del", H2G))
                .congestion_control(CongestionControl::Block)
                .into_future(),
        )
        .await?
        .map_err(|err| format!("delete to the guest: {}", err)),
        "host_to_guest_query" => query_the_guest(session).await,
        other => Err(format!("the guest asked for an unknown case: {}", other)),
    }
}

/// Asks the guest's queryable for one reply of each kind and checks all three.
async fn query_the_guest(session: &Session) -> Result<(), String> {
    for kind in ["ok", "err", "del"] {
        let replies = step(
            "the query to the guest",
            session
                .get(format!("{}?reply={}", G2H_QUERY, kind))
                .timeout(STEP_TIMEOUT)
                .into_future(),
        )
        .await?
        .map_err(|err| format!("query the guest for {}: {}", kind, err))?;

        let reply = step("the guest's reply", replies.recv_async())
            .await?
            .map_err(|err| format!("the guest did not reply to {}: {}", kind, err))?;
        match (kind, reply.result()) {
            ("ok", Ok(sample)) => {
                let payload = lossy(sample.payload());
                if payload != REPLY_OK_PAYLOAD {
                    return Err(format!(
                        "the guest replied {:?}, expected {:?}",
                        payload, REPLY_OK_PAYLOAD
                    ));
                }
            }
            ("err", Err(err)) => {
                let payload = lossy(err.payload());
                if payload != REPLY_ERR_PAYLOAD {
                    return Err(format!(
                        "the guest's error is {:?}, expected {:?}",
                        payload, REPLY_ERR_PAYLOAD
                    ));
                }
            }
            ("del", Ok(sample)) => {
                if sample.kind() != SampleKind::Delete {
                    return Err(format!(
                        "the guest's reply kind is {:?}, expected Delete",
                        sample.kind()
                    ));
                }
            }
            (kind, Ok(sample)) => {
                return Err(format!(
                    "the guest answered {} with a sample: {:?}",
                    kind,
                    lossy(sample.payload())
                ))
            }
            (kind, Err(err)) => {
                return Err(format!(
                    "the guest answered {} with an error: {:?}",
                    kind,
                    lossy(err.payload())
                ))
            }
        }
    }
    Ok(())
}

/// What the guest says when the matrix is over.
pub fn matrix_done() -> String {
    CASES.len().to_string()
}

/// What the guest says when a burst of `count` samples is over.
pub fn burst_done(count: usize) -> String {
    format!("burst:{}", count)
}

/// Awaits `fut`, failing if it takes longer than a step.
async fn step<T>(what: &str, fut: impl std::future::Future<Output = T>) -> Result<T, String> {
    tokio::time::timeout(STEP_TIMEOUT, fut)
        .await
        .map_err(|_| format!("{} did not finish in {:?}", what, STEP_TIMEOUT))
}

impl Host {
    /// Waits until the guest's `ready` queryable answers, which proves every
    /// declaration it made before that queryable has been processed here.
    pub async fn wait_for_guest(&self) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            let replies = self
                .session
                .get(READY_GUEST)
                .timeout(HANDSHAKE_INTERVAL)
                .await
                .map_err(|err| format!("query {}: {}", READY_GUEST, err))?;
            if replies.recv_async().await.is_ok() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "{} never answered in {:?}",
                    READY_GUEST, HANDSHAKE_TIMEOUT
                ));
            }
            tokio::time::sleep(HANDSHAKE_INTERVAL).await;
        }
    }

    /// Waits for the guest to say it is done and to say the expected thing,
    /// then forgets it was said, so that a second run in the same guest waits
    /// for its own word rather than seeing the first one.
    pub async fn wait_until_done(&self, expected: &str) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + MATRIX_TIMEOUT;
        loop {
            let said = self.done.lock().expect("poisoned").clone();
            match said {
                Some(said) if said == expected => {
                    *self.done.lock().expect("poisoned") = None;
                    return Ok(());
                }
                Some(said) => {
                    *self.done.lock().expect("poisoned") = None;
                    return Err(format!(
                        "the guest finished with {:?}, expected {:?}",
                        said, expected
                    ));
                }
                None => {}
            }
            if tokio::time::Instant::now() >= deadline {
                let reported = self.reports.lock().expect("poisoned").len();
                return Err(format!(
                    "the guest never said {:?} in {:?}; {} case(s) reported",
                    expected, MATRIX_TIMEOUT, reported
                ));
            }
            tokio::time::sleep(SETTLE_INTERVAL).await;
        }
    }

    /// What is wrong with the burst of `count` samples, if anything. Every
    /// sample was published on one key from one session at one priority, so
    /// the whole sequence must be here, once each and in order.
    pub fn burst_failures(&self, count: usize) -> Vec<String> {
        let seen = self.payloads(&format!("{}/burst", REC));
        if seen.len() != count {
            return vec![format!("{} of {} burst samples arrived", seen.len(), count)];
        }
        let mut failures = Vec::new();
        for (sequence, payload) in seen.iter().enumerate() {
            let expected = format!("{:08}", sequence);
            if *payload != expected {
                failures.push(format!(
                    "burst sample {} is {:?}, expected {:?}",
                    sequence, payload, expected
                ));
                // One line is enough to say the sequence broke; the rest
                // would repeat it for every sample after the break.
                break;
            }
        }
        failures
    }

    /// Forgets the burst samples, so that the next burst in the same guest is
    /// counted on its own.
    pub fn forget_burst(&self) {
        let key = format!("{}/burst", REC);
        self.records.lock().expect("poisoned").retain(|record| record.key != key);
    }

    /// Waits until every case's evidence has arrived, or until it is clear it
    /// will not. A put below `Priority::Data` travels a channel of its own, so
    /// it may still be in flight when the guest's report overtakes it; this
    /// waits for that, and for nothing else.
    pub async fn settle(&self, cases: &[&str]) {
        let deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
        while !self.failures(cases).is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(SETTLE_INTERVAL).await;
        }
    }

    /// Every case that is not green, with the reason. An empty result is a
    /// passing matrix.
    pub fn failures(&self, cases: &[&str]) -> Vec<String> {
        let mut failures = Vec::new();
        for case in cases {
            // The guest's own half.
            match self.reports.lock().expect("poisoned").get(*case) {
                Some(report) if report == "pass" => {}
                Some(report) => failures.push(format!("{}: the guest said {}", case, report)),
                None => failures.push(format!("{}: the guest reported nothing", case)),
            }
            // This side's half.
            if let Err(err) = self.check(case) {
                failures.push(format!("{}: {}", case, err));
            }
        }
        failures
    }

    /// What this side can say about one case, from what reached it.
    fn check(&self, case: &str) -> Result<(), String> {
        match case {
            "session_put" => {
                self.one(&format!("{}/session_put", REC), SampleKind::Put, PUT_PAYLOAD)
            }
            "publisher_put" => {
                let key = format!("{}/publisher_put", REC);
                let seen = self.payloads(&key);
                if seen != vec![PUBLISHER_PAYLOAD_ONE, PUBLISHER_PAYLOAD_TWO] {
                    return Err(format!(
                        "the publisher's samples arrived as {:?}",
                        seen
                    ));
                }
                Ok(())
            }
            "delete" => {
                let key = format!("{}/delete", REC);
                let kinds = self.kinds(&key);
                if kinds != vec![SampleKind::Put, SampleKind::Delete] {
                    return Err(format!("{} saw {:?}, expected a put then a delete", key, kinds));
                }
                Ok(())
            }
            "encoding_attachment" => {
                let key = format!("{}/rich", REC);
                let records = self.records.lock().expect("poisoned");
                let record = records
                    .iter()
                    .find(|record| record.key == key)
                    .ok_or_else(|| format!("nothing arrived on {}", key))?;
                if record.text() != RICH_PAYLOAD {
                    return Err(format!("the payload is {:?}", record.text()));
                }
                let expected = Encoding::APPLICATION_JSON.to_string();
                if record.encoding != expected {
                    return Err(format!(
                        "the encoding is {:?}, expected {:?}",
                        record.encoding, expected
                    ));
                }
                match &record.attachment {
                    Some(attachment) if attachment == RICH_ATTACHMENT => Ok(()),
                    Some(attachment) => {
                        Err(format!("the attachment is {:?}", attachment))
                    }
                    None => Err("the sample carried no attachment".to_string()),
                }
            }
            "wildcard" => {
                let one = format!("{}/a/one", NARROW);
                let two = format!("{}/a/one/two", NARROW);
                for key in [&one, &two] {
                    if self.payloads(key).is_empty() {
                        return Err(format!("nothing arrived on {}", key));
                    }
                }
                let narrow = self.narrow.lock().expect("poisoned").clone();
                if narrow != vec![one.clone()] {
                    return Err(format!(
                        "the one-chunk subscriber saw {:?}, expected only {}",
                        narrow, one
                    ));
                }
                Ok(())
            }
            "fragment" => {
                let key = format!("{}/fragment", REC);
                let records = self.records.lock().expect("poisoned");
                let record = records
                    .iter()
                    .find(|record| record.key == key)
                    .ok_or_else(|| format!("nothing arrived on {}", key))?;
                if record.payload.len() != FRAGMENT_LEN {
                    return Err(format!(
                        "the fragmented payload is {} bytes, expected {}",
                        record.payload.len(),
                        FRAGMENT_LEN
                    ));
                }
                match record
                    .payload
                    .iter()
                    .enumerate()
                    .find(|(i, byte)| **byte != (i % FRAGMENT_PERIOD) as u8)
                {
                    Some((i, byte)) => Err(format!(
                        "byte {} of the fragmented payload is {}, expected {}",
                        i,
                        byte,
                        (i % FRAGMENT_PERIOD) as u8
                    )),
                    None => Ok(()),
                }
            }
            "qos" => {
                for name in PRIORITIES {
                    for express in [false, true] {
                        let key = format!("{}/qos/{}/{}", REC, name, express);
                        let seen = self.payloads(&key);
                        if seen != vec![name.to_string()] {
                            return Err(format!("{} saw {:?}", key, seen));
                        }
                    }
                }
                Ok(())
            }
            "liveliness" => {
                let seen = self.liveliness.lock().expect("poisoned").clone();
                let guest: Vec<SampleKind> = seen
                    .iter()
                    .filter(|(key, _)| key == LIVE_GUEST)
                    .map(|(_, kind)| *kind)
                    .collect();
                if guest != vec![SampleKind::Put, SampleKind::Delete] {
                    return Err(format!(
                        "the guest's token was seen as {:?}, expected it to appear and go",
                        guest
                    ));
                }
                Ok(())
            }
            "host_to_guest_put" | "host_to_guest_delete" | "host_to_guest_query" => {
                match self.verdicts.lock().expect("poisoned").get(case) {
                    Some(Ok(())) => Ok(()),
                    Some(Err(err)) => Err(err.clone()),
                    None => Err("this side was never asked to run it".to_string()),
                }
            }
            "reopen" => self.one(&format!("{}/reopen", REC), SampleKind::Put, REOPEN_PAYLOAD),
            // The query cases are asserted by the guest, which is the end that
            // sees the replies; the queryables answering them are this side's
            // whole half, and a wrong answer fails the guest's report.
            "get_ok" | "get_err" | "get_del" | "get_payload_params" | "consolidation_none"
            | "consolidation_latest" | "consolidation_monotonic" | "querier" => Ok(()),
            other => Err(format!("no such case: {}", other)),
        }
    }

    /// Checks that exactly one sample arrived on `key`, with `kind` and
    /// `payload`.
    fn one(&self, key: &str, kind: SampleKind, payload: &str) -> Result<(), String> {
        let records = self.records.lock().expect("poisoned");
        let seen: Vec<&Record> = records.iter().filter(|record| record.key == key).collect();
        match seen.as_slice() {
            [record] if record.kind == kind && record.text() == payload => Ok(()),
            [record] => Err(format!(
                "{} arrived as {:?} {:?}, expected {:?} {:?}",
                key,
                record.kind,
                record.text(),
                kind,
                payload
            )),
            [] => Err(format!("nothing arrived on {}", key)),
            more => Err(format!("{} samples arrived on {}, expected one", more.len(), key)),
        }
    }

    /// The payloads seen on `key`, in arrival order.
    fn payloads(&self, key: &str) -> Vec<String> {
        self.records
            .lock()
            .expect("poisoned")
            .iter()
            .filter(|record| record.key == key)
            .map(|record| record.text())
            .collect()
    }

    /// The sample kinds seen on `key`, in arrival order.
    fn kinds(&self, key: &str) -> Vec<SampleKind> {
        self.records
            .lock()
            .expect("poisoned")
            .iter()
            .filter(|record| record.key == key)
            .map(|record| record.kind)
            .collect()
    }
}
