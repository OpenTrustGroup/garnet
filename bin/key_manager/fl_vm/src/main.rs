// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One VM of encrypted federated learning, run inside a Linux guest.
//!
//! Two guests run this, one per role, and talk over zenoh through the host.
//! Training runs for `--rounds` rounds, and each is also a Key Manager round
//! with a key of its own:
//!
//! 1. The aggregator opens a round with the Key Manager and both VMs call
//!    `provision_key` for it, so each holds the same round key. That is the
//!    only time either talks to the Key Manager: the data below never passes
//!    through it.
//! 2. The aggregator encrypts the global model with the round key and
//!    publishes it.
//! 3. The edge decrypts it, reports its loss on the edge's local data, trains
//!    from it on that data, and publishes the encrypted result.
//! 4. The aggregator decrypts that and combines it into the next global model
//!    (FedAvg); then it closes the round, which destroys the round key.
//!
//! In the last round the aggregator also sends the final global model, which
//! the edge loads and acknowledges before the round closes.
//!
//! The model is behind the [`fl_model::Model`] trait and travels as an
//! opaque blob; the default is a tiny LoRA adapter (see
//! //garnet/lib/rust/crates/fl_model). Keys come only
//! from the Key Manager, wrapped to this VM, and the bus only ever carries
//! ciphertext.
//!
//! Each VM's identity is a disk the host attaches, /dev/vdb, holding that VM's
//! own private key and the Key Manager's public key (see
//! //garnet/bin/key_manager/keygen/main.rs). It is never sent over the bus.
//!
//! Output is plain lines on stdout prefixed `fl-vm:`; the host test drives this
//! through the guest console and matches on them.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argh::FromArgs;
use key_manager::{
    Answer, Operation, PendingRequest, RoundId, RoundKey, VmClient, VmId, KEY_EXPR,
};
use p256::ecdsa::{SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use zenoh::Wait;

use fl_model::Model;
use zenoh::handlers::RingChannel;
use zenoh::qos::CongestionControl;

/// The host end of a vsock connection is always CID 2 from inside the guest.
const HOST_CID: u32 = 2;

/// The port the host's zenoh router listens on for guests.
const DEFAULT_PORT: u32 = 7447;

/// The policy purpose the round is opened for; see
/// //garnet/bin/key_manager/policy.json.
const PURPOSE: &str = "fl-update";

/// Where the aggregator answers with the open round's id, in hex.
const ROUND_KEY_EXPR: &str = "otg/fl/round";
/// Where an edge publishes its encrypted update, under its own VM name.
const DELTA_KEY_EXPR: &str = "otg/fl/delta";
/// Where the aggregator publishes the encrypted global model.
const GLOBAL_KEY_EXPR: &str = "otg/fl/global";
/// Where an edge says it has the final model, under its own VM name.
const DONE_KEY_EXPR: &str = "otg/fl/done";

/// Training rounds, unless `--rounds` says otherwise. Both roles must agree.
const DEFAULT_ROUNDS: u32 = 3;
/// How many samples a subscription keeps. Anyone may publish on the keys the
/// VMs subscribe to, and zenoh's default queue blocks the whole session once
/// it is full, so each subscription keeps only the newest samples instead.
const SUBSCRIPTION_DEPTH: usize = 64;
/// How often the aggregator publishes the global model again until the edge
/// answers. A subscription keeps no history, so an edge that subscribes late
/// gets the next copy.
const REPUBLISH: Duration = Duration::from_secs(2);

/// Ciphertext frames: version, round id, AES-GCM nonce, ciphertext.
const FRAME_VERSION: u8 = 1;
const AAD_CONTEXT: &[u8] = b"otg-fl/v1";

/// A string every plaintext update carries, so the host can check that none
/// ever crossed the bus in the clear.
const CANARY: &str = "SDT41-PLAINTEXT-CANARY";

/// Long enough for both guests to boot and find each other under TCG.
const TIMEOUT: Duration = Duration::from_secs(180);
/// How long the session keeps trying to reach the host router.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
/// How long one zenoh query waits for its replies.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(FromArgs)]
/// Take part in encrypted federated learning.
struct Args {
    /// the role to play: edge or aggregator
    #[argh(option)]
    role: String,

    /// the model to train
    #[argh(option, default = "String::from(fl_model::lora::NAME)")]
    model: String,

    /// the training rounds, the same for both roles
    #[argh(option, default = "DEFAULT_ROUNDS")]
    rounds: u32,

    /// the host vsock port to connect to
    #[argh(option, default = "DEFAULT_PORT")]
    port: u32,

    /// the identity disk
    #[argh(option, default = "String::from(\"/dev/vdb\")")]
    identity: String,
}

/// An edge's trained parameters, before encryption.
#[derive(Serialize, Deserialize)]
struct Update {
    canary: String,
    model: String,
    samples: u32,
    params: Vec<u8>,
}

/// The global model as the aggregator sends it, before encryption. `last`
/// marks the final model, sent after the last round's update.
#[derive(Serialize, Deserialize)]
struct Global {
    canary: String,
    model: String,
    round: u32,
    last: bool,
    params: Vec<u8>,
}

/// This VM's identity disk: a JSON object padded with zero bytes.
#[derive(Deserialize)]
struct Identity {
    vm_id: String,
    identity: Vec<u8>,
    key_manager: Vec<u8>,
}

macro_rules! say {
    ($($arg:tt)*) => { println!("fl-vm: {}", format!($($arg)*)) };
}

fn fail(what: impl std::fmt::Display) -> ! {
    say!("FAILED: {}", what);
    std::process::exit(1);
}

/// Reads this VM's name and its client from the identity disk.
fn read_identity(path: &str) -> (String, VmClient) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| fail(format!("read {}: {}", path, e)));
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let id: Identity = serde_json::from_slice(&bytes[..end])
        .unwrap_or_else(|e| fail(format!("{} is not an identity: {}", path, e)));
    let key = SigningKey::from_slice(&id.identity)
        .unwrap_or_else(|_| fail("the identity is not a P-256 private key"));
    let key_manager = VerifyingKey::from_sec1_bytes(&id.key_manager)
        .unwrap_or_else(|_| fail("the Key Manager key is not a P-256 public key"));
    (id.vm_id.clone(), VmClient::new(VmId(id.vm_id), key, key_manager))
}

