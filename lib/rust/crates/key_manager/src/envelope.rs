// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The wire format and its cryptography.
//!
//! A message is an [`Envelope`] whose signature covers the payload bytes
//! exactly as sent: the receiver verifies before it parses, and nothing is
//! re-serialized, so the encoding needs no canonical form. Payloads are JSON
//! and unknown fields are ignored, so a later version can add fields that an
//! older peer skips.

use crate::error::Error;
use crate::policy::{OpKind, Purpose, VmId};
use crate::round::{RoundId, RoundKey};
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Key};
use hkdf::Hkdf;
use p256::ecdh::EphemeralSecret;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::elliptic_curve::zeroize::Zeroizing;
use p256::PublicKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The envelope version this crate speaks.
pub const PROTOCOL_VERSION: u32 = 1;

// Distinct signing contexts, so a signed request can never pass as a response.
pub(crate) const REQUEST_CONTEXT: &[u8] = b"otg-key-manager/v1/request";
pub(crate) const RESPONSE_CONTEXT: &[u8] = b"otg-key-manager/v1/response";
const WRAP_INFO: &[u8] = b"otg-key-manager/v1/wrap";

/// The `signer` the Key Manager puts on its responses.
pub(crate) const KEY_MANAGER_SIGNER: &str = "key-manager";

#[derive(Serialize, Deserialize)]
pub(crate) struct Envelope {
    pub version: u32,
    pub signer: String,
    pub payload: Vec<u8>,
    pub signature: Vec<u8>,
}

impl Envelope {
    /// Signs `payload` under `context` and returns the encoded envelope.
    pub fn seal(signer: &str, key: &SigningKey, context: &[u8], payload: Vec<u8>) -> Vec<u8> {
        let signature: Signature = key.sign(&signed_message(context, &payload));
        let envelope = Envelope {
            version: PROTOCOL_VERSION,
            signer: signer.to_string(),
            payload,
            signature: signature.to_bytes().to_vec(),
        };
        serde_json::to_vec(&envelope).expect("an envelope always serializes")
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let envelope: Envelope = from_json(bytes)?;
        if envelope.version != PROTOCOL_VERSION {
            return Err(Error::UnsupportedVersion(envelope.version));
        }
        Ok(envelope)
    }

    pub fn verify(&self, key: &VerifyingKey, context: &[u8]) -> Result<(), Error> {
        let signature = Signature::from_slice(&self.signature).map_err(|_| Error::BadSignature)?;
        key.verify(&signed_message(context, &self.payload), &signature)
            .map_err(|_| Error::BadSignature)
    }
}

fn signed_message(context: &[u8], payload: &[u8]) -> Vec<u8> {
    [context, payload].concat()
}

pub(crate) fn from_json<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, Error> {
    serde_json::from_slice(bytes).map_err(|e| Error::Malformed(e.to_string()))
}

/// What a VM asks the Key Manager to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Operation {
    OpenRound { purpose: Purpose },
    ProvisionKey { round_id: RoundId },
    CloseRound { round_id: RoundId },
}

impl Operation {
    pub(crate) fn kind(&self) -> OpKind {
        match self {
            Operation::OpenRound { .. } => OpKind::OpenRound,
            Operation::ProvisionKey { .. } => OpKind::ProvisionKey,
            Operation::CloseRound { .. } => OpKind::CloseRound,
        }
    }
}

/// A single-use value the Key Manager issues to one VM. Every operation spends
/// one, so a captured request is worthless once the Key Manager has answered
/// it, however much else the relay has captured.
///
/// The Key Manager keeps nothing when it issues one: `mac` binds the VM, the
/// issue time and `random` under a secret only the running Key Manager holds,
/// so it can check a challenge it is shown without having stored it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    /// Milliseconds since the issuing Key Manager started.
    pub(crate) issued_ms: u64,
    pub(crate) random: [u8; 16],
    pub(crate) mac: [u8; 32],
}

/// A request payload. `vm_id` repeats the envelope's signer inside the signed
/// bytes; `reply_key` is the SEC1 ephemeral public key a round key is wrapped
/// to, and `nonce` makes every request, and so its digest, unique. A request
/// for a challenge carries neither `challenge` nor `operation`; any other
/// request carries both, and spends the challenge.
#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    pub vm_id: VmId,
    pub nonce: [u8; 16],
    pub reply_key: Vec<u8>,
    #[serde(default)]
    pub challenge: Option<Challenge>,
    #[serde(default)]
    pub operation: Option<Operation>,
}

