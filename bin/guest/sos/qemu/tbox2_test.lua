-- SPDX-License-Identifier: BSD-3-Clause

-- Copyright 2026 Open Trust Group. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

-- The federated-learning aggregator's test guest, tbox2, in the ALPS slot
-- (guest_manager_ci.pb.txt): the common test configuration plus the
-- aggregator's identity.
dofile("/system/data/test_guest.lua")

-- vhm-irq, for the scheduling only
-- The vmm sends the scheduling test_guest.lua sets (each cpu's period and
-- policy) only for a guest that has a VHM, as the SOS has; the edge and the
-- aggregator have none, so in the federated-learning test, which runs the
-- two alone, every vcpu kept the kernel's VM-call priority (24), both on cpu
-- 0, and the round could stall (nora-ci 136: fl_encrypted_round timed out at
-- 900 s, every sample Pri:24). The aggregator takes a VHM so that its vmm
-- sends them; they are per cpu, so the edge's vcpu gets them too. It takes
-- the SOS test guest's interrupt (sos_test.lua: 252, passed through as
-- Nebula's kernel requires; that file says why 252): no test runs tbox2
-- beside sos (its partner is tbox, in the federated-learning and the two-VM
-- zenoh tests), and a test that did would need another interrupt here. No
-- user VM runs in it.
sos_config:setVgicIrq(252)
sos_config:setVhmIrq(252)

-- The aggregator's identity, on a disk of its own that the guest sees as
-- /dev/vdb (after the test utilities' /dev/vda): its private key and the Key
-- Manager's public key, from //garnet/bin/key_manager:dev_keys.
sos_config:setBlockDevice("/pkg/data/identity/aggregator.img")
