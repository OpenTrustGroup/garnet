// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The model a federated-learning round trains, behind one trait.
//!
//! The round protocol never looks inside a model: it only moves the opaque
//! parameter blobs this trait produces and consumes. Another model, for
//! instance a LoRA adapter trained by llama.cpp, plugs in by implementing
//! [`Model`] and adding one arm to [`by_name`].

pub mod gguf;
pub mod lora;

/// What one federated-learning round needs from a model.
pub trait Model {
    /// The name carried with every blob, so a VM refuses another model's.
    fn name(&self) -> &'static str;

    /// The global parameters the first round starts from.
    fn initial(&self) -> Vec<u8>;

    /// Whether `blob` is a well-formed parameter blob of this model. A frame
    /// whose blob is not is skipped like any other bad frame, rather than
    /// failing the training run that receives it.
    fn check(&self, blob: &[u8]) -> Result<(), String>;

    /// The loss of `global` on this VM's local data. Only an edge has data.
    fn evaluate(&self, global: &[u8]) -> Result<f32, String>;

    /// Trains on this VM's local data, starting from `global`, and returns the
    /// trained parameters with the number of samples they were trained on.
    fn train(&self, global: &[u8]) -> Result<(Vec<u8>, u32), String>;

    /// Combines the edges' trained parameters and sample counts into the next
    /// global parameters.
    fn aggregate(&self, updates: &[(Vec<u8>, u32)]) -> Result<Vec<u8>, String>;
}

/// The models this program knows, by the name `--model` takes.
pub fn by_name(name: &str) -> Option<Box<dyn Model>> {
    match name {
        lora::NAME => Some(Box::new(lora::Lora8::new())),
        _ => None,
    }
}
