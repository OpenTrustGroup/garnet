-- SPDX-License-Identifier: BSD-3-Clause

-- Copyright 2026 Open Trust Group. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

-- The second test guest, tbox2: the tbox test configuration with the
-- aggregator's federated-learning identity attached instead of the edge's.
-- Everything else is shared, so it lives in tbox_test.lua alone.
fl_vm = "aggregator"
dofile("/system/data/tbox_test.lua")
