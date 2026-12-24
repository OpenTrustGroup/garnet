-- SPDX-License-Identifier: BSD-3-Clause

-- Copyright 2026 Open Trust Group. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

-- The federated-learning edge's test guest, tbox, in the TBox slot
-- (guest_manager_ci.pb.txt): the common test configuration plus the edge's
-- identity.
dofile("/system/data/test_guest.lua")

-- vhm-irq, for the scheduling only
-- The vmm sends the scheduling test_guest.lua sets (each cpu's period and
-- policy) only for a guest that has a VHM, as the SOS has. Without it every
-- vcpu keeps the kernel's VM-call priority (24): in the federated-learning
-- test, which runs the edge and the aggregator alone, both sat on cpu 0 and
-- the round could stall (nora-ci 136: fl_encrypted_round timed out at 900 s,
-- every sample Pri:24). The edge has the VHM, not the aggregator, because
-- the tests that run the two boot the edge first: its own boot is scheduled
-- too, and as the settings are per cpu, the aggregator's vcpu gets them. It
-- takes the SOS test guest's interrupt (sos_test.lua: 252, passed through as
-- Nebula's kernel requires; that file says why 252): the two never run at
-- once, as they share a memory region (guest_manager_ci.pb.txt). No user VM
-- runs in it.
sos_config:setVgicIrq(252)
sos_config:setVhmIrq(252)

-- The edge's identity, on a disk of its own that the guest sees as /dev/vdb
-- (after the test utilities' /dev/vda): its private key and the Key Manager's
-- public key, from //garnet/bin/key_manager:dev_keys.
sos_config:setBlockDevice("/pkg/data/identity/edge.img")
