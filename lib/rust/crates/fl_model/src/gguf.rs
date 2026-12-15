// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Just enough of the GGUF file format to average models: the layout of a
//! GGUF file's F32 tensors, and FedAvg over files that share it.
//!
//! A GGUF file is a header (magic, version, tensor and key-value counts), the
//! key-value metadata, one descriptor per tensor (name, shape, type, offset),
//! padding to the file's alignment, and the tensors' data. See
//! https://github.com/ggml-org/ggml/blob/master/docs/gguf.md.
//!
//! Only version 3 and F32 tensors are accepted: llama.cpp trains F32 weights
//! only, so a model fine-tuned by it has no other kind.

use std::collections::HashSet;
use std::ops::Range;

const MAGIC: &[u8; 4] = b"GGUF";
const VERSION: u32 = 3;
/// ggml_type GGML_TYPE_F32.
const TYPE_F32: u32 = 0;
/// The data alignment when the metadata names none (`general.alignment`).
const DEFAULT_ALIGNMENT: u64 = 32;
/// GGUF metadata value types, as numbered by the format.
const VALUE_STRING: u32 = 8;
const VALUE_ARRAY: u32 = 9;
/// Bounds that keep a hostile file from making the parser allocate or loop
/// without end; real models are far below them.
const MAX_COUNT: u64 = 1 << 24;
const MAX_DIMS: u32 = 4;

/// Where each tensor's F32 values lie in a GGUF file.
#[derive(Debug, PartialEq)]
pub struct Layout {
    /// Every byte before the first tensor's data: header, metadata, tensor
    /// descriptors and padding.
    pub header_len: usize,
    /// Each tensor's name, dimensions and the byte range of its values in the
    /// file.
    pub tensors: Vec<(String, Vec<u64>, Range<usize>)>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).filter(|&end| end <= self.bytes.len());
        let end = end.ok_or_else(|| format!("truncated at byte {}", self.pos))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn count(&mut self) -> Result<u64, String> {
        let n = self.u64()?;
        if n > MAX_COUNT {
            return Err(format!("count {} is too large", n));
        }
        Ok(n)
    }

    fn string(&mut self) -> Result<String, String> {
        let n = self.count()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| "a string is not UTF-8".to_string())
    }

    /// Skips one metadata value of type `kind`, returning it if it is the
    /// unsigned integer `general.alignment` would be.
    fn value(&mut self, kind: u32) -> Result<Option<u64>, String> {
        let fixed = match kind {
            0 | 1 | 7 => 1,  // u8, i8, bool
            2 | 3 => 2,      // u16, i16
            4 | 5 | 6 => 4,  // u32, i32, f32
            10 | 11 | 12 => 8, // u64, i64, f64
            VALUE_STRING => {
                self.string()?;
                return Ok(None);
            }
            VALUE_ARRAY => {
                let element = self.u32()?;
                if element == VALUE_ARRAY {
                    return Err("nested arrays are not supported".to_string());
                }
                for _ in 0..self.count()? {
                    self.value(element)?;
                }
                return Ok(None);
            }
            other => return Err(format!("unknown metadata type {}", other)),
        };
        let bytes = self.take(fixed)?;
        Ok(match kind {
            4 => Some(u32::from_le_bytes(bytes.try_into().unwrap()) as u64),
            10 => Some(u64::from_le_bytes(bytes.try_into().unwrap())),
            _ => None,
        })
    }
}

