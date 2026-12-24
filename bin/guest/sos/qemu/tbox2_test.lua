-- SPDX-License-Identifier: BSD-3-Clause

-- Copyright 2026 Open Trust Group. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

-- The federated-learning aggregator's test guest, tbox2, in the ALPS slot
-- (guest_manager_ci.pb.txt): the common test configuration plus the
-- aggregator's identity.
dofile("/system/data/test_guest.lua")

-- The aggregator's identity, on a disk of its own that the guest sees as
-- /dev/vdb (after the test utilities' /dev/vda): its private key and the Key
-- Manager's public key, from //garnet/bin/key_manager:dev_keys.
sos_config:setBlockDevice("/pkg/data/identity/aggregator.img")
