// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One VM of an encrypted federated-learning round, run inside a Linux guest.
//!
//! Two guests run this, one per role, and talk over zenoh through the host:
//!
//! 1. The aggregator opens a round with the Key Manager and both VMs call
//!    `provision_key` for it, so each holds the same round key. That is the
//!    only time either talks to the Key Manager: the data below never passes
//!    through it.
//! 2. The edge encrypts its model update with the round key and publishes it.
//! 3. The aggregator decrypts it, averages it into the global model (FedAvg),
//!    re-encrypts the result and publishes that.
//! 4. The edge decrypts the global model, checks it, and says it is done; the
//!    aggregator then closes the round, which destroys the round key.
//!
//! The model is a short vector of numbers, standing in for a LoRA adapter
//! delta. What this program proves is the path: keys come only from the Key
//! Manager, wrapped to this VM, and the bus only ever carries ciphertext.
//!
//! Each VM's identity is a disk the host attaches, /dev/vdb, holding that VM's
//! own private key and the Key Manager's public key (see
//! //garnet/bin/key_manager/keygen/main.rs). It is never sent over the bus.
//!
//! Output is plain lines on stdout prefixed `fl-vm:`; the host test drives this
//! through the guest console and matches on them.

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
/// Where an edge says it has the global model, under its own VM name.
const DONE_KEY_EXPR: &str = "otg/fl/done";

/// Ciphertext frames: version, round id, AES-GCM nonce, ciphertext.
const FRAME_VERSION: u8 = 1;
const AAD_CONTEXT: &[u8] = b"otg-fl/v1";

/// A string every plaintext update carries, so the host can check that none
/// ever crossed the bus in the clear.
const CANARY: &str = "SDT41-PLAINTEXT-CANARY";

/// The model before this round, which both sides start from.
const GLOBAL_BEFORE: [f32; 8] = [0.5; 8];

/// Long enough for both guests to boot and find each other under TCG.
const TIMEOUT: Duration = Duration::from_secs(180);
/// How long the session keeps trying to reach the host router.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
/// How long one zenoh query waits for its replies.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(FromArgs)]
/// Take part in one encrypted federated-learning round.
struct Args {
    /// the role to play: edge or aggregator
    #[argh(option)]
    role: String,

    /// the host vsock port to connect to
    #[argh(option, default = "DEFAULT_PORT")]
    port: u32,

    /// the identity disk
    #[argh(option, default = "String::from(\"/dev/vdb\")")]
    identity: String,
}

/// A model update as the edge sends it, before encryption.
#[derive(Serialize, Deserialize)]
struct Update {
    canary: String,
    samples: u32,
    delta: Vec<f32>,
}