fn config(port: u32) -> zenoh::Config {
    let mut config = zenoh::Config::default();
    let mut set = |key: &str, value: &str| {
        config.insert_json5(key, value).unwrap_or_else(|e| fail(format!("set {}: {}", key, e)))
    };
    set("mode", "\"client\"");
    set("connect/endpoints", &format!("[\"vsock/{}:{}\"]", HOST_CID, port));
    // A client gives up after one failed attempt by default. Keep trying, with
    // the default 1 to 4 second backoff: the host router can be slow to answer
    // or not up yet, and with two guests dialing at once under emulation the
    // host can take longer than the guest kernel's two-second vsock connect
    // timeout to accept.
    set("connect/timeout_ms", &CONNECT_TIMEOUT.as_millis().to_string());
    set("scouting/multicast/enabled", "false");
    set("scouting/gossip/enabled", "false");
    config
}

/// Sends one request to the Key Manager and returns the first reply that
/// verifies. Any peer can answer on its key expression, so every reply is
/// tried; `None` means no reply verified.
async fn ask(session: &zenoh::Session, pending: &PendingRequest, request: Vec<u8>) -> Option<Answer> {
    let replies = session
        .get(KEY_EXPR)
        .payload(request)
        .timeout(QUERY_TIMEOUT)
        .await
        .unwrap_or_else(|e| fail(format!("query the Key Manager: {}", e)));
    while let Ok(reply) = replies.recv_async().await {
        if let Ok(sample) = reply.result() {
            if let Ok(answer) = pending.finish(&sample.payload().to_bytes()) {
                return Some(answer);
            }
        }
    }
    None
}