/// Why the Key Manager refused a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// No identity key is pinned for the signer.
    UnknownVm,
    /// The signature does not verify, or the signed `vm_id` is not the signer.
    BadSignature,
    /// The signed payload does not parse, or carries an operation without a
    /// challenge or a challenge without an operation.
    Malformed,
    /// The policy does not grant this operation on this purpose.
    NotPermitted,
    /// The round is not open.
    UnknownRound,
    /// The round's admission rule leaves this VM out.
    NotAdmitted,
    /// The reply key is not a P-256 public key.
    BadReplyKey,
    /// The challenge is not one this Key Manager issued to this VM, or it is
    /// spent or expired: get a new one and send a new request.
    BadChallenge,
    /// Only the VM that opened a round may close it.
    NotOwner,
    /// The VM has as many rounds open as the Key Manager allows one VM.
    TooManyRounds,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum Outcome {
    ChallengeIssued { challenge: Challenge },
    RoundOpened { round_id: RoundId },
    KeyProvisioned { round_id: RoundId, wrapped: WrappedKey },
    RoundClosed { round_id: RoundId },
    Refused { reason: Refusal },
}

/// A response payload, bound to its request by the digest of the request's
/// signed payload.
#[derive(Serialize, Deserialize)]
pub(crate) struct Response {
    pub request_digest: [u8; 32],
    pub outcome: Outcome,
}

/// A round key wrapped with ECIES: the Key Manager's ephemeral public key, and
/// the AES-256-GCM nonce and ciphertext.
#[derive(Serialize, Deserialize)]
pub(crate) struct WrappedKey {
    pub ephemeral_key: Vec<u8>,
    pub nonce: [u8; 12],
    pub ciphertext: Vec<u8>,
}

pub(crate) fn digest(payload: &[u8]) -> [u8; 32] {
    Sha256::digest(payload).into()
}

pub(crate) fn encode_public_key(key: &PublicKey) -> Vec<u8> {
    key.to_encoded_point(false).as_bytes().to_vec()
}

/// Wraps `key` to `reply_key`: ECDH with a fresh ephemeral key, HKDF-SHA256 to
/// an AES-256-GCM key, then AES-256-GCM with the round id and the request
/// digest as associated data, so the result opens only for that request.
pub(crate) fn wrap(
    key: &RoundKey,
    reply_key: &PublicKey,
    round_id: &RoundId,
    request_digest: &[u8; 32],
) -> WrappedKey {
    let ephemeral = EphemeralSecret::random(&mut OsRng);
    let ephemeral_key = encode_public_key(&ephemeral.public_key());
    let shared = ephemeral.diffie_hellman(reply_key);
    let cipher = wrapping_cipher(
        shared.raw_secret_bytes(),
        &ephemeral_key,
        &encode_public_key(reply_key),
    );
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let aad = associated_data(round_id, request_digest);
    let ciphertext = cipher
        .encrypt(&nonce, Payload { msg: &key.as_bytes()[..], aad: &aad })
        .expect("AES-GCM encryption of a round key cannot fail");
    WrappedKey { ephemeral_key, nonce: nonce.into(), ciphertext }
}

// Both public keys go into the HKDF info, binding the derived key to this
// exchange.
pub(crate) fn wrapping_cipher(shared: &[u8], ephemeral_key: &[u8], reply_key: &[u8]) -> Aes256Gcm {
    let info = [WRAP_INFO, ephemeral_key, reply_key].concat();
    let mut okm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, shared)
        .expand(&info, &mut okm[..])
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&okm[..]))
}

pub(crate) fn associated_data(round_id: &RoundId, request_digest: &[u8; 32]) -> Vec<u8> {
    [&round_id.0[..], &request_digest[..]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_bound_to_context_and_payload() {
        let key = SigningKey::random(&mut OsRng);
        let sealed = Envelope::seal("edge", &key, REQUEST_CONTEXT, b"{}".to_vec());
        let mut envelope = Envelope::parse(&sealed).unwrap();
        assert_eq!(envelope.verify(key.verifying_key(), REQUEST_CONTEXT), Ok(()));
        assert_eq!(envelope.verify(key.verifying_key(), RESPONSE_CONTEXT), Err(Error::BadSignature));
        envelope.payload = b"{ }".to_vec();
        assert_eq!(envelope.verify(key.verifying_key(), REQUEST_CONTEXT), Err(Error::BadSignature));
    }

    #[test]
    fn other_versions_are_rejected() {
        let key = SigningKey::random(&mut OsRng);
        let sealed = Envelope::seal("edge", &key, REQUEST_CONTEXT, b"{}".to_vec());
        let mut envelope: Envelope = serde_json::from_slice(&sealed).unwrap();
        envelope.version = PROTOCOL_VERSION + 1;
        let bytes = serde_json::to_vec(&envelope).unwrap();
        assert_eq!(
            Envelope::parse(&bytes).err(),
            Some(Error::UnsupportedVersion(PROTOCOL_VERSION + 1))
        );
    }
}
