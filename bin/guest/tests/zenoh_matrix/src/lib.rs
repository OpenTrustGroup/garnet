// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The zenoh transaction matrix, and the wire protocol its two ends share.
//!
//! One case per kind of thing that crosses a zenoh session. The two ends have
//! roles rather than places: the [`driver`] performs its half of each case,
//! decides whether that half succeeded and publishes a verdict per case, and
//! the [`responder`] declares everything the driver talks to, records what
//! reached it, performs the half of a case that has to start on its side, and
//! asserts on the whole set once the driver says it is done. A case is green
//! only when both ends agree.
//!
//! This crate builds both for Fuchsia and for the Linux guest, so the two ends
//! read the same key names and payloads instead of keeping two copies that
//! have to be changed together. Which end runs where is the test's choice: the
//! end-to-end test runs the driver in a guest and the responder on Fuchsia,
//! and the two-guest test runs both in guests with a zenoh router on Fuchsia
//! between them. The `host` and `guest` in the key names below name the
//! responder and the driver; they are wire names, and nothing reads them as
//! places.
//!
//! Both ends shake hands before any case runs, because zenoh sends
//! declarations at `Priority::Control` and data at `Priority::Data`, which are
//! separate channels of one transport: a `Declare` sent before a `Push` is not
//! guaranteed to be processed before it. A sample published before the peer's
//! subscriber is known here is not delayed but discarded: a push whose local
//! routing table yields no route is dropped where it was published, and the
//! `put` that made it still resolves successfully. Every case would otherwise
//! race the declaration it depends on, and a test that sometimes passes is
//! worse than none (see the flaky-test rule in AGENTS.md).
//!
//! So the driver crosses a barrier before it publishes anything that is
//! asserted on: it publishes on `probe` until the responder answers on `ack`,
//! which is proof on the data path itself that a route exists. The responder
//! declares `probe` after everything else, and declarations from one session
//! travel the control channel in order, so a probe that arrives proves every
//! declaration made before it has been processed here as well. Each end still
//! declares a `ready` queryable and polls the other's until it answers, but a
//! reply says only that the peer's session is up: it travels the data channel,
//! so it may overtake the declarations, and it cannot stand in for the
//! barrier.
//!
//! The same acknowledgement ends a run. The responder acknowledges the word
//! that a run is over, and the driver waits for that acknowledgement before it
//! closes: a `put` resolves once the sample is with the send pipeline, and
//! closing a session discards whatever is still queued on it, so the last
//! thing published is exactly what a close would throw away.

pub mod driver;
pub mod responder;

/// Where the driver asks the responder to perform its half of a case.
pub(crate) const CTL: &str = "otg/e2e/ctl";
/// Where the driver publishes its verdict for a case.
pub(crate) const REPORT: &str = "otg/e2e/report";
/// Where the driver publishes the data the responder records.
pub(crate) const REC: &str = "otg/e2e/rec";
/// The keys the wildcard case publishes on.
pub(crate) const NARROW: &str = "otg/e2e/narrow";
/// The responder's queryables.
pub(crate) const Q: &str = "otg/e2e/q";
/// What the responder publishes to the driver.
pub(crate) const H2G: &str = "otg/e2e/h2g";
/// The driver's queryable, which the responder queries.
pub(crate) const G2H_QUERY: &str = "otg/e2e/g2h/q";
/// The liveliness keys, one token per end.
pub(crate) const LIVE_GUEST: &str = "otg/e2e/live/guest";
pub(crate) const LIVE_HOST: &str = "otg/e2e/live/host";
pub(crate) const LIVE_ALL: &str = "otg/e2e/live/**";
/// The queryable each end declares last, and the other polls until it answers.
pub(crate) const READY_HOST: &str = "otg/e2e/ready/host";
pub(crate) const READY_GUEST: &str = "otg/e2e/ready/guest";
/// Where the driver says the matrix is over.
pub(crate) const DONE: &str = "otg/e2e/done";
/// Where the driver probes for a route to the responder.
pub(crate) const PROBE: &str = "otg/e2e/probe";
/// Where the responder says what reached it, carrying the payload it answers
/// for. Both the probes and the word that a run is over are acknowledged here.
pub(crate) const ACK: &str = "otg/e2e/ack";

/// The payloads the two ends agree on, so that a corrupted one is a failure
/// rather than a difference nobody looks at.
pub(crate) const PUT_PAYLOAD: &str = "put-from-the-guest";
pub(crate) const PUBLISHER_PAYLOAD_ONE: &str = "publisher-one";
pub(crate) const PUBLISHER_PAYLOAD_TWO: &str = "publisher-two";
pub(crate) const RICH_PAYLOAD: &str = "{\"from\":\"guest\"}";
pub(crate) const RICH_ATTACHMENT: &str = "rich-attachment";
pub(crate) const QUERY_PAYLOAD: &str = "query-from-the-guest";
pub(crate) const QUERY_ATTACHMENT: &str = "query-attachment";
pub(crate) const QUERY_PARAMETERS: &str = "left=1;right=2";
pub(crate) const REPLY_OK_PAYLOAD: &str = "reply-ok-from-the-host";
pub(crate) const REPLY_ERR_PAYLOAD: &str = "reply-err-from-the-host";
pub(crate) const H2G_PAYLOAD: &str = "put-from-the-host";
pub(crate) const H2G_ATTACHMENT: &str = "host-attachment";
pub(crate) const REOPEN_PAYLOAD: &str = "put-after-reopen";

/// The size of the fragmented payload. Zenoh's vsock link has a batch far
/// below this, so a payload this size can only arrive as a `Fragment`
/// sequence, which is the point of the case.
pub(crate) const FRAGMENT_LEN: usize = 4 * 1024 * 1024;
/// A prime step, so the pattern does not repeat on a power-of-two boundary and
/// a misplaced fragment shows up as a mismatch rather than lining up.
pub(crate) const FRAGMENT_PERIOD: usize = 251;

/// Every case, in the order the driver runs them. The driver reads this list to
/// decide what runs, and the responder reads it to decide what is asserted.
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

/// What the driver says when the matrix is over.
pub fn matrix_done() -> String {
    CASES.len().to_string()
}

/// What the driver says when a burst of `count` samples is over, which is not
/// what it says when the matrix is over.
pub fn burst_done(count: usize) -> String {
    format!("burst:{}", count)
}

/// The payload of sample `sequence` of a burst. Fixed width, so a gap in the
/// sequence is a missing sample rather than a shorter string.
pub(crate) fn burst_payload(sequence: usize) -> String {
    format!("{:08}", sequence)
}
