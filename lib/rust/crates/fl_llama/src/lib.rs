// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `llama-ffi`: the model of [`fl_model::llama`], trained and evaluated by
//! llama.cpp in this process instead of by the program `fl_llama`.
//!
//! Both take the same step, `fl_llama_step()`
//! (//garnet/bin/key_manager/fl_llama), so they compute the same model. What
//! differs is what a failure costs: an assertion that fails inside llama.cpp
//! aborts this process, with the session and keys it holds, and a step that
//! runs over is asked to stop between two operations rather than killed.

use std::ffi::{c_char, c_void, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Instant;

use fl_model::llama::{Llama, Request, Step};

pub const NAME: &str = "llama-ffi";

/// The model as the federated-learning guests run it.
pub fn in_guest() -> Llama {
    Llama::in_guest_with(NAME, Box::new(InProcess))
}

/// fl_llama_step.h's FL_LLAMA_CTX and FL_LLAMA_THREADS.
const CTX: u32 = 256;
const THREADS: i32 = 1;

/// The stack of the thread a step runs on: what a program's main thread has.
/// llama.cpp was written for that, not for a runtime's smaller worker stacks.
const STACK_SIZE: usize = 8 * 1024 * 1024;

/// fl_llama_args_t in fl_llama_step.h.
#[repr(C)]
struct Args {
    model: *const c_char,
    data: *const c_char,
    out: *const c_char,
    ctx: u32,
    epochs: u32,
    learning_rate: f32,
    threads: i32,
    cancelled: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    user_data: *mut c_void,
}

/// fl_llama_result_t in fl_llama_step.h.
#[repr(C)]
#[derive(Default)]
struct Outcome {
    loss: f64,
    samples: i64,
}

// fl_llama_step.cc checks the same sizes.
const _: () = assert!(std::mem::size_of::<Args>() == 56);
const _: () = assert!(std::mem::size_of::<Outcome>() == 16);

extern "C" {
    fn fl_llama_step(
        args: *const Args,
        result: *mut Outcome,
        error: *mut c_char,
        error_size: usize,
    ) -> i32;
}

/// Whether the deadline `user_data` points at has passed.
unsafe extern "C" fn past_deadline(user_data: *mut c_void) -> i32 {
    // SAFETY: take_step() passes a pointer to an Instant that outlives the call.
    let deadline = unsafe { &*(user_data as *const Instant) };
    (Instant::now() >= *deadline) as i32
}

/// The step as a call into llama.cpp.
pub struct InProcess;

impl Step for InProcess {
    fn run(&self, request: &Request, _work: &Path) -> Result<(f32, u32), String> {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("fl_llama".to_string())
                .stack_size(STACK_SIZE)
                .spawn_scoped(scope, || take_step(request))
                .map_err(|e| format!("start the llama.cpp thread: {}", e))?
                .join()
                .map_err(|_| "the llama.cpp thread panicked".to_string())?
        })
    }
}

fn c_path(path: &Path) -> Result<CString, String> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("a NUL in the path {}", path.display()))
}

fn take_step(request: &Request) -> Result<(f32, u32), String> {
    let model = c_path(request.model)?;
    let data = c_path(request.data)?;
    let out = request.train.as_ref().map(|train| c_path(train.out)).transpose()?;
    let mut deadline = Instant::now() + request.timeout;
    let args = Args {
        model: model.as_ptr(),
        data: data.as_ptr(),
        out: out.as_ref().map_or(std::ptr::null(), |out| out.as_ptr()),
        ctx: CTX,
        epochs: request.train.as_ref().map_or(0, |train| train.epochs),
        learning_rate: request.train.as_ref().map_or(0.0, |train| train.learning_rate),
        threads: THREADS,
        cancelled: Some(past_deadline),
        user_data: &mut deadline as *mut Instant as *mut c_void,
    };
    let mut outcome = Outcome::default();
    let mut error = [0u8; 4096];
    // SAFETY: the declarations above are fl_llama_step.h's; every pointer in
    // `args` is to a value that lives past the call, which keeps none of them;
    // and the function writes at most error.len() bytes, NUL included.
    let status = unsafe {
        fl_llama_step(&args, &mut outcome, error.as_mut_ptr() as *mut c_char, error.len())
    };
    if status != 0 {
        let why = CStr::from_bytes_until_nul(&error)
            .map(|why| why.to_string_lossy().trim_end().replace('\n', " | "))
            .unwrap_or_default();
        if Instant::now() >= deadline {
            return Err(format!("llama.cpp ran over {:?}: {}", request.timeout, why));
        }
        return Err(format!("llama.cpp: {}", why));
    }
    let samples = u32::try_from(outcome.samples)
        .map_err(|_| format!("implausible sample count {}", outcome.samples))?;
    let loss = outcome.loss as f32;
    if !loss.is_finite() || samples == 0 {
        return Err(format!("implausible result: loss {} samples {}", loss, samples));
    }
    Ok((loss, samples))
}
