-- SPDX-License-Identifier: BSD-3-Clause

-- Copyright 2026 Open Trust Group. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

-- The test guest in the SOS slot (guest_manager_ci.pb.txt): the guest the
-- single-guest tests run in, and the one that hosts user VMs as an SOS does,
-- which the crosvm and HSM tests need. It is the common test configuration
-- plus the VHM interrupt an SOS needs to serve its user VMs' I/O.
dofile("/system/data/test_guest.lua")

-- vhm-irq
-- Nebula's kernel kicks the SOS's VHM by setting this SPI pending in the host
-- (VHM in the kernel), so the vmm takes it only as a physical
-- interrupt passed through to the guest -- the one exception to the common
-- test configuration's empty interrupt table. The product SOS (sos.lua) owns
-- 254, so this guest takes 252, an SPI nothing else in QEMU's configuration
-- takes (not the SOS's table, nor rproc.pb.txt's, whose 191-200 and 231-240
-- the vmm binds for remoteproc). On NORA's zircon the vmm keeps the VHM in
-- userspace and the interrupt virtual instead.
sos_config:setVgicIrq(252)
sos_config:setVhmIrq(252)