/// Reads the layout of a GGUF file, refusing anything but version 3 with F32
/// tensors that lie inside the file.
pub fn layout(bytes: &[u8]) -> Result<Layout, String> {
    let mut r = Reader { bytes, pos: 0 };
    if r.take(4)? != MAGIC {
        return Err("not a GGUF file".to_string());
    }
    let version = r.u32()?;
    if version != VERSION {
        return Err(format!("GGUF version {} is not {}", version, VERSION));
    }
    let n_tensors = r.count()?;
    let n_kv = r.count()?;
    let mut alignment = DEFAULT_ALIGNMENT;
    for _ in 0..n_kv {
        let key = r.string()?;
        let kind = r.u32()?;
        let value = r.value(kind)?;
        if key == "general.alignment" {
            alignment = value.ok_or("general.alignment is not an unsigned integer")?;
        }
    }
    if alignment == 0 || !alignment.is_power_of_two() {
        return Err(format!("alignment {} is not a power of two", alignment));
    }
    let mut descriptors = Vec::new();
    let mut names = HashSet::new();
    for _ in 0..n_tensors {
        let name = r.string()?;
        let n_dims = r.u32()?;
        if n_dims == 0 || n_dims > MAX_DIMS {
            return Err(format!("tensor {} has {} dimensions", name, n_dims));
        }
        let mut elements: u64 = 1;
        let mut dims = Vec::with_capacity(n_dims as usize);
        for _ in 0..n_dims {
            let dim = r.u64()?;
            elements = elements.checked_mul(dim).ok_or("a tensor is too large")?;
            dims.push(dim);
        }
        let kind = r.u32()?;
        if kind != TYPE_F32 {
            return Err(format!("tensor {} is ggml type {}, not F32", name, kind));
        }
        let offset = r.u64()?;
        if offset % alignment != 0 {
            return Err(format!("tensor {} is not aligned", name));
        }
        if !names.insert(name.clone()) {
            return Err(format!("tensor {} appears twice", name));
        }
        descriptors.push((name, dims, offset, elements));
    }
    let header_len = (r.pos as u64 + alignment - 1) / alignment * alignment;
    let mut tensors = Vec::with_capacity(descriptors.len());
    for (name, dims, offset, elements) in descriptors {
        let start = header_len.checked_add(offset);
        let end = elements.checked_mul(4).and_then(|len| start?.checked_add(len));
        match (start, end) {
            (Some(start), Some(end)) if end <= bytes.len() as u64 => {
                tensors.push((name, dims, start as usize..end as usize))
            }
            _ => return Err(format!("tensor {} lies outside the file", name)),
        }
    }
    let mut ranges: Vec<&Range<usize>> = tensors.iter().map(|(_, _, range)| range).collect();
    ranges.sort_by_key(|range| range.start);
    if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return Err("two tensors overlap".to_string());
    }
    Ok(Layout { header_len: header_len as usize, tensors })
}

