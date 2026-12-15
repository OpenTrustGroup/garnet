// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The model a federated-learning round trains, behind one trait.
//!
//! The round protocol never looks inside a model: it only moves the opaque
//! parameter blobs this trait produces and consumes. A model plugs in by
//! implementing [`Model`] and adding one arm to [`by_name`]: [`lora`] is a tiny
//! LoRA adapter computed here, [`llama`] a llama.cpp model the guest's
//! `fl_llama` fine-tunes.

pub mod gguf;
pub mod llama;
pub mod lora;

use std::time::Duration;

/// What one federated-learning round needs from a model.
pub trait Model {
    /// The name carried with every blob, so a VM refuses another model's.
    fn name(&self) -> &'static str;

    /// The global parameters the first round starts from.
    fn initial(&self) -> Result<Vec<u8>, String>;

    /// Whether `blob` is a well-formed parameter blob of this model. A frame
    /// whose blob is not is skipped like any other bad frame, rather than
    /// failing the training run that receives it.
    fn check(&self, blob: &[u8]) -> Result<(), String>;

    /// The loss of `global` on this VM's local data. Only an edge has data.
    fn evaluate(&self, global: &[u8]) -> Result<f32, String>;

    /// The loss of `global` on data this VM does not train on, if it has any:
    /// a falling loss on the training data alone may be memorization.
    fn evaluate_heldout(&self, _global: &[u8]) -> Option<Result<f32, String>> {
        None
    }

    /// Trains on this VM's local data, starting from `global`, and returns the
    /// trained parameters with the number of samples they were trained on.
    fn train(&self, global: &[u8]) -> Result<(Vec<u8>, u32), String>;

    /// Combines the edges' trained parameters and sample counts into the next
    /// global parameters. `global` is the round's global model, whose form
    /// (anything besides the trained values) the result keeps, so an edge
    /// cannot change it.
    fn aggregate(&self, global: &[u8], updates: &[(Vec<u8>, u32)]) -> Result<Vec<u8>, String>;

    /// How long the aggregator should wait for what an edge sends only after
    /// a model step (its update, after training; its acknowledgement of the
    /// final model, after evaluating it), if longer than fl_vm's usual wait.
    /// None for a model whose steps are quick.
    fn step_budget(&self) -> Option<Duration> {
        None
    }
}

/// The models this program knows, by the name `--model` takes.
pub fn by_name(name: &str) -> Option<Box<dyn Model>> {
    match name {
        lora::NAME => Some(Box::new(lora::Lora8::new())),
        llama::NAME => Some(Box::new(llama::Llama::in_guest())),
        _ => None,
    }
}
