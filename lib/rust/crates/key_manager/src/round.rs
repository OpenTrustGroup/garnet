// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::policy::{Purpose, VmId};
use p256::elliptic_curve::rand_core::{OsRng, RngCore};
use p256::elliptic_curve::zeroize::Zeroizing;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

/// The length of a round key: an AES-256-GCM key.
pub const ROUND_KEY_LEN: usize = 32;

/// How long a round stays open. An aggregator that needs longer opens another;
/// one that dies, or never learns that its round opened, leaves nothing behind
/// for longer than this.
pub(crate) const ROUND_TTL: Duration = Duration::from_secs(15 * 60);

/// How many rounds one VM may have open at once. One VM cannot crowd out
/// another, and with the pinned VMs this bounds the table's memory.
pub(crate) const ROUNDS_PER_VM: usize = 8;

/// Names a round. Random, so it cannot be guessed or collide, but not secret:
/// holding it grants nothing without the policy's permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RoundId(pub [u8; 16]);

impl RoundId {
    fn random() -> Self {
        let mut id = [0u8; 16];
        OsRng.fill_bytes(&mut id);
        RoundId(id)
    }
}

impl fmt::Display for RoundId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{:02x}", b))
    }
}

/// Which VMs may join a round, on top of what the policy grants. A
/// participant list fixed when the round opens would be another variant.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Any VM whose policy grants the round's purpose.
    AnyWithPurpose,
}

impl Admission {
    fn admits(&self, _vm: &VmId) -> bool {
        match self {
            Admission::AnyWithPurpose => true,
        }
    }
}

/// A round key. Its bytes are zeroized when it is dropped.
pub struct RoundKey(Zeroizing<[u8; ROUND_KEY_LEN]>);

impl RoundKey {
    pub(crate) fn random() -> Self {
        let mut key = Zeroizing::new([0u8; ROUND_KEY_LEN]);
        OsRng.fill_bytes(&mut key[..]);
        RoundKey(key)
    }

    pub(crate) fn from_bytes(bytes: Zeroizing<[u8; ROUND_KEY_LEN]>) -> Self {
        RoundKey(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; ROUND_KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for RoundKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RoundKey(..)")
    }
}

pub(crate) struct Round {
    pub purpose: Purpose,
    pub key: RoundKey,
    /// The VM that opened the round, and the only one that may close it.
    pub owner: VmId,
    admission: Admission,
    expires: Instant,
}

impl Round {
    pub fn admits(&self, vm: &VmId) -> bool {
        self.admission.admits(vm)
    }
}

/// The open rounds. Held only in memory: a restarted Key Manager has none, and
/// the aggregator opens a new one.
#[derive(Default)]
pub(crate) struct RoundTable {
    rounds: HashMap<RoundId, Round>,
}

impl RoundTable {
    /// Opens a round owned by `owner` that lasts `ROUND_TTL` from `now`, or
    /// returns `None` when `owner` already has `ROUNDS_PER_VM` open.
    pub fn open(
        &mut self,
        owner: VmId,
        purpose: Purpose,
        admission: Admission,
        now: Instant,
    ) -> Option<RoundId> {
        if self.rounds.values().filter(|r| r.owner == owner).count() >= ROUNDS_PER_VM {
            return None;
        }
        let mut id = RoundId::random();
        while self.rounds.contains_key(&id) {
            id = RoundId::random();
        }
        let expires = now + ROUND_TTL;
        self.rounds
            .insert(id, Round { purpose, key: RoundKey::random(), owner, admission, expires });
        Some(id)
    }

    /// Closes every round whose time is up at `now`.
    pub fn expire(&mut self, now: Instant) {
        self.rounds.retain(|_, round| now < round.expires);
    }

    pub fn get(&self, id: &RoundId) -> Option<&Round> {
        self.rounds.get(id)
    }

    /// Ends a round. Dropping it zeroizes its key.
    pub fn close(&mut self, id: &RoundId) -> bool {
        self.rounds.remove(id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(table: &mut RoundTable, owner: &str, now: Instant) -> Option<RoundId> {
        table.open(owner.into(), "fl-update".into(), Admission::AnyWithPurpose, now)
    }

    #[test]
    fn rounds_get_distinct_ids_and_keys() {
        let mut table = RoundTable::default();
        let now = Instant::now();
        let a = open(&mut table, "aggregator", now).unwrap();
        let b = open(&mut table, "aggregator", now).unwrap();
        assert_ne!(a, b);
        assert_ne!(table.get(&a).unwrap().key.as_bytes(), table.get(&b).unwrap().key.as_bytes());
    }

    #[test]
    fn closed_round_is_gone() {
        let mut table = RoundTable::default();
        let id = open(&mut table, "aggregator", Instant::now()).unwrap();
        assert!(table.close(&id));
        assert!(table.get(&id).is_none());
        assert!(!table.close(&id));
    }

    #[test]
    fn open_rounds_are_capped_per_vm() {
        let mut table = RoundTable::default();
        let now = Instant::now();
        let ids: Vec<_> =
            (0..ROUNDS_PER_VM).map(|_| open(&mut table, "aggregator", now).unwrap()).collect();
        assert_eq!(open(&mut table, "aggregator", now), None);
        // Another VM is not crowded out.
        assert!(open(&mut table, "trainer", now).is_some());
        assert!(table.close(&ids[0]));
        assert!(open(&mut table, "aggregator", now).is_some());
    }

    #[test]
    fn rounds_expire() {
        let mut table = RoundTable::default();
        let now = Instant::now();
        let id = open(&mut table, "aggregator", now).unwrap();
        table.expire(now + ROUND_TTL - Duration::from_secs(1));
        assert!(table.get(&id).is_some());
        table.expire(now + ROUND_TTL);
        assert!(table.get(&id).is_none());
    }

    #[test]
    fn round_id_displays_as_hex() {
        let id = RoundId([0xab; 16]);
        assert_eq!(id.to_string(), "ab".repeat(16));
    }
}
