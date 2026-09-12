// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Rust counterpart of asan_smoke.c.
//!
//! A native rust binary reaches ASan by a different road than a C one: rustc
//! drives the compile and the link itself, so the asan variant's cflags and
//! ldflags never touch it, and //build/config/rust:asan has to re-establish
//! instrumentation, the runtime, and the ASan PT_INTERP separately. This
//! binary is what says whether that worked, and it fails the same way the C
//! one does if it did not -- silently, by finding nothing.
//!
//!   asan_smoke_rs bounds   report the shadow bounds the loader handed the runtime
//!   asan_smoke_rs stack    deliberate stack out-of-bounds write; must be caught
//!   asan_smoke_rs heap     deliberate heap use-after-free; must be caught
//!
//! "bounds" is the one that matters: a shadow_base of 0 means no shadow was
//! mapped, and no other result from this binary can be trusted.
//!
//! The exit statuses are the ones asan_smoke.c documents: 0 for the probe's
//! own success, 1 when ASan reported and killed the process, 3 when the
//! access went uncaught, 77 when the binary was never instrumented.

use std::env;

/// Instrumented, but the access went uncaught: ASan is inert.
const EXIT_INERT: i32 = 3;
/// 4 is EXIT_PROBE_ERROR in asan_smoke.c, for a probe that could not set itself
/// up. Nothing here can fail that way -- vec! aborts rather than returning --
/// so the value is reserved, not defined, to keep the dead-code gate quiet.
///
/// Not built in the asan variant, so there is nothing to assert. The manifest
/// maps this to a skip.
const EXIT_NOT_INSTRUMENTED: i32 = 77;

/// Set by //build/config/rust:asan, which is the only thing that puts rustc's
/// address sanitizer on a target here. C gets this from clang's
/// __has_feature(address_sanitizer); rustc's own cfg(sanitize) is unstable, so
/// the variant hands it over explicitly.
const INSTRUMENTED: bool = cfg!(asan_instrumented);

#[repr(C)]
#[derive(Default)]
struct SanitizerShadowBounds {
    shadow_base: usize,
    shadow_limit: usize,
    memory_limit: usize,
}

extern "C" {
    fn __sanitizer_shadow_bounds() -> SanitizerShadowBounds;
}

fn report_bounds() -> i32 {
    let b = unsafe { __sanitizer_shadow_bounds() };
    println!("asan_smoke_rs: shadow_base  = 0x{:x}", b.shadow_base);
    println!("asan_smoke_rs: shadow_limit = 0x{:x}", b.shadow_limit);
    println!("asan_smoke_rs: memory_limit = 0x{:x}", b.memory_limit);
    if b.shadow_base == 0 || b.shadow_limit <= b.shadow_base {
        println!("asan_smoke_rs: FAIL no shadow region -- ASan is inert");
        return EXIT_INERT;
    }
    println!("asan_smoke_rs: PASS shadow region is mapped");
    0
}

// Safe rust bounds-checks the accesses these probes need to make, so both
// probes go through a raw pointer. That is the point: ASan is what covers the
// unsafe code this tree is full of, and an unsafe block is where a real defect
// would live.

fn probe_stack() -> i32 {
    let mut buf = [0u8; 16];
    let idx = env::args().count() + 19; // 20, opaque to the optimizer
    println!("asan_smoke_rs: writing buf[{}] of {}", idx, buf.len());
    let p = buf.as_mut_ptr();
    unsafe {
        p.add(idx).write_volatile(0xAA);
    }
    println!(
        "asan_smoke_rs: FAIL stack OOB was NOT caught (buf[0]={})",
        buf[0]
    );
    EXIT_INERT
}

fn probe_heap() -> i32 {
    let v: Vec<u8> = vec![0u8; 16];
    let p = v.as_ptr();
    drop(v);
    println!("asan_smoke_rs: reading freed block");
    let got = unsafe { p.read_volatile() };
    println!("asan_smoke_rs: FAIL heap UAF was NOT caught (p[0]={})", got);
    EXIT_INERT
}

fn main() {
    let what = env::args().nth(1).unwrap_or_else(|| "bounds".to_string());
    if !INSTRUMENTED {
        // Answer before probing, not after. An uninstrumented run would report a
        // zero shadow and walk away from both deliberate errors, which reads
        // exactly like an inert ASan -- and its stack write would be real
        // corruption of this frame rather than a caught one.
        println!(
            "asan_smoke_rs: SKIP built without ASan; select_variant does not \
             name this binary"
        );
        std::process::exit(EXIT_NOT_INSTRUMENTED);
    }
    let code = match what.as_str() {
        "bounds" => report_bounds(),
        "stack" => probe_stack(),
        "heap" => probe_heap(),
        _ => {
            println!("usage: asan_smoke_rs [bounds|stack|heap]");
            2
        }
    };
    std::process::exit(code);
}
