// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::envelope::{
    digest, from_json, wrap, Challenge, Envelope, Operation, Outcome, Refusal, Request, Response,
    KEY_MANAGER_SIGNER, REQUEST_CONTEXT, RESPONSE_CONTEXT,
};
use crate::error::Error;
use crate::policy::{OpKind, Policy, Purpose, VmId};
use crate::root_of_trust::RootOfTrust;
use crate::round::{Admission, RoundTable};
use p256::PublicKey;
use hmac::{Hmac, Mac};
use p256::elliptic_curve::rand_core::{OsRng, RngCore};
use p256::elliptic_curve::zeroize::Zeroizing;
use sha2::Sha256;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a challenge stays good after the Key Manager issues it.
pub(crate) const CHALLENGE_TTL: Duration = Duration::from_secs(30);

const CHALLENGE_INFO: &[u8] = b"otg-key-manager/v1/challenge";

/// Issues challenges without remembering them, and remembers the ones spent
/// until they would have expired anyway.
///
/// Issuing keeps no state, so a replayed request for a challenge only mints
/// another valid challenge and takes nothing from the VM. The spent set grows
/// only with operations that authenticated, and each entry leaves it after
/// `CHALLENGE_TTL`.
struct Challenges {
    /// Made at start and never stored, so a restarted Key Manager accepts no
    /// challenge it issued before.
    secret: Zeroizing<[u8; 32]>,
    start: Instant,
    /// The MACs of spent challenges, with when each was issued.
    spent: HashMap<[u8; 32], u64>,
}

impl Challenges {
    fn new(start: Instant) -> Self {
        let mut secret = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut secret[..]);
        Challenges { secret, start, spent: HashMap::new() }
    }

    fn now_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.start).as_millis() as u64
    }

    fn mac(&self, vm: &VmId, issued_ms: u64, random: &[u8; 16]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret[..])
            .expect("HMAC takes a key of any length");
        mac.update(CHALLENGE_INFO);
        mac.update(&issued_ms.to_be_bytes());
        mac.update(random);
        mac.update(vm.0.as_bytes());
        mac
    }

    fn issue(&self, vm: &VmId, now: Instant) -> Challenge {
        let issued_ms = self.now_ms(now);
        let mut random = [0u8; 16];
        OsRng.fill_bytes(&mut random);
        let mac = self.mac(vm, issued_ms, &random).finalize().into_bytes().into();
        Challenge { issued_ms, random, mac }
    }

    /// Spends `challenge`, returning false unless this Key Manager issued it
    /// to `vm`, it has not expired, and it is unspent.
    fn spend(&mut self, vm: &VmId, challenge: &Challenge, now: Instant) -> bool {
        let now_ms = self.now_ms(now);
        let ttl_ms = CHALLENGE_TTL.as_millis() as u64;
        if self.mac(vm, challenge.issued_ms, &challenge.random).verify_slice(&challenge.mac).is_err()
        {
            return false;
        }
        match now_ms.checked_sub(challenge.issued_ms) {
            Some(age) if age < ttl_ms => {}
            _ => return false,
        }
        self.spent.retain(|_, issued_ms| now_ms.saturating_sub(*issued_ms) < ttl_ms);
        self.spent.insert(challenge.mac, challenge.issued_ms).is_none()
    }
}

/// The Key Manager: a root of trust, a policy, the open rounds, and the
/// challenges it has issued.
pub struct KeyManager<R> {
    root: R,
    policy: Policy,
    rounds: RoundTable,
    challenges: Challenges,
}

impl<R: RootOfTrust> KeyManager<R> {
    pub fn new(root: R, policy: Policy) -> Self {
        KeyManager {
            root,
            policy,
            rounds: RoundTable::default(),
            challenges: Challenges::new(Instant::now()),
        }
    }

