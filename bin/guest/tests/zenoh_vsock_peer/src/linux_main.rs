// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Guest-side zenoh peer: joins the host's routing domain over vsock.
//!
//! Runs inside the Linux guest, opposite the Fuchsia side of the vsock link.
//! The guest dials the host, which is always CID 2 within its own device's
//! address space, so the locator needs no discovery: scouting is off, as this
//! build has no transport but vsock to scout over.
//!
//! Five modes, because a link is only proven once traffic crosses it in the
//! direction under test:
//!
//! - `--publish <key> <payload>` opens a session, publishes once and exits.
//! - `--subscribe <key>` opens a session and prints each sample it receives,
//!   one per line, until it is killed, or until `--samples` of them have
//!   arrived. A subscriber that ends by itself leaves the guest shell free for
//!   whatever the host test runs next.
//! - `--scenario all` drives the whole transaction matrix in `zenoh_matrix`
//!   against the responding end, which is what the end-to-end test uses.
//!   `--scenario <case>` runs one case of it, for debugging by hand.
//! - `--respond` plays the other end of that matrix: it declares everything the
//!   driver talks to and asserts on the whole set once the driver is done,
//!   which is what the Fuchsia side does in the single-guest test. Two guests
//!   and a router between them then need no Fuchsia half at all.
//! - `--burst <count>` publishes that many sequence-numbered samples on one
//!   key, which is the sustained half of the stress test.
//!
//! Output is deliberately plain lines on stdout: the host test drives this
//! through the guest console and matches on them.

use std::time::Duration;

use argh::FromArgs;

/// The host end of a vsock connection is always CID 2 from inside the guest.
const HOST_CID: u32 = 2;

/// The port zenoh listens on by convention, and what the Fuchsia side binds.
const DEFAULT_PORT: u32 = 7447;

/// Long enough to ride out a slow guest boot, short enough to fail a wedged run.
const TIMEOUT: Duration = Duration::from_secs(60);

/// What `--scenario` takes to mean the whole matrix.
const ALL_SCENARIOS: &str = "all";

#[derive(FromArgs)]
/// Join the host zenoh routing domain over vsock.
struct Args {
    /// publish one sample and exit: the key to publish to
    #[argh(option)]
    publish: Option<String>,

    /// the payload to publish, used with --publish
    #[argh(option, default = "String::from(\"hello from the guest\")")]
    payload: String,

    /// subscribe and print samples until killed: the key to subscribe to
    #[argh(option)]
    subscribe: Option<String>,

    /// exit after this many samples, used with --subscribe; zero never exits
    #[argh(option, default = "0")]
    samples: usize,

    /// run the transaction matrix: "all", or the name of one case
    #[argh(option)]
    scenario: Option<String>,

    /// respond to a transaction matrix another peer drives, and report on it
    #[argh(switch)]
    respond: bool,

    /// publish this many sequence-numbered samples on one key and exit
    #[argh(option)]
    burst: Option<usize>,

    /// the host vsock port to connect to
    #[argh(option, default = "DEFAULT_PORT")]
    port: u32,
}

/// Waits for the driver to run the whole matrix, then says what was wrong with
/// it. A failure of the wait is a failure of every case, because none of them
/// can be asserted on.
async fn respond(responder: &zenoh_matrix::responder::Responder) -> Vec<String> {
    if let Err(err) = responder.wait_for_driver().await {
        return vec![format!("the driver never became ready: {}", err)];
    }
    if let Err(err) = responder.wait_until_done(&zenoh_matrix::matrix_done()).await {
        return vec![format!("the driver never finished: {}", err)];
    }
    responder.settle(zenoh_matrix::CASES).await;
    responder.failures(zenoh_matrix::CASES)
}

/// A config that connects to the host and does nothing else.
fn config(port: u32) -> zenoh::Config {
    let mut config = zenoh::Config::default();
    config.insert_json5("mode", "\"client\"").expect("set the session mode");
    config
        .insert_json5("connect/endpoints", &format!("[\"vsock/{}:{}\"]", HOST_CID, port))
        .expect("set the vsock endpoint");
    config
        .insert_json5("scouting/multicast/enabled", "false")
        .expect("disable multicast scouting");
    config.insert_json5("scouting/gossip/enabled", "false").expect("disable gossip scouting");
    config
}

#[tokio::main]
async fn main() {
    let args: Args = argh::from_env();

    // The guest console is the only channel out of here.
    println!("zenoh-vsock-peer: dialing vsock/{}:{}", HOST_CID, args.port);

    let session = tokio::time::timeout(TIMEOUT, zenoh::open(config(args.port)))
        .await
        .expect("opening the session to the host timed out")
        .expect("open a session to the host");
    println!("zenoh-vsock-peer: session open");

    if args.respond {
        let responder = zenoh_matrix::responder::declare(session)
            .await
            .expect("declare the responding half of the matrix");
        // The driver may only start once everything it talks to exists. The
        // handshake proves that too, but this line is what the host test
        // waits for before it starts the driver.
        println!("zenoh-vsock-peer: responding");

        let failures = respond(&responder).await;
        for failure in &failures {
            println!("zenoh-vsock-peer: responder fail: {}", failure);
        }
        // The count comes last and on its own line, so the host test reads one
        // verdict rather than counting the lines before it.
        println!("zenoh-vsock-peer: responder finished, {} case(s) failed", failures.len());
        std::process::exit(if failures.is_empty() { 0 } else { 1 });
    }

    if let Some(count) = args.burst {
        let failed = zenoh_matrix::driver::run_burst(session, count).await;
        std::process::exit(if failed == 0 { 0 } else { 1 });
    }

    if let Some(scenario) = args.scenario {
        // The matrix takes the session, because its last case closes one and
        // opens another in its place.
        let cases: Vec<&str> = if scenario == ALL_SCENARIOS {
            zenoh_matrix::CASES.to_vec()
        } else {
            match zenoh_matrix::CASES.iter().find(|case| **case == scenario) {
                Some(case) => vec![*case],
                None => {
                    println!("zenoh-vsock-peer: no such case: {}", scenario);
                    std::process::exit(1);
                }
            }
        };
        let failed = zenoh_matrix::driver::run(session, args.port, config, &cases).await;
        // The exit status is for a human running this by hand. The host test
        // reads the reports the matrix published instead, because the guest
        // shell reports no status the test can see.
        std::process::exit(if failed == 0 { 0 } else { 1 });
    }

    if let Some(key) = args.subscribe {
        let subscriber = session
            .declare_subscriber(&key)
            .await
            .expect("declare a subscriber");
        println!("zenoh-vsock-peer: subscribed to {}", key);

        let mut received = 0;
        while let Ok(sample) = subscriber.recv_async().await {
            let payload = sample
                .payload()
                .try_to_string()
                .expect("sample payload is not text");
            println!("zenoh-vsock-peer: received {}", payload);
            received += 1;
            if args.samples != 0 && received >= args.samples {
                break;
            }
        }
        // The last line before the process exits, so a host test knows the
        // guest shell is about to be free rather than guessing at it.
        session.close().await.expect("close the session");
        println!("zenoh-vsock-peer: subscriber finished after {} sample(s)", received);
        return;
    }

    let key = args.publish.expect("pass --publish, --subscribe or --scenario");
    tokio::time::timeout(TIMEOUT, session.put(&key, args.payload.clone()))
        .await
        .expect("publishing timed out")
        .expect("publish a sample");
    println!("zenoh-vsock-peer: published {} to {}", args.payload, key);

    session.close().await.expect("close the session");
}
