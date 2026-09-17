// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod channel;
pub mod on_signals;
pub mod rwhandle;
pub mod socket;

// [PORT-BLOCKED] The async `fifo` wrapper requires shim zircon
// `Fifo::{read,write}` which the 2018 shim zircon crate does not yet expose. It
// is out of scope for the OT-142 port reactor (channel + timers) and will be
// re-imported when a consumer needs the async Fifo.
/*
    pub mod fifo;
*/