/// The global model as the aggregator sends it, before encryption.
#[derive(Serialize, Deserialize)]
struct Global {
    canary: String,
    weights: Vec<f32>,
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

/// The update this edge contributes: deterministic, so the edge can check the
/// global model that comes back.
fn edge_update() -> Update {
    Update {
        canary: CANARY.to_string(),
        samples: 120,
        delta: (0..GLOBAL_BEFORE.len()).map(|i| 0.125 * (i as f32 + 1.0)).collect(),
    }
}

/// FedAvg: the global model moves by the sample-weighted mean of the deltas.
fn fed_avg(updates: &[Update]) -> Vec<f32> {
    let total: f32 = updates.iter().map(|u| u.samples as f32).sum();
    let mut weights = GLOBAL_BEFORE.to_vec();
    for update in updates {
        let share = update.samples as f32 / total;
        for (w, d) in weights.iter_mut().zip(&update.delta) {
            *w += share * d;
        }
    }
    weights
}

async fn aggregator(session: zenoh::Session, me: String, client: VmClient) {
    let round_id = match call(&session, &client, Operation::OpenRound { purpose: PURPOSE.into() }).await {
        Answer::RoundOpened(id) => id,
        other => fail(format!("open_round answered {:?}", other)),
    };
    let key = provision(&session, &client, round_id).await;
    say!("aggregator: round {} open, round key provisioned", round_id);

    // Subscribe before anyone can learn the round id, so no update is missed.
    let deltas = session
        .declare_subscriber(format!("{}/*", DELTA_KEY_EXPR))
        .await
        .unwrap_or_else(|e| fail(format!("subscribe to updates: {}", e)));
    let done = session
        .declare_subscriber(format!("{}/*", DONE_KEY_EXPR))
        .await
        .unwrap_or_else(|e| fail(format!("subscribe to acknowledgements: {}", e)));
    let round_hex = round_id.to_string();
    let _round = session
        .declare_queryable(ROUND_KEY_EXPR)
        .callback(move |query| {
            let _ = query.reply(ROUND_KEY_EXPR, round_hex.clone()).wait();
        })
        .await
        .unwrap_or_else(|e| fail(format!("declare the round queryable: {}", e)));

    let (sender, update) = next_frame(
        "aggregator",
        "delta",
        &key,
        &round_id,
        || deltas.recv_async(),
        last_segment,
        |plaintext| serde_json::from_slice::<Update>(plaintext).map_err(|e| e.to_string()),
    )
    .await;
    say!("aggregator: decrypted the update from {} ({} samples)", sender, update.samples);

    let global = Global { canary: CANARY.to_string(), weights: fed_avg(&[update]) };
    let plaintext = serde_json::to_vec(&global).expect("a model always serializes");
    session
        .put(GLOBAL_KEY_EXPR, seal(&key, &round_id, "global", &me, &plaintext))
        .await
        .unwrap_or_else(|e| fail(format!("publish the global model: {}", e)));
    say!("aggregator: published the encrypted global model");

    // Sealed like everything else, so no peer without the round key can end
    // the round early.
    next_frame(
        "aggregator",
        "done",
        &key,
        &round_id,
        || done.recv_async(),
        |key_expr| last_segment(key_expr).filter(|vm| *vm == sender),
        |plaintext| if plaintext == b"ok" { Ok(()) } else { Err("not ok".to_string()) },
    )
    .await;
    match call(&session, &client, Operation::CloseRound { round_id }).await {
        Answer::RoundClosed(id) if id == round_id => {}
        other => fail(format!("close_round answered {:?}", other)),
    }
    say!("aggregator: round {} closed", round_id);
    let _ = session.close().await;
}

async fn edge(session: zenoh::Session, me: String, client: VmClient) {
    // Ask the aggregator for the round until it has opened one.
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let round_id = loop {
        let replies = session
            .get(ROUND_KEY_EXPR)
            .timeout(QUERY_TIMEOUT)
            .await
            .unwrap_or_else(|e| fail(format!("query the round: {}", e)));
        // Keep the first id that parses: any peer may answer here too.
        let mut found = None;
        while let Ok(reply) = replies.recv_async().await {
            if let (None, Ok(sample)) = (found, reply.result()) {
                found = sample.payload().try_to_string().ok().and_then(|t| parse_round_id(&t));
            }
        }
        match found {
            Some(id) => break id,
            None if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_secs(1)).await
            }
            None => fail("no aggregator answered with a round"),
        }
    };
    let key = provision(&session, &client, round_id).await;
    say!("edge: joined round {}, round key provisioned", round_id);

    let globals = session
        .declare_subscriber(GLOBAL_KEY_EXPR)
        .await
        .unwrap_or_else(|e| fail(format!("subscribe to the global model: {}", e)));
    let update = edge_update();
    let expected = fed_avg(&[edge_update()]);
    let plaintext = serde_json::to_vec(&update).expect("an update always serializes");
    session
        .put(format!("{}/{}", DELTA_KEY_EXPR, me), seal(&key, &round_id, "delta", &me, &plaintext))
        .await
        .unwrap_or_else(|e| fail(format!("publish the update: {}", e)));
    say!("edge: published the encrypted update");

    let (_, global) = next_frame(
        "edge",
        "global",
        &key,
        &round_id,
        || globals.recv_async(),
        |_| Some("aggregator".to_string()),
        |plaintext| serde_json::from_slice::<Global>(plaintext).map_err(|e| e.to_string()),
    )
    .await;
    let close = global.weights.len() == expected.len()
        && global.weights.iter().zip(&expected).all(|(a, b)| (a - b).abs() < 1e-6);
    if !close {
        fail(format!("the global model is {:?}, expected {:?}", global.weights, expected));
    }
    say!("edge: decrypted and verified the global model");
    session
        .put(format!("{}/{}", DONE_KEY_EXPR, me), seal(&key, &round_id, "done", &me, b"ok"))
        .await
        .unwrap_or_else(|e| fail(format!("acknowledge: {}", e)));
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

    match args.role.as_str() {
        "aggregator" => aggregator(session, me, client).await,
        "edge" => edge(session, me, client).await,
        other => fail(format!("unknown role {}", other)),
    }
}
