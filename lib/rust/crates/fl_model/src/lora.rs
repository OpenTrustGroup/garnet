// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `lora8`: the smallest model that still trains like a LoRA adapter.
//!
//! A frozen 8x8 linear layer `W0` is adapted by a rank-2 update `B·A`, and only
//! `A` (2x8) and `B` (8x2) are trained and shared, as a LoRA adapter is. The
//! edge's private data are 64 inputs labelled by a layer that differs from
//! `W0` by a hidden rank-2 change, so the adapter has something real to learn.
//! Everything comes from fixed seeds: every VM builds the same base layer and
//! the same data, and a run gives the same numbers every time.

use crate::Model;

/// The name `--model` takes and every blob carries.
pub const NAME: &str = "lora8";

/// Input and output width of the frozen layer.
const DIM: usize = 8;
/// Rank of the adapter.
const RANK: usize = 2;
/// The edge's local samples.
const SAMPLES: usize = 64;
/// Gradient-descent steps per round, and their size.
const STEPS: usize = 20;
const LEARNING_RATE: f32 = 1.0;

/// The trained parameters: `A` row-major (RANK x DIM), then `B` row-major
/// (DIM x RANK).
const PARAMS: usize = RANK * DIM + DIM * RANK;

/// A small deterministic generator (SplitMix64), so no crate is needed for
/// reproducible numbers.
struct Seeded(u64);

impl Seeded {
    /// A value in [-1, 1).
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }

    fn fill(&mut self, n: usize, scale: f32) -> Vec<f32> {
        (0..n).map(|_| self.next() * scale).collect()
    }
}

/// `out[i] = sum_j m[i][j] * v[j]` for a row-major `rows` x `cols` matrix.
fn mat_vec(m: &[f32], rows: usize, cols: usize, v: &[f32]) -> Vec<f32> {
    (0..rows).map(|i| (0..cols).map(|j| m[i * cols + j] * v[j]).sum()).collect()
}

pub struct Lora8 {
    /// The frozen base layer, DIM x DIM.
    base: Vec<f32>,
    /// Local inputs and their labels, SAMPLES x DIM each.
    inputs: Vec<Vec<f32>>,
    labels: Vec<Vec<f32>>,
}

impl Lora8 {
    pub fn new() -> Self {
        let mut seeded = Seeded(0x4f54_4720_4c6f_5241);
        let base = seeded.fill(DIM * DIM, 0.5);
        // The change the data were labelled with, which the adapter must find.
        let hidden_b = seeded.fill(DIM * RANK, 1.0);
        let hidden_a = seeded.fill(RANK * DIM, 1.0);
        let mut target = base.clone();
        for i in 0..DIM {
            for j in 0..DIM {
                target[i * DIM + j] +=
                    (0..RANK).map(|k| hidden_b[i * RANK + k] * hidden_a[k * DIM + j]).sum::<f32>();
            }
        }
        let inputs: Vec<Vec<f32>> = (0..SAMPLES).map(|_| seeded.fill(DIM, 1.0)).collect();
        let labels = inputs.iter().map(|x| mat_vec(&target, DIM, DIM, x)).collect();
        Lora8 { base, inputs, labels }
    }

    /// Splits a blob into `A` and `B`.
    fn decode(blob: &[u8]) -> Result<(Vec<f32>, Vec<f32>), String> {
        if blob.len() != PARAMS * 4 {
            return Err(format!("{} bytes, expected {}", blob.len(), PARAMS * 4));
        }
        let values: Vec<f32> = blob
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        if values.iter().any(|v| !v.is_finite()) {
            return Err("not finite".to_string());
        }
        let b = values[RANK * DIM..].to_vec();
        let mut a = values;
        a.truncate(RANK * DIM);
        Ok((a, b))
    }

    fn encode(a: &[f32], b: &[f32]) -> Vec<u8> {
        a.iter().chain(b).flat_map(|v| v.to_le_bytes()).collect()
    }

    /// The error of the adapted layer on each sample: `(W0 + B·A)·x - y`, with
    /// `A·x` alongside for the gradient.
    fn errors(&self, a: &[f32], b: &[f32]) -> Vec<(Vec<f32>, Vec<f32>)> {
        self.inputs
            .iter()
            .zip(&self.labels)
            .map(|(x, y)| {
                let ax = mat_vec(a, RANK, DIM, x);
                let bax = mat_vec(b, DIM, RANK, &ax);
                let wx = mat_vec(&self.base, DIM, DIM, x);
                let e = (0..DIM).map(|i| wx[i] + bax[i] - y[i]).collect();
                (e, ax)
            })
            .collect()
    }

