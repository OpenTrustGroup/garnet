// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `zx` is the modern Fuchsia name for the Zircon Rust bindings (upstream
//! `//sdk/rust/zx`). The 2018 tree's shim crate is still named `fuchsia_zircon`,
//! so this thin crate re-exports it under the `zx` name. That lets ported code
//! use the upstream spelling `zx::...` without a `use fuchsia_zircon as zx;`
//! alias at every call site.

pub use fuchsia_zircon::*;
