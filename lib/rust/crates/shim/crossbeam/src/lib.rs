// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal facade over the vendored crossbeam sub-crates, mirroring the parts of
//! the upstream `crossbeam` umbrella crate used by the ported fuchsia-async. The
//! F6 executor imports `crossbeam::queue::SegQueue`; the 2018 tree vendors only
//! the leaf `crossbeam-queue` crate, so re-export it here under the `queue`
//! module to keep the upstream import path byte-identical.

pub use crossbeam_queue as queue;