    fn loss(&self, a: &[f32], b: &[f32]) -> f32 {
        let total: f32 =
            self.errors(a, b).iter().map(|(e, _)| e.iter().map(|v| v * v).sum::<f32>()).sum();
        total / (SAMPLES * DIM) as f32
    }
}

impl Model for Lora8 {
    fn name(&self) -> &'static str {
        NAME
    }

    /// The usual LoRA start: small `A`, zero `B`, so the adapter starts as a
    /// no-op on the base layer.
    fn initial(&self) -> Result<Vec<u8>, String> {
        let a = Seeded(0x4c6f_5241_2d69_6e69).fill(RANK * DIM, 0.5);
        Ok(Lora8::encode(&a, &[0.0; DIM * RANK]))
    }

    fn check(&self, blob: &[u8]) -> Result<(), String> {
        Lora8::decode(blob).map(|_| ())
    }

    fn evaluate(&self, global: &[u8]) -> Result<f32, String> {
        let (a, b) = Lora8::decode(global)?;
        Ok(self.loss(&a, &b))
    }

    /// Full-batch gradient descent on the mean squared error. With
    /// `e = (W0 + B·A)·x - y`, the gradients are `e·(A·x)^T` for `B` and
    /// `B^T·e·x^T` for `A`, averaged over the samples.
    fn train(&self, global: &[u8]) -> Result<(Vec<u8>, u32), String> {
        let (mut a, mut b) = Lora8::decode(global)?;
        let scale = 2.0 / (SAMPLES * DIM) as f32;
        for _ in 0..STEPS {
            let mut grad_a = vec![0.0; RANK * DIM];
            let mut grad_b = vec![0.0; DIM * RANK];
            for ((e, ax), x) in self.errors(&a, &b).iter().zip(&self.inputs) {
                for i in 0..DIM {
                    for k in 0..RANK {
                        grad_b[i * RANK + k] += e[i] * ax[k];
                    }
                }
                for k in 0..RANK {
                    let bte: f32 = (0..DIM).map(|i| b[i * RANK + k] * e[i]).sum();
                    for j in 0..DIM {
                        grad_a[k * DIM + j] += bte * x[j];
                    }
                }
            }
            for (p, g) in a.iter_mut().zip(&grad_a) {
                *p -= LEARNING_RATE * scale * g;
            }
            for (p, g) in b.iter_mut().zip(&grad_b) {
                *p -= LEARNING_RATE * scale * g;
            }
        }
        Ok((Lora8::encode(&a, &b), SAMPLES as u32))
    }

    /// FedAvg: the sample-weighted mean of the edges' `A` and of their `B`.
    /// With one edge this is that edge's adapter. With several, averaging `A`
    /// and `B` separately only approximates averaging the updates `B·A`, a
    /// known limit of federated LoRA that a real deployment has to address.
    /// The adapter is nothing but its values, so `global` adds nothing.
    fn aggregate(&self, _global: &[u8], updates: &[(Vec<u8>, u32)]) -> Result<Vec<u8>, String> {
        let total: u32 = updates.iter().map(|(_, n)| n).sum();
        if total == 0 {
            return Err("no samples".to_string());
        }
        let mut sum = vec![0.0f32; PARAMS];
        for (blob, samples) in updates {
            let (a, b) = Lora8::decode(blob)?;
            let share = *samples as f32 / total as f32;
            for (s, v) in sum.iter_mut().zip(a.iter().chain(&b)) {
                *s += share * v;
            }
        }
        Ok(Lora8::encode(&sum[..RANK * DIM], &sum[RANK * DIM..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_rounds_learn() {
        let model = Lora8::new();
        let mut global = model.initial().unwrap();
        let mut losses = vec![model.evaluate(&global).unwrap()];
        for _ in 0..3 {
            let update = model.train(&global).unwrap();
            global = model.aggregate(&global, &[update]).unwrap();
            losses.push(model.evaluate(&global).unwrap());
        }
        println!("losses {:?}", losses);
        assert!(losses.windows(2).all(|w| w[1] < w[0]), "{:?}", losses);
        assert!(losses[3] < 0.1 * losses[0], "{:?}", losses);
    }

    #[test]
    fn refuses_a_wrong_blob() {
        let model = Lora8::new();
        assert!(model.evaluate(&[0u8; 3]).is_err());
        let not_finite = Lora8::encode(&[f32::NAN; RANK * DIM], &[0.0; DIM * RANK]);
        assert!(model.evaluate(&not_finite).is_err());
    }
}
