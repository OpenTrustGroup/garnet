// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::envelope::{
    associated_data, digest, encode_public_key, from_json, wrapping_cipher, Challenge, Envelope,
    Operation, Outcome, Refusal, Request, Response, WrappedKey, KEY_MANAGER_SIGNER,
    REQUEST_CONTEXT, RESPONSE_CONTEXT,
};
use crate::error::Error;
use crate::policy::VmId;
use crate::round::{RoundId, RoundKey, ROUND_KEY_LEN};
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::Nonce;
use p256::ecdh::EphemeralSecret;
use p256::ecdsa::{SigningKey, VerifyingKey};
use p256::elliptic_curve::rand_core::{OsRng, RngCore};
use p256::elliptic_curve::zeroize::Zeroizing;
use p256::PublicKey;
use std::convert::TryInto;

/// The VM side of the protocol: a VM's identity key and the Key Manager key
/// it pins.
pub struct VmClient {
    vm_id: VmId,
    identity: SigningKey,
    key_manager: VerifyingKey,
}

impl VmClient {
    pub fn new(vm_id: VmId, identity: SigningKey, key_manager: VerifyingKey) -> Self {
        VmClient { vm_id, identity, key_manager }
    }

    /// Builds a signed request for a challenge. Every operation spends one:
    /// read the [`Answer::Challenge`] with the [`PendingRequest`] and pass it
    /// to [`VmClient::request`]. A challenge is good once, and only briefly.
    pub fn challenge_request(&self) -> (PendingRequest, Vec<u8>) {
        self.build(None, None)
    }

    /// Builds a signed request for `operation`, spending `challenge`. Send the
    /// bytes, and keep the [`PendingRequest`] to read the answer: it holds the
    /// ephemeral key a round key is wrapped to.
    pub fn request(&self, challenge: Challenge, operation: Operation) -> (PendingRequest, Vec<u8>) {
        self.build(Some(challenge), Some(operation))
    }

    fn build(
        &self,
        challenge: Option<Challenge>,
        operation: Option<Operation>,
    ) -> (PendingRequest, Vec<u8>) {
        let reply_secret = EphemeralSecret::random(&mut OsRng);
        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        let request = Request {
            vm_id: self.vm_id.clone(),
            nonce,
            reply_key: encode_public_key(&reply_secret.public_key()),
            challenge,
            operation,
        };
        let payload = serde_json::to_vec(&request).expect("a request always serializes");
        let pending = PendingRequest {
            key_manager: self.key_manager,
            reply_secret,
            request_digest: digest(&payload),
        };
        (pending, Envelope::seal(&self.vm_id.0, &self.identity, REQUEST_CONTEXT, payload))
    }
}

/// The Key Manager's answer to a request.
#[derive(Debug)]
pub enum Answer {
    /// A challenge for the next operation.
    Challenge(Challenge),
    RoundOpened(RoundId),
    /// The round key, already unwrapped.
    Key(RoundId, RoundKey),
    RoundClosed(RoundId),
    Refused(Refusal),
}

/// A request waiting for its answer.
pub struct PendingRequest {
    key_manager: VerifyingKey,
    reply_secret: EphemeralSecret,
    request_digest: [u8; 32],
}

impl PendingRequest {
    /// Reads the answer, accepting it only if the pinned Key Manager key
    /// signed it and it answers this request; a replayed answer to an earlier
    /// request is rejected. Any peer can reply on the Key Manager's key
    /// expression, so a caller with several replies tries each until one is
    /// accepted.
    pub fn finish(&self, response: &[u8]) -> Result<Answer, Error> {
        let envelope = Envelope::parse(response)?;
        if envelope.signer != KEY_MANAGER_SIGNER {
            return Err(Error::BadSignature);
        }
        envelope.verify(&self.key_manager, RESPONSE_CONTEXT)?;
        let response: Response = from_json(&envelope.payload)?;
        if response.request_digest != self.request_digest {
            return Err(Error::WrongRequest);
        }
        Ok(match response.outcome {
            Outcome::ChallengeIssued { challenge } => Answer::Challenge(challenge),
            Outcome::RoundOpened { round_id } => Answer::RoundOpened(round_id),
            Outcome::KeyProvisioned { round_id, wrapped } => {
                let key = unwrap(&wrapped, &self.reply_secret, &round_id, &self.request_digest)?;
                Answer::Key(round_id, key)
            }
            Outcome::RoundClosed { round_id } => Answer::RoundClosed(round_id),
            Outcome::Refused { reason } => Answer::Refused(reason),
        })
    }
}

/// Reverses the Key Manager's wrap, using the secret half of the request's
/// reply key.
pub(crate) fn unwrap(
    wrapped: &WrappedKey,
    reply_secret: &EphemeralSecret,
    round_id: &RoundId,
    request_digest: &[u8; 32],
) -> Result<RoundKey, Error> {
    let ephemeral = PublicKey::from_sec1_bytes(&wrapped.ephemeral_key).map_err(|_| Error::Unwrap)?;
    let shared = reply_secret.diffie_hellman(&ephemeral);
    let cipher = wrapping_cipher(
        shared.raw_secret_bytes(),
        &wrapped.ephemeral_key,
        &encode_public_key(&reply_secret.public_key()),
    );
    let aad = associated_data(round_id, request_digest);
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(Nonce::from_slice(&wrapped.nonce), Payload { msg: &wrapped.ciphertext, aad: &aad })
            .map_err(|_| Error::Unwrap)?,
    );
    let bytes: [u8; ROUND_KEY_LEN] = plaintext.as_slice().try_into().map_err(|_| Error::Unwrap)?;
    Ok(RoundKey::from_bytes(Zeroizing::new(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::wrap;

    fn wrapped_for(reply: &EphemeralSecret) -> (RoundKey, WrappedKey) {
        let key = RoundKey::random();
        let wrapped = wrap(&key, &reply.public_key(), &RoundId([1; 16]), &[2; 32]);
        (key, wrapped)
    }

    #[test]
    fn wrapped_key_round_trips() {
        let reply = EphemeralSecret::random(&mut OsRng);
        let (key, wrapped) = wrapped_for(&reply);
        let opened = unwrap(&wrapped, &reply, &RoundId([1; 16]), &[2; 32]).unwrap();
        assert_eq!(opened.as_bytes(), key.as_bytes());
    }

    #[test]
    fn wrapped_key_opens_only_for_its_reply_key() {
        let reply = EphemeralSecret::random(&mut OsRng);
        let (_, wrapped) = wrapped_for(&reply);
        let other = EphemeralSecret::random(&mut OsRng);
        assert_eq!(unwrap(&wrapped, &other, &RoundId([1; 16]), &[2; 32]).unwrap_err(), Error::Unwrap);
    }

    #[test]
    fn wrapped_key_is_bound_to_round_and_request() {
        let reply = EphemeralSecret::random(&mut OsRng);
        let (_, wrapped) = wrapped_for(&reply);
        assert_eq!(unwrap(&wrapped, &reply, &RoundId([9; 16]), &[2; 32]).unwrap_err(), Error::Unwrap);
        assert_eq!(unwrap(&wrapped, &reply, &RoundId([1; 16]), &[9; 32]).unwrap_err(), Error::Unwrap);
    }
}