/// Spends a fresh challenge on `op`, waiting for the Key Manager to answer.
async fn call(session: &zenoh::Session, client: &VmClient, op: Operation) -> Answer {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let challenge = loop {
        let (pending, request) = client.challenge_request();
        match ask(session, &pending, request).await {
            Some(Answer::Challenge(challenge)) => break challenge,
            Some(other) => fail(format!("a challenge request answered {:?}", other)),
            None if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_secs(1)).await
            }
            None => fail("the Key Manager never answered"),
        }
    };
    let (pending, request) = client.request(challenge, op);
    ask(session, &pending, request).await.unwrap_or_else(|| fail("the Key Manager stopped answering"))
}

async fn provision(session: &zenoh::Session, client: &VmClient, round_id: RoundId) -> RoundKey {
    match call(session, client, Operation::ProvisionKey { round_id }).await {
        Answer::Key(id, key) if id == round_id => key,
        other => fail(format!("provision_key answered {:?}", other)),
    }
}

fn aad(kind: &str, round_id: &RoundId, sender: &str) -> Vec<u8> {
    [AAD_CONTEXT, b"/", kind.as_bytes(), b"/", &round_id.0[..], b"/", sender.as_bytes()].concat()
}

/// Encrypts `plaintext` under the round key, bound to the round, to what it is
/// and to the sender it names, and frames it for the bus.
///
/// The round key is shared by every VM in the round, so the sender in the
/// associated data is a label, not proof of origin: any key holder can seal a
/// frame naming any sender. It stops a party without the key, such as a relay,
/// from relabeling a frame or moving it to another round or kind.
fn seal(key: &RoundKey, round_id: &RoundId, kind: &str, sender: &str, plaintext: &[u8]) -> Vec<u8> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key.as_bytes()));
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let aad = aad(kind, round_id, sender);
    let ciphertext = cipher
        .encrypt(&nonce, Payload { msg: plaintext, aad: &aad })
        .unwrap_or_else(|_| fail("AES-GCM encryption failed"));
    [&[FRAME_VERSION][..], &round_id.0[..], &nonce[..], &ciphertext[..]].concat()
}

/// Reverses [`seal`], refusing a frame for another round, of another kind or
/// naming another sender.
fn open(
    key: &RoundKey,
    round_id: &RoundId,
    kind: &str,
    sender: &str,
    frame: &[u8],
) -> Result<Vec<u8>, String> {
    if frame.len() < 1 + 16 + 12 || frame[0] != FRAME_VERSION {
        return Err("malformed".to_string());
    }
    if frame[1..17] != round_id.0 {
        return Err("for another round".to_string());
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key.as_bytes()));
    let aad = aad(kind, round_id, sender);
    cipher
        .decrypt(Nonce::from_slice(&frame[17..29]), Payload { msg: &frame[29..], aad: &aad })
        .map_err(|_| "does not decrypt".to_string())
}

/// Waits for the first frame from `recv` that opens and parses, and returns it
/// with the sender its key expression names. The bus is untrusted and anyone
/// may publish on it, so a frame that does not open or parse is reported and
/// skipped rather than ending the round; only the deadline does that.
/// `sender_of` gives the sender a frame on a key expression must name, or
/// `None` if no frame belongs there.
async fn next_frame<T, E, Fut>(
    role: &str,
    kind: &str,
    key: &RoundKey,
    round_id: &RoundId,
    mut recv: impl FnMut() -> Fut,
    sender_of: impl Fn(&str) -> Option<String>,
    parse: impl Fn(&[u8]) -> Result<T, String>,
) -> (String, T)
where
    E: std::fmt::Display,
    Fut: std::future::Future<Output = Result<zenoh::sample::Sample, E>>,
{
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let sample = match tokio::time::timeout(remaining, recv()).await {
            Ok(Ok(sample)) => sample,
            Ok(Err(e)) => fail(format!("the {} subscription ended: {}", kind, e)),
            Err(_) => fail(format!("no {} frame that opens arrived", kind)),
        };
        let key_expr = sample.key_expr().as_str().to_string();
        let opened = sender_of(&key_expr)
            .ok_or_else(|| "not a sender's key".to_string())
            .and_then(|sender| {
                let plaintext = open(key, round_id, kind, &sender, &sample.payload().to_bytes())?;
                Ok((sender, parse(&plaintext)?))
            });
        match opened {
            Ok(frame) => return frame,
            Err(why) => say!("{}: ignored a {} frame on {}: {}", role, kind, key_expr, why),
        }
    }
}

