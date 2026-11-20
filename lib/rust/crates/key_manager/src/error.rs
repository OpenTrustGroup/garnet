// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use thiserror::Error;

/// A message that cannot be trusted or understood. A request the policy
/// refuses is not an error: the Key Manager answers it with a signed
/// [`crate::Refusal`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("malformed message: {0}")]
    Malformed(String),
    #[error("unsupported protocol version {0}")]
    UnsupportedVersion(u32),
    #[error("signature does not verify against the pinned key")]
    BadSignature,
    #[error("response answers a different request")]
    WrongRequest,
    #[error("round key does not unwrap")]
    Unwrap,
}