    /// Answers one request with a signed response. Fails only when `request`
    /// is not an envelope of this protocol version; a request that is
    /// unauthenticated or not permitted gets a signed refusal.
    ///
    /// The transport can replay a captured request. Every operation spends a
    /// challenge the Key Manager issued to its signer, good once and for
    /// `CHALLENGE_TTL`, so a replayed operation is refused however much the
    /// relay has captured, and a restarted Key Manager accepts no challenge
    /// issued before. A replayed request for a challenge only mints another.
    pub fn handle(&mut self, request: &[u8]) -> Result<Vec<u8>, Error> {
        self.handle_at(request, Instant::now())
    }

    pub(crate) fn handle_at(&mut self, request: &[u8], now: Instant) -> Result<Vec<u8>, Error> {
        let envelope = Envelope::parse(request)?;
        let request_digest = digest(&envelope.payload);
        let outcome = self
            .decide(&envelope, &request_digest, now)
            .unwrap_or_else(|reason| Outcome::Refused { reason });
        let payload = serde_json::to_vec(&Response { request_digest, outcome })
            .expect("a response always serializes");
        Ok(Envelope::seal(KEY_MANAGER_SIGNER, self.root.identity(), RESPONSE_CONTEXT, payload))
    }

    fn decide(
        &mut self,
        envelope: &Envelope,
        request_digest: &[u8; 32],
        now: Instant,
    ) -> Result<Outcome, Refusal> {
        let vm = VmId(envelope.signer.clone());
        let key = self.root.vm_key(&vm).ok_or(Refusal::UnknownVm)?;
        envelope.verify(key, REQUEST_CONTEXT).map_err(|_| Refusal::BadSignature)?;
        let request: Request = from_json(&envelope.payload).map_err(|_| Refusal::Malformed)?;
        if request.vm_id != vm {
            return Err(Refusal::BadSignature);
        }
        let (challenge, operation) = match (request.challenge, request.operation) {
            (None, None) => {
                let challenge = self.challenges.issue(&vm, now);
                return Ok(Outcome::ChallengeIssued { challenge });
            }
            (Some(challenge), Some(operation)) => (challenge, operation),
            _ => return Err(Refusal::Malformed),
        };
        // Spent before anything else, so however this request is answered it
        // is never answered twice.
        if !self.challenges.spend(&vm, &challenge, now) {
            return Err(Refusal::BadChallenge);
        }
        self.rounds.expire(now);

        let kind = operation.kind();
        match operation {
            Operation::OpenRound { purpose } => {
                self.check(&vm, kind, &purpose)?;
                let round_id = self
                    .rounds
                    .open(vm, purpose, Admission::AnyWithPurpose, now)
                    .ok_or(Refusal::TooManyRounds)?;
                Ok(Outcome::RoundOpened { round_id })
            }
            Operation::ProvisionKey { round_id } => {
                let round = self.rounds.get(&round_id).ok_or(Refusal::UnknownRound)?;
                self.check(&vm, kind, &round.purpose)?;
                if !round.admits(&vm) {
                    return Err(Refusal::NotAdmitted);
                }
                let reply_key =
                    PublicKey::from_sec1_bytes(&request.reply_key).map_err(|_| Refusal::BadReplyKey)?;
                let wrapped = wrap(&round.key, &reply_key, &round_id, request_digest);
                Ok(Outcome::KeyProvisioned { round_id, wrapped })
            }
            Operation::CloseRound { round_id } => {
                let round = self.rounds.get(&round_id).ok_or(Refusal::UnknownRound)?;
                self.check(&vm, kind, &round.purpose)?;
                if round.owner != vm {
                    return Err(Refusal::NotOwner);
                }
                self.rounds.close(&round_id);
                Ok(Outcome::RoundClosed { round_id })
            }
        }
    }

    fn check(&self, vm: &VmId, kind: OpKind, purpose: &Purpose) -> Result<(), Refusal> {
        if self.policy.allows(vm, kind, purpose) {
            Ok(())
        } else {
            Err(Refusal::NotPermitted)
        }
    }
}