/// The VM name a key expression ends in, as in `otg/fl/delta/<vm>`.
fn last_segment(key_expr: &str) -> Option<String> {
    key_expr.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_string)
}

fn parse_round_id(text: &str) -> Option<RoundId> {
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(RoundId(id))
}

/// Waits for `until` while publishing `frame` as the global model every
/// [`REPUBLISH`], so an edge that subscribes after a copy went by gets the
/// next one.
async fn while_publishing<T>(
    session: &zenoh::Session,
    frame: Vec<u8>,
    until: impl std::future::Future<Output = T>,
) -> T {
    tokio::pin!(until);
    loop {
        session
            .put(GLOBAL_KEY_EXPR, frame.clone())
            .await
            .unwrap_or_else(|e| fail(format!("publish the global model: {}", e)));
        tokio::select! {
            result = &mut until => return result,
            _ = tokio::time::sleep(REPUBLISH) => {}
        }
    }
}

fn seal_global(
    key: &RoundKey,
    round_id: &RoundId,
    me: &str,
    model: &dyn Model,
    round: u32,
    last: bool,
    params: &[u8],
) -> Vec<u8> {
    let global = Global {
        canary: CANARY.to_string(),
        model: model.name().to_string(),
        round,
        last,
        params: params.to_vec(),
    };
    let plaintext = serde_json::to_vec(&global).expect("a model always serializes");
    seal(key, round_id, "global", me, &plaintext)
}