/// FedAvg over GGUF files of one model, written into `template`: each tensor
/// value of `template` becomes the mean of that value in every model, weighted
/// by the model's sample count. Everything else in the result, header and
/// metadata, is `template`'s. The models must have `template`'s tensors, by
/// name and dimensions; tensors are matched by name, as files written by
/// different programs may order and place them differently.
pub fn average(template: &[u8], models: &[(Vec<u8>, u32)]) -> Result<Vec<u8>, String> {
    if models.is_empty() {
        return Err("no models to average".to_string());
    }
    let first_layout = layout(template)?;
    // Where each of the first file's tensors lies in every file.
    let mut places: Vec<Vec<usize>> = vec![Vec::new(); first_layout.tensors.len()];
    for (model, _) in models {
        let tensors = layout(model)?.tensors;
        if tensors.len() != first_layout.tensors.len() {
            return Err("the models do not have the same tensors".to_string());
        }
        for (i, (name, dims, _)) in first_layout.tensors.iter().enumerate() {
            let other = tensors
                .iter()
                .find(|(other, _, _)| other == name)
                .filter(|(_, other, _)| other == dims)
                .ok_or_else(|| format!("tensor {} differs between the models", name))?;
            places[i].push(other.2.start);
        }
    }
    let total: f64 = models.iter().map(|(_, samples)| *samples as f64).sum();
    if total <= 0.0 {
        return Err("the models were trained on no samples".to_string());
    }
    let mut out = template.to_vec();
    for ((_, _, range), starts) in first_layout.tensors.iter().zip(&places) {
        for offset in (0..range.len()).step_by(4) {
            let mut sum = 0.0f64;
            for ((model, samples), start) in models.iter().zip(starts) {
                let at = start + offset;
                let value = f32::from_le_bytes(model[at..at + 4].try_into().unwrap());
                sum += value as f64 * *samples as f64;
            }
            let at = range.start + offset;
            out[at..at + 4].copy_from_slice(&((sum / total) as f32).to_le_bytes());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    /// A GGUF file with a string array (as tokenizers have), an alignment of
    /// `alignment` and two F32 tensors holding `a` and `b`.
    fn model(alignment: u32, a: [f32; 3], b: [f32; 2]) -> Vec<u8> {
        model_ordered(alignment, a, b, false)
    }

    /// As [`model`], with the descriptors in the other order if `b_first`
    /// (the data stays where it is).
    fn model_ordered(alignment: u32, a: [f32; 3], b: [f32; 2], b_first: bool) -> Vec<u8> {
        let mut out = b"GGUF".to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        string(&mut out, "tokenizer.ggml.tokens");
        out.extend_from_slice(&VALUE_ARRAY.to_le_bytes());
        out.extend_from_slice(&VALUE_STRING.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        string(&mut out, "<s>");
        string(&mut out, "hi");
        string(&mut out, "general.alignment");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&alignment.to_le_bytes());
        let b_offset = (12 + alignment as u64 - 1) / alignment as u64 * alignment as u64;
        let mut descriptors = [("a", 3u64, 0u64), ("b", 2, b_offset)];
        if b_first {
            descriptors.reverse();
        }
        for (name, dims, offset) in descriptors {
            string(&mut out, name);
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&dims.to_le_bytes());
            out.extend_from_slice(&TYPE_F32.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
        }
        while out.len() % alignment as usize != 0 {
            out.push(0);
        }
        let data = out.len();
        out.resize(data + b_offset as usize + 8, 0);
        for (i, v) in a.iter().enumerate() {
            out[data + 4 * i..data + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        let at = data + b_offset as usize;
        for (i, v) in b.iter().enumerate() {
            out[at + 4 * i..at + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn values(bytes: &[u8]) -> Vec<f32> {
        let l = layout(bytes).unwrap();
        l.tensors
            .iter()
            .flat_map(|(_, _, r)| bytes[r.clone()].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())))
            .collect()
    }

    #[test]
    fn reads_the_layout() {
        let m = model(32, [1.0, 2.0, 3.0], [4.0, 5.0]);
        let l = layout(&m).unwrap();
        assert_eq!(l.header_len % 32, 0);
        assert_eq!(l.tensors[0], ("a".to_string(), vec![3], l.header_len..l.header_len + 12));
        assert_eq!(l.tensors[1].0, "b");
        assert_eq!(values(&m), vec![1.0, 2.0, 3.0, 4.0, 5.0]);
    }

    #[test]
    fn honours_the_alignment() {
        let m = model(64, [1.0, 2.0, 3.0], [4.0, 5.0]);
        assert_eq!(layout(&m).unwrap().header_len % 64, 0);
        assert_eq!(values(&m), vec![1.0, 2.0, 3.0, 4.0, 5.0]);
    }

    #[test]
    fn averages_weighted_by_samples() {
        let x = model(32, [1.0, 2.0, 3.0], [4.0, 5.0]);
        let y = model(32, [4.0, 5.0, 6.0], [7.0, 8.0]);
        let avg = average(&x, &[(x.clone(), 1), (y, 2)]).unwrap();
        assert_eq!(values(&avg), vec![3.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(avg[..layout(&x).unwrap().header_len], x[..layout(&x).unwrap().header_len]);
    }

    #[test]
    fn matches_tensors_by_name() {
        let x = model(32, [1.0, 2.0, 3.0], [4.0, 5.0]);
        let y = model_ordered(32, [3.0, 4.0, 5.0], [6.0, 7.0], true);
        let avg = average(&x, &[(x.clone(), 1), (y, 1)]).unwrap();
        assert_eq!(values(&avg), vec![2.0, 3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn one_model_averages_to_itself() {
        let x = model(32, [1.5, -2.0, 3.25], [0.0, 1e-3]);
        assert_eq!(average(&x, &[(x.clone(), 7)]).unwrap(), x);
    }

    #[test]
    fn refuses_bad_files() {
        let x = model(32, [1.0, 2.0, 3.0], [4.0, 5.0]);
        assert!(layout(b"nope").is_err());
        assert!(layout(&x[..x.len() - 1]).is_err());
        let mut v2 = x.clone();
        v2[4] = 2;
        assert!(layout(&v2).is_err());
        assert!(average(&x, &[]).is_err());
        assert!(average(&x, &[(x.clone(), 0)]).is_err());
        // The same tensors at another alignment are the same model...
        let realigned = model(64, [1.0, 2.0, 3.0], [4.0, 5.0]);
        assert!(average(&x, &[(x.clone(), 1), (realigned, 1)]).is_ok());
        // ...but not a file whose tensor "b" is called "c".
        let mut renamed = x.clone();
        let name_b = [&1u64.to_le_bytes()[..], b"b"].concat();
        let at = renamed.windows(9).rposition(|w| w == &name_b[..]).unwrap();
        renamed[at + 8] = b'c';
        assert!(average(&x, &[(x.clone(), 1), (renamed.clone(), 1)]).is_err());
        // A file with two tensors of one name is refused outright.
        let mut twice = x.clone();
        let name_a = [&1u64.to_le_bytes()[..], b"a"].concat();
        let at = twice.windows(9).position(|w| w == &name_a[..]).unwrap();
        let at_b = twice.windows(9).rposition(|w| w == &name_b[..]).unwrap();
        twice[at_b + 8] = twice[at + 8];
        assert!(layout(&twice).is_err());
    }

    /// A GGUF file with one F32 tensor "w" of dimensions `dims`, all zero.
    fn matrix(dims: [u64; 2]) -> Vec<u8> {
        let mut out = b"GGUF".to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        string(&mut out, "w");
        out.extend_from_slice(&2u32.to_le_bytes());
        for dim in dims {
            out.extend_from_slice(&dim.to_le_bytes());
        }
        out.extend_from_slice(&TYPE_F32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        while out.len() % 32 != 0 {
            out.push(0);
        }
        out.resize(out.len() + 4 * (dims[0] * dims[1]) as usize, 0);
        out
    }

    #[test]
    fn refuses_a_transposed_tensor() {
        // Same name and size, other dimensions: averaging them value by value
        // would mix up rows and columns.
        let wide = matrix([2, 3]);
        assert!(average(&wide, &[(wide.clone(), 1)]).is_ok());
        assert!(average(&wide, &[(matrix([3, 2]), 1)]).is_err());
    }

    #[test]
    fn keeps_the_templates_metadata() {
        // The result is the template with averaged values, whatever the
        // models' own headers: here a model at another alignment.
        let template = model(32, [0.0, 0.0, 0.0], [0.0, 0.0]);
        let update = model(64, [2.0, 4.0, 6.0], [8.0, 10.0]);
        let avg = average(&template, &[(update, 1)]).unwrap();
        let header = layout(&template).unwrap().header_len;
        assert_eq!(avg[..header], template[..header]);
        assert_eq!(values(&avg), vec![2.0, 4.0, 6.0, 8.0, 10.0]);
    }

    #[test]
    fn refuses_a_huge_count() {
        let mut x = model(32, [1.0, 2.0, 3.0], [4.0, 5.0]);
        x[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(layout(&x).is_err());
    }
}
