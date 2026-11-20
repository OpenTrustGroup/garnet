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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Answer, VmClient};
    use crate::policy::Grant;
    use crate::root_of_trust::StaticRootOfTrust;
    use crate::round::{RoundId, ROUNDS_PER_VM, ROUND_TTL};
    use p256::ecdsa::SigningKey;
    use p256::elliptic_curve::rand_core::OsRng;

    const FL: &str = "fl-update";

    struct Fixture {
        km: KeyManager<StaticRootOfTrust>,
        km_identity: SigningKey,
        aggregator: VmClient,
        edge: VmClient,
        edge_identity: SigningKey,
    }

    // An aggregator that may run rounds of two purposes, and an edge VM that
    // may fetch and close fl-update rounds but not open them.
    fn fixture() -> Fixture {
        let km_identity = SigningKey::random(&mut OsRng);
        let aggregator_identity = SigningKey::random(&mut OsRng);
        let edge_identity = SigningKey::random(&mut OsRng);

        let mut root = StaticRootOfTrust::new(km_identity.clone());
        root.pin("aggregator".into(), *aggregator_identity.verifying_key())
            .pin("edge".into(), *edge_identity.verifying_key());
        let mut policy = Policy::new();
        policy
            .grant(
                "aggregator".into(),
                Grant::new(
                    &[OpKind::OpenRound, OpKind::ProvisionKey, OpKind::CloseRound],
                    &[FL, "diagnostics"],
                ),
            )
            .grant("edge".into(), Grant::new(&[OpKind::ProvisionKey, OpKind::CloseRound], &[FL]));

        let pinned = *km_identity.verifying_key();
        Fixture {
            km: KeyManager::new(root, policy),
            aggregator: VmClient::new("aggregator".into(), aggregator_identity, pinned),
            edge: VmClient::new("edge".into(), edge_identity.clone(), pinned),
            km_identity,
            edge_identity,
        }
    }

    fn challenge_at(
        km: &mut KeyManager<StaticRootOfTrust>,
        client: &VmClient,
        now: Instant,
    ) -> Challenge {
        let (pending, request) = client.challenge_request();
        match pending.finish(&km.handle_at(&request, now).unwrap()).unwrap() {
            Answer::Challenge(challenge) => challenge,
            other => panic!("a challenge request answered {:?}", other),
        }
    }

    fn challenge(km: &mut KeyManager<StaticRootOfTrust>, client: &VmClient) -> Challenge {
        challenge_at(km, client, Instant::now())
    }

    fn call_at(
        km: &mut KeyManager<StaticRootOfTrust>,
        client: &VmClient,
        op: Operation,
        now: Instant,
    ) -> Answer {
        // A VM the Key Manager does not trust is refused here already.
        let (pending, request) = client.challenge_request();
        let challenge = match pending.finish(&km.handle_at(&request, now).unwrap()).unwrap() {
            Answer::Challenge(challenge) => challenge,
            other => return other,
        };
        let (pending, request) = client.request(challenge, op);
        pending.finish(&km.handle_at(&request, now).unwrap()).unwrap()
    }

    fn call(km: &mut KeyManager<StaticRootOfTrust>, client: &VmClient, op: Operation) -> Answer {
        call_at(km, client, op, Instant::now())
    }

    // What the Key Manager answers `request`, read without a PendingRequest.
    fn outcome_at(km: &mut KeyManager<StaticRootOfTrust>, request: &[u8], now: Instant) -> Outcome {
        let response = Envelope::parse(&km.handle_at(request, now).unwrap()).unwrap();
        serde_json::from_slice::<Response>(&response.payload).unwrap().outcome
    }

    fn outcome(km: &mut KeyManager<StaticRootOfTrust>, request: &[u8]) -> Outcome {
        outcome_at(km, request, Instant::now())
    }

    fn open(f: &mut Fixture, purpose: &str) -> RoundId {
        match call(&mut f.km, &f.aggregator, Operation::OpenRound { purpose: purpose.into() }) {
            Answer::RoundOpened(id) => id,
            other => panic!("open_round answered {:?}", other),
        }
    }

    fn refusal(answer: Answer) -> Refusal {
        match answer {
            Answer::Refused(reason) => reason,
            other => panic!("expected a refusal, got {:?}", other),
        }
    }

    #[test]
    fn vms_in_one_round_get_the_same_key() {
        let mut f = fixture();
        let round = open(&mut f, FL);
        let provision = || Operation::ProvisionKey { round_id: round };
        let (aggregator_key, edge_key) =
            match (call(&mut f.km, &f.aggregator, provision()), call(&mut f.km, &f.edge, provision())) {
                (Answer::Key(a, ka), Answer::Key(e, ke)) => {
                    assert_eq!((a, e), (round, round));
                    (ka, ke)
                }
                other => panic!("provision_key answered {:?}", other),
            };
        assert_eq!(aggregator_key.as_bytes(), edge_key.as_bytes());
    }

    #[test]
    fn rounds_get_different_keys() {
        let mut f = fixture();
        let first = open(&mut f, FL);
        let second = open(&mut f, FL);
        let key = |f: &mut Fixture, round_id| match call(&mut f.km, &f.edge, Operation::ProvisionKey { round_id }) {
            Answer::Key(_, key) => key,
            other => panic!("provision_key answered {:?}", other),
        };
        assert_ne!(key(&mut f, first).as_bytes(), key(&mut f, second).as_bytes());
    }

    #[test]
    fn policy_refuses_operation_and_purpose() {
        let mut f = fixture();
        let op = Operation::OpenRound { purpose: FL.into() };
        assert_eq!(refusal(call(&mut f.km, &f.edge, op)), Refusal::NotPermitted);

        let diagnostics = open(&mut f, "diagnostics");
        let op = Operation::ProvisionKey { round_id: diagnostics };
        assert_eq!(refusal(call(&mut f.km, &f.edge, op)), Refusal::NotPermitted);
        let op = Operation::CloseRound { round_id: diagnostics };
        assert_eq!(refusal(call(&mut f.km, &f.edge, op)), Refusal::NotPermitted);
    }

    #[test]
    fn unknown_vm_is_refused() {
        let mut f = fixture();
        let outsider = VmClient::new(
            "outsider".into(),
            SigningKey::random(&mut OsRng),
            *f.km_identity.verifying_key(),
        );
        let round = open(&mut f, FL);
        let op = Operation::ProvisionKey { round_id: round };
        assert_eq!(refusal(call(&mut f.km, &outsider, op)), Refusal::UnknownVm);
    }

    #[test]
    fn vm_claiming_another_name_is_refused() {
        let mut f = fixture();
        let impostor = VmClient::new(
            "edge".into(),
            SigningKey::random(&mut OsRng),
            *f.km_identity.verifying_key(),
        );
        let round = open(&mut f, FL);
        let op = Operation::ProvisionKey { round_id: round };
        assert_eq!(refusal(call(&mut f.km, &impostor, op)), Refusal::BadSignature);
    }

    // A relay that swaps the reply key for its own, hoping to receive the
    // round key wrapped to a key it holds, breaks the VM's signature.
    #[test]
    fn swapped_reply_key_is_refused() {
        let mut f = fixture();
        let round = open(&mut f, FL);
        let challenge = challenge(&mut f.km, &f.edge);
        let (_, request) = f.edge.request(challenge, Operation::ProvisionKey { round_id: round });
        let mut envelope: Envelope = serde_json::from_slice(&request).unwrap();
        let mut payload: Request = serde_json::from_slice(&envelope.payload).unwrap();
        let relay = p256::ecdh::EphemeralSecret::random(&mut OsRng);
        payload.reply_key = crate::envelope::encode_public_key(&relay.public_key());
        envelope.payload = serde_json::to_vec(&payload).unwrap();
        let tampered = serde_json::to_vec(&envelope).unwrap();
        assert!(matches!(
            outcome(&mut f.km, &tampered),
            Outcome::Refused { reason: Refusal::BadSignature }
        ));
        // The tampered copy did not spend the challenge: the genuine request
        // still goes through.
        assert!(matches!(outcome(&mut f.km, &request), Outcome::KeyProvisioned { .. }));
    }

    // A signed vm_id that differs from the envelope's signer is refused even
    // though the signature verifies.
    #[test]
    fn signer_must_match_signed_vm_id() {
        let mut f = fixture();
        let round = open(&mut f, FL);
        let payload = serde_json::to_vec(&Request {
            vm_id: "aggregator".into(),
            nonce: [0; 16],
            reply_key: vec![],
            challenge: Some(challenge(&mut f.km, &f.edge)),
            operation: Some(Operation::ProvisionKey { round_id: round }),
        })
        .unwrap();
        let request = Envelope::seal("edge", &f.edge_identity, REQUEST_CONTEXT, payload);
        assert!(matches!(
            outcome(&mut f.km, &request),
            Outcome::Refused { reason: Refusal::BadSignature }
        ));
    }

    #[test]
    fn response_from_another_key_is_rejected() {
        let f = fixture();
        let impostor_root = StaticRootOfTrust::new(SigningKey::random(&mut OsRng));
        let mut impostor = KeyManager::new(impostor_root, Policy::new());
        let (pending, request) = f.edge.challenge_request();
        let forged = impostor.handle(&request).unwrap();
        assert_eq!(pending.finish(&forged).unwrap_err(), Error::BadSignature);
    }

    // A forged reply that arrives first does not cost the VM its request: the
    // genuine reply is still accepted after it.
    #[test]
    fn genuine_response_is_accepted_after_a_forged_one() {
        let mut f = fixture();
        let impostor_root = StaticRootOfTrust::new(SigningKey::random(&mut OsRng));
        let mut impostor = KeyManager::new(impostor_root, Policy::new());
        let challenge = challenge(&mut f.km, &f.aggregator);
        let (pending, request) =
            f.aggregator.request(challenge, Operation::OpenRound { purpose: FL.into() });
        let forged = impostor.handle(&request).unwrap();
        assert_eq!(pending.finish(&forged).unwrap_err(), Error::BadSignature);
        let genuine = f.km.handle(&request).unwrap();
        assert!(matches!(pending.finish(&genuine).unwrap(), Answer::RoundOpened(_)));
    }

    #[test]
    fn replayed_response_is_rejected() {
        let mut f = fixture();
        let round = open(&mut f, FL);
        let op = || Operation::ProvisionKey { round_id: round };
        let (_, first) = f.edge.request(challenge(&mut f.km, &f.edge), op());
        let old_response = f.km.handle(&first).unwrap();
        let (pending, _) = f.edge.request(challenge(&mut f.km, &f.edge), op());
        assert_eq!(pending.finish(&old_response).unwrap_err(), Error::WrongRequest);
    }

    // A relay that replays a captured open_round gets a refusal, not another
    // round.
    #[test]
    fn replayed_request_is_refused() {
        let mut f = fixture();
        let challenge = challenge(&mut f.km, &f.aggregator);
        let (pending, request) =
            f.aggregator.request(challenge, Operation::OpenRound { purpose: FL.into() });
        let first = f.km.handle(&request).unwrap();
        assert!(matches!(pending.finish(&first).unwrap(), Answer::RoundOpened(_)));
        assert!(matches!(
            outcome(&mut f.km, &request),
            Outcome::Refused { reason: Refusal::BadChallenge }
        ));
    }

    // Replaying captured requests flushes nothing, unlike a window of recent
    // digests: every captured open_round stays refused, however much traffic
    // follows, so a relay can neither reopen rounds nor fill the table.
    #[test]
    fn captured_requests_stay_refused_after_any_traffic() {
        let mut f = fixture();
        let captured: Vec<_> = (0..ROUNDS_PER_VM + 2)
            .map(|_| {
                let challenge = challenge(&mut f.km, &f.aggregator);
                let (_, request) =
                    f.aggregator.request(challenge, Operation::OpenRound { purpose: FL.into() });
                f.km.handle(&request).unwrap();
                request
            })
            .collect();
        for _ in 0..64 {
            let (_, request) = f.aggregator.challenge_request();
            f.km.handle(&request).unwrap();
        }
        for request in &captured {
            assert!(matches!(
                outcome(&mut f.km, request),
                Outcome::Refused { reason: Refusal::BadChallenge }
            ));
        }
    }

    #[test]
    fn challenge_is_bound_to_its_vm() {
        let mut f = fixture();
        let edges = challenge(&mut f.km, &f.edge);
        let (_, request) = f.aggregator.request(edges, Operation::OpenRound { purpose: FL.into() });
        assert!(matches!(
            outcome(&mut f.km, &request),
            Outcome::Refused { reason: Refusal::BadChallenge }
        ));
    }

    #[test]
    fn challenge_expires() {
        let mut f = fixture();
        let now = Instant::now();
        let challenge = challenge_at(&mut f.km, &f.aggregator, now);
        let (_, request) =
            f.aggregator.request(challenge, Operation::OpenRound { purpose: FL.into() });
        assert!(matches!(
            outcome_at(&mut f.km, &request, now + CHALLENGE_TTL),
            Outcome::Refused { reason: Refusal::BadChallenge }
        ));
    }

    // Issuing keeps no state, so replaying a captured request for a challenge
    // only mints more challenges: the one the VM holds stays good.
    #[test]
    fn replayed_challenge_requests_take_nothing_from_the_vm() {
        let mut f = fixture();
        let (_, captured) = f.aggregator.challenge_request();
        f.km.handle(&captured).unwrap();
        let live = challenge(&mut f.km, &f.aggregator);
        for _ in 0..64 {
            f.km.handle(&captured).unwrap();
        }
        let (_, request) = f.aggregator.request(live, Operation::OpenRound { purpose: FL.into() });
        assert!(matches!(outcome(&mut f.km, &request), Outcome::RoundOpened { .. }));
    }

    // A challenge from before a restart is refused: the secret that made it
    // is gone.
    #[test]
    fn restarted_key_manager_refuses_old_challenges() {
        let mut f = fixture();
        let old = challenge(&mut f.km, &f.aggregator);
        let mut restarted = KeyManager { challenges: Challenges::new(Instant::now()), ..f.km };
        let (_, request) = f.aggregator.request(old, Operation::OpenRound { purpose: FL.into() });
        assert!(matches!(
            outcome(&mut restarted, &request),
            Outcome::Refused { reason: Refusal::BadChallenge }
        ));
    }

    // A VM cannot stretch a challenge's life or make one up.
    #[test]
    fn forged_challenge_is_refused() {
        let mut f = fixture();
        let real = challenge(&mut f.km, &f.aggregator);
        let op = || Operation::OpenRound { purpose: FL.into() };
        let later = Challenge { issued_ms: real.issued_ms + 60_000, ..real };
        let made_up = Challenge { random: [7; 16], ..real };
        for forged in [later, made_up] {
            let (_, request) = f.aggregator.request(forged, op());
            assert!(matches!(
                outcome(&mut f.km, &request),
                Outcome::Refused { reason: Refusal::BadChallenge }
            ));
        }
        let (_, request) = f.aggregator.request(real, op());
        assert!(matches!(outcome(&mut f.km, &request), Outcome::RoundOpened { .. }));
    }

    #[test]
    fn operation_without_challenge_is_malformed() {
        let mut f = fixture();
        let payload = serde_json::to_vec(&Request {
            vm_id: "aggregator".into(),
            nonce: [0; 16],
            reply_key: vec![],
            challenge: None,
            operation: Some(Operation::OpenRound { purpose: FL.into() }),
        })
        .unwrap();
        let identity = SigningKey::random(&mut OsRng);
        let mut root = StaticRootOfTrust::new(f.km_identity.clone());
        root.pin("aggregator".into(), *identity.verifying_key());
        f.km = KeyManager::new(root, Policy::new());
        let request = Envelope::seal("aggregator", &identity, REQUEST_CONTEXT, payload);
        assert!(matches!(
            outcome(&mut f.km, &request),
            Outcome::Refused { reason: Refusal::Malformed }
        ));
    }

    #[test]
    fn only_the_owner_closes_a_round() {
        let mut f = fixture();
        let round = open(&mut f, FL);
        let op = Operation::CloseRound { round_id: round };
        assert_eq!(refusal(call(&mut f.km, &f.edge, op)), Refusal::NotOwner);
        let op = Operation::ProvisionKey { round_id: round };
        assert!(matches!(call(&mut f.km, &f.edge, op), Answer::Key(..)));
    }

    #[test]
    fn expired_round_is_refused() {
        let mut f = fixture();
        let now = Instant::now();
        let op = Operation::OpenRound { purpose: FL.into() };
        let round = match call_at(&mut f.km, &f.aggregator, op, now) {
            Answer::RoundOpened(id) => id,
            other => panic!("open_round answered {:?}", other),
        };
        let op = Operation::ProvisionKey { round_id: round };
        assert_eq!(
            refusal(call_at(&mut f.km, &f.edge, op, now + ROUND_TTL)),
            Refusal::UnknownRound
        );
    }

    #[test]
    fn a_vm_cannot_open_rounds_without_limit() {
        let mut f = fixture();
        for _ in 0..ROUNDS_PER_VM {
            open(&mut f, FL);
        }
        let op = Operation::OpenRound { purpose: FL.into() };
        assert_eq!(refusal(call(&mut f.km, &f.aggregator, op)), Refusal::TooManyRounds);
    }

    #[test]
    fn closed_round_is_refused() {
        let mut f = fixture();
        let round = open(&mut f, FL);
        match call(&mut f.km, &f.aggregator, Operation::CloseRound { round_id: round }) {
            Answer::RoundClosed(id) => assert_eq!(id, round),
            other => panic!("close_round answered {:?}", other),
        }
        let op = Operation::ProvisionKey { round_id: round };
        assert_eq!(refusal(call(&mut f.km, &f.edge, op)), Refusal::UnknownRound);
        let op = Operation::CloseRound { round_id: round };
        assert_eq!(refusal(call(&mut f.km, &f.aggregator, op)), Refusal::UnknownRound);
    }

    #[test]
    fn unknown_round_is_refused() {
        let mut f = fixture();
        let op = Operation::ProvisionKey { round_id: RoundId([7; 16]) };
        assert_eq!(refusal(call(&mut f.km, &f.edge, op)), Refusal::UnknownRound);
    }

    // A newer VM may add request fields; this version ignores them.
    #[test]
    fn unknown_request_fields_are_ignored() {
        let mut f = fixture();
        let identity = SigningKey::random(&mut OsRng);
        let mut root = StaticRootOfTrust::new(f.km_identity.clone());
        root.pin("aggregator".into(), *identity.verifying_key());
        let mut policy = Policy::new();
        policy.grant("aggregator".into(), Grant::new(&[OpKind::OpenRound], &[FL]));
        f.km = KeyManager::new(root, policy);

        let ask = br#"{"vm_id":"aggregator","nonce":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],
            "reply_key":[],"client_version":"2"}"#;
        let request = Envelope::seal("aggregator", &identity, REQUEST_CONTEXT, ask.to_vec());
        let challenge = match outcome(&mut f.km, &request) {
            Outcome::ChallengeIssued { challenge } => challenge,
            _ => panic!("a challenge request was not answered with a challenge"),
        };
        let payload = format!(
            r#"{{"vm_id":"aggregator","nonce":[1,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],
            "reply_key":[],"challenge":{},
            "operation":{{"op":"open_round","purpose":"fl-update"}},
            "participants":["edge"]}}"#,
            serde_json::to_string(&challenge).unwrap()
        );
        let request =
            Envelope::seal("aggregator", &identity, REQUEST_CONTEXT, payload.into_bytes());
        assert!(matches!(outcome(&mut f.km, &request), Outcome::RoundOpened { .. }));
    }

    #[test]
    fn garbage_is_an_error() {
        let mut f = fixture();
        assert!(matches!(f.km.handle(b"not json"), Err(Error::Malformed(_))));
    }
}