async fn aggregator(
    session: zenoh::Session,
    me: String,
    client: VmClient,
    model: Box<dyn Model>,
    rounds: u32,
) {
    // Subscribe before anyone can learn a round id, so no update is missed.
    // Frames left over from an earlier round do not open under a later
    // round's key and are skipped.
    let deltas = session
        .declare_subscriber(format!("{}/*", DELTA_KEY_EXPR))
        .with(RingChannel::new(SUBSCRIPTION_DEPTH))
        .await
        .unwrap_or_else(|e| fail(format!("subscribe to updates: {}", e)));
    // Answers with the round currently open, or nothing between rounds.
    let open = Arc::new(Mutex::new(None::<String>));
    let answer = open.clone();
    let _round = session
        .declare_queryable(ROUND_KEY_EXPR)
        .callback(move |query| {
            // Take the id and let the lock go before replying.
            let current = answer.lock().unwrap().clone();
            if let Some(round_hex) = current {
                let _ = query.reply(ROUND_KEY_EXPR, round_hex).wait();
            }
        })
        .await
        .unwrap_or_else(|e| fail(format!("declare the round queryable: {}", e)));

    let mut global = model.initial().unwrap_or_else(|e| fail(format!("initial model: {}", e)));
    for round in 1..=rounds {
        let round_id =
            match call(&session, &client, Operation::OpenRound { purpose: PURPOSE.into() }).await {
                Answer::RoundOpened(id) => id,
                other => fail(format!("open_round answered {:?}", other)),
            };
        let key = provision(&session, &client, round_id).await;
        *open.lock().unwrap() = Some(round_id.to_string());
        say!("aggregator: round {} open as {}, round key provisioned", round, round_id);

        let frame = seal_global(&key, &round_id, &me, &*model, round, false, &global);
        let name = model.name();
        let (sender, update) = while_publishing(
            &session,
            frame,
            next_frame(
                "aggregator",
                "delta",
                &key,
                &round_id,
                || deltas.recv_async(),
                last_segment,
                |plaintext| {
                    let update: Update =
                        serde_json::from_slice(plaintext).map_err(|e| e.to_string())?;
                    if update.model != name {
                        return Err(format!("an update of model {}", update.model));
                    }
                    if update.samples == 0 {
                        return Err("an update of no samples".to_string());
                    }
                    model.check(&update.params)?;
                    Ok(update)
                },
            ),
        )
        .await;
        say!(
            "aggregator: round {}: decrypted the update from {} ({} samples)",
            round,
            sender,
            update.samples
        );
        global = model
            .aggregate(&global, &[(update.params, update.samples)])
            .unwrap_or_else(|e| fail(format!("aggregate: {}", e)));

        if round == rounds {
            // Subscribed only now, so that nothing piles up on it in the
            // earlier rounds. Sealed like everything else, so no peer without
            // the round key can end the round early.
            let done = session
                .declare_subscriber(format!("{}/*", DONE_KEY_EXPR))
                .with(RingChannel::new(SUBSCRIPTION_DEPTH))
                .await
                .unwrap_or_else(|e| fail(format!("subscribe to acknowledgements: {}", e)));
            let frame = seal_global(&key, &round_id, &me, &*model, round, true, &global);
            while_publishing(
                &session,
                frame,
                next_frame(
                    "aggregator",
                    "done",
                    &key,
                    &round_id,
                    || done.recv_async(),
                    |key_expr| last_segment(key_expr).filter(|vm| *vm == sender),
                    |plaintext| if plaintext == b"ok" { Ok(()) } else { Err("not ok".to_string()) },
                ),
            )
            .await;
            say!("aggregator: {} has the final model", sender);
        }
        *open.lock().unwrap() = None;
        match call(&session, &client, Operation::CloseRound { round_id }).await {
            Answer::RoundClosed(id) if id == round_id => {}
            other => fail(format!("close_round answered {:?}", other)),
        }
        say!("aggregator: round {} closed", round);
    }
    say!("aggregator: done");
    let _ = session.close().await;
}

/// Asks the aggregator for its open round until it names one other than
/// `last`, the round this edge already took part in.
async fn next_round(session: &zenoh::Session, last: Option<RoundId>) -> RoundId {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let replies = session
            .get(ROUND_KEY_EXPR)
            .timeout(QUERY_TIMEOUT)
            .await
            .unwrap_or_else(|e| fail(format!("query the round: {}", e)));
        // Any peer may answer here too, with any id, so look at every reply
        // for one that is not the round already taken part in.
        let mut found = None;
        while let Ok(reply) = replies.recv_async().await {
            if let Ok(sample) = reply.result() {
                let id = sample.payload().try_to_string().ok().and_then(|t| parse_round_id(&t));
                if found.is_none() && id.is_some() && id != last {
                    found = id;
                }
            }
        }
        match found {
            Some(id) => return id,
            _ if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_secs(1)).await
            }
            _ => fail("no aggregator answered with a new round"),
        }
    }
}

async fn edge(
    session: zenoh::Session,
    me: String,
    client: VmClient,
    model: Box<dyn Model>,
    rounds: u32,
) {
    let globals = session
        .declare_subscriber(GLOBAL_KEY_EXPR)
        .with(RingChannel::new(SUBSCRIPTION_DEPTH))
        .await
        .unwrap_or_else(|e| fail(format!("subscribe to the global model: {}", e)));
    let name = model.name();
    let checked = &*model;
    // Takes the global model of `round`, the final one if `last`.
    let parse_global = |round: u32, last: bool| {
        move |plaintext: &[u8]| {
            let global: Global = serde_json::from_slice(plaintext).map_err(|e| e.to_string())?;
            if global.model != name {
                return Err(format!("a global model of model {}", global.model));
            }
            if global.round != round || global.last != last {
                return Err(format!(
                    "round {} (last {}), not the one awaited",
                    global.round, global.last
                ));
            }
            checked.check(&global.params)?;
            Ok(global)
        }
    };

    let mut last = None;
    for round in 1..=rounds {
        let round_id = next_round(&session, last).await;
        last = Some(round_id);
        let key = provision(&session, &client, round_id).await;
        say!("edge: joined round {} as {}, round key provisioned", round, round_id);

        let (_, global) = next_frame(
            "edge",
            "global",
            &key,
            &round_id,
            || globals.recv_async(),
            |_| Some("aggregator".to_string()),
            parse_global(round, false),
        )
        .await;
        let loss =
            model.evaluate(&global.params).unwrap_or_else(|e| fail(format!("evaluate: {}", e)));
        say!("edge: round {} loss {:e}", round, loss);

        let (params, samples) =
            model.train(&global.params).unwrap_or_else(|e| fail(format!("train: {}", e)));
        let update =
            Update { canary: CANARY.to_string(), model: name.to_string(), samples, params };
        let plaintext = serde_json::to_vec(&update).expect("an update always serializes");
        session
            .put(format!("{}/{}", DELTA_KEY_EXPR, me), seal(&key, &round_id, "delta", &me, &plaintext))
            // Sent once, so it waits for room rather than being dropped.
            .congestion_control(CongestionControl::Block)
            .await
            .unwrap_or_else(|e| fail(format!("publish the update: {}", e)));
        say!("edge: round {}: published the encrypted update", round);

        if round == rounds {
            let (_, last_global) = next_frame(
                "edge",
                "global",
                &key,
                &round_id,
                || globals.recv_async(),
                |_| Some("aggregator".to_string()),
                parse_global(round, true),
            )
            .await;
            let loss = model
                .evaluate(&last_global.params)
                .unwrap_or_else(|e| fail(format!("evaluate: {}", e)));
            say!("edge: final loss {:e}", loss);
            session
                .put(format!("{}/{}", DONE_KEY_EXPR, me), seal(&key, &round_id, "done", &me, b"ok"))
                .congestion_control(CongestionControl::Block)
                .await
                .unwrap_or_else(|e| fail(format!("acknowledge: {}", e)));
        }
    }
    say!("edge: done");
    // Let the acknowledgement leave before the session goes.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let _ = session.close().await;
}

#[tokio::main]
async fn main() {
    // zenoh says why a link or a session failed only in its log.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("warn"))
        .with_ansi(false)
        .with_writer(std::io::stdout)
        .init();
    let args: Args = argh::from_env();
    let (me, client) = read_identity(&args.identity);
    // Two guests drawing the same bytes would repeat AES-GCM nonces and zenoh
    // ids, so show a draw that the host can compare across guests.
    let mut probe = [0u8; 8];
    OsRng.fill_bytes(&mut probe);
    say!(
        "{}: identity {} loaded, entropy probe {}, dialing vsock/{}:{}",
        args.role,
        me,
        probe.iter().map(|b| format!("{:02x}", b)).collect::<String>(),
        HOST_CID,
        args.port
    );

    let session = tokio::time::timeout(TIMEOUT, zenoh::open(config(args.port)))
        .await
        .unwrap_or_else(|_| fail("opening the session to the host timed out"))
        .unwrap_or_else(|e| fail(format!("open a session to the host: {}", e)));
    say!("{}: session open as zenoh id {}", args.role, session.zid());

    let model = fl_model::by_name(&args.model)
        .unwrap_or_else(|| fail(format!("unknown model {}", args.model)));
    if args.rounds == 0 {
        fail("--rounds must be at least 1");
    }
    match args.role.as_str() {
        "aggregator" => aggregator(session, me, client, model, args.rounds).await,
        "edge" => edge(session, me, client, model, args.rounds).await,
        other => fail(format!("unknown role {}", other)),
    }
}
