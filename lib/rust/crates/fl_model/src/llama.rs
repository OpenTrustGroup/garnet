// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `llama`: a llama.cpp model, fine-tuned whole in the guest.
//!
//! The model starts as stories260K (//third_party/llama.cpp/otg/models), a
//! Llama 2 architecture model of 292,800 parameters; its parameters travel as
//! the GGUF file llama.cpp writes. A [`Step`] trains or evaluates it. The one
//! here, [`Tool`], runs the program `fl_llama`
//! (//garnet/bin/key_manager/fl_llama), which prints one line:
//!
//!   fl-llama: loss <mean cross-entropy per token> samples <windows>
//!
//! //garnet/lib/rust/crates/fl_llama has the other, which calls llama.cpp in
//! this process, for the model `llama-ffi`.
//!
//! Aggregation is FedAvg over the files' tensors ([`crate::gguf`]). Upstream
//! llama.cpp can train whole models only, not LoRA adapters, so each round
//! moves the whole model (1.2 MB) rather than an adapter.
//!
//! An edge trains on `fl_llama_edge.txt` and is also measured on
//! `fl_llama_heldout.txt`, short stories it never trains on. Everything comes
//! from the guest's utility romfs, mounted at /test_utils.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::{gguf, Model};

pub const NAME: &str = "llama";

/// Where the guest's utility romfs is mounted.
const TEST_UTILS: &str = "/test_utils";

/// One epoch over the local text per round, at a learning rate that makes up
/// for it: a round under TCG is a few minutes, and three rounds take the
/// local loss from 1.72 to 0.98 (on held-out stories it stays near 1.55).
const EPOCHS: u32 = 1;
const LEARNING_RATE: f32 = 3e-4;

/// How long one step may take before it is stopped: training under TCG takes
/// about 140 s, an evaluation about 40 s. A round's three steps together stay
/// inside the aggregator's wait for the update (STEP_BUDGET), so a step that
/// hangs is reported by the edge.
const STEP_TIMEOUT: Duration = Duration::from_secs(280);

/// What the aggregator waits for an edge's model steps: see step_budget().
const STEP_BUDGET: Duration = Duration::from_secs(900);

/// One step to take on a model file.
pub struct Request<'a> {
    pub model: &'a Path,
    pub data: &'a Path,
    /// None evaluates the model on the text, changing nothing.
    pub train: Option<Training<'a>>,
    /// The step must fail once it has taken this long.
    pub timeout: Duration,
}

pub struct Training<'a> {
    /// Where the trained model goes.
    pub out: &'a Path,
    pub epochs: u32,
    pub learning_rate: f32,
}

/// What trains and evaluates a llama.cpp model.
pub trait Step {
    /// Takes the step and returns the loss and the number of windows of text
    /// it went through. `work` is a directory for files of its own, which it
    /// removes.
    fn run(&self, request: &Request, work: &Path) -> Result<(f32, u32), String>;
}

/// The model's step and files, and where it keeps the files it hands the step.
pub struct Llama {
    name: &'static str,
    step: Box<dyn Step>,
    base_model: PathBuf,
    data: PathBuf,
    heldout: PathBuf,
    work: PathBuf,
    timeout: Duration,
    /// The base model's tensors, names and dimensions, which every blob of
    /// this model must have; read on first use.
    shape: OnceLock<Result<Vec<(String, Vec<u64>)>, String>>,
}

impl Llama {
    /// The model as the federated-learning guests run it, from /test_utils,
    /// with `fl_llama` for its steps.
    pub fn in_guest() -> Self {
        let tool = Tool { path: Path::new(TEST_UTILS).join("fl_llama") };
        Llama::in_guest_with(NAME, Box::new(tool))
    }

    /// As in_guest(), under another name and with another step.
    pub fn in_guest_with(name: &'static str, step: Box<dyn Step>) -> Self {
        let utils = Path::new(TEST_UTILS);
        Llama::with_paths(
            name,
            step,
            utils.join("stories260K.gguf"),
            utils.join("fl_llama_edge.txt"),
            utils.join("fl_llama_heldout.txt"),
            std::env::temp_dir().join(format!("fl_llama.{}", std::process::id())),
        )
    }

    /// The model with its step, base model, local and held-out text, and a
    /// directory of its own for the files it hands the step.
    pub fn with_paths(
        name: &'static str,
        step: Box<dyn Step>,
        base_model: PathBuf,
        data: PathBuf,
        heldout: PathBuf,
        work: PathBuf,
    ) -> Self {
        let shape = OnceLock::new();
        Llama { name, step, base_model, data, heldout, work, timeout: STEP_TIMEOUT, shape }
    }

    /// The model with a time limit of its own for each step.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn shape(&self) -> Result<&Vec<(String, Vec<u64>)>, String> {
        self.shape
            .get_or_init(|| {
                let base = fs::read(&self.base_model)
                    .map_err(|e| format!("read {}: {}", self.base_model.display(), e))?;
                Ok(shape_of(&gguf::layout(&base)?))
            })
            .as_ref()
            .map_err(|e| e.clone())
    }

    /// Writes `global` where the step can read it.
    fn stage(&self, global: &[u8]) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.work)
            .map_err(|e| format!("create {}: {}", self.work.display(), e))?;
        let path = self.work.join("global.gguf");
        fs::write(&path, global).map_err(|e| format!("write {}: {}", path.display(), e))?;
        Ok(path)
    }

    fn evaluate_on(&self, global: &[u8], data: &Path) -> Result<f32, String> {
        let model = self.stage(global)?;
        let request = Request { model: &model, data, train: None, timeout: self.timeout };
        let result = self.step.run(&request, &self.work);
        let _ = fs::remove_file(&model);
        result.map(|(loss, _)| loss)
    }
}

/// The step as a program, `fl_llama`: what goes wrong in llama.cpp ends the
/// program and not this process.
pub struct Tool {
    pub path: PathBuf,
}

impl Step for Tool {
    /// Runs the program and returns the loss and sample count it prints. A
    /// run that outlasts the time limit is killed. Its output goes to files in
    /// the work directory, which no pipe can fill.
    fn run(&self, request: &Request, work: &Path) -> Result<(f32, u32), String> {
        fs::create_dir_all(work).map_err(|e| format!("create {}: {}", work.display(), e))?;
        let out_path = work.join("tool.out");
        let err_path = work.join("tool.err");
        let file = |path: &Path| {
            fs::File::create(path).map_err(|e| format!("create {}: {}", path.display(), e))
        };
        let remove_output = || {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
        };
        let spawned = file(&out_path)
            .and_then(|out| Ok((out, file(&err_path)?)))
            .and_then(|(out, err)| {
                let mut command = Command::new(&self.path);
                command
                    .arg(if request.train.is_some() { "train" } else { "eval" })
                    .arg("--model")
                    .arg(request.model)
                    .arg("--data")
                    .arg(request.data);
                if let Some(train) = &request.train {
                    command
                        .arg("--out")
                        .arg(train.out)
                        .arg("--epochs")
                        .arg(train.epochs.to_string())
                        .arg("--lr")
                        .arg(train.learning_rate.to_string());
                }
                command
                    .stdout(Stdio::from(out))
                    .stderr(Stdio::from(err))
                    .spawn()
                    .map_err(|e| format!("run {}: {}", self.path.display(), e))
            });
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                remove_output();
                return Err(e);
            }
        };
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if started.elapsed() < request.timeout => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "{} ran over {:?}: {}",
                        self.path.display(),
                        request.timeout,
                        tail(&fs::read_to_string(&err_path).unwrap_or_default())
                    ));
                }
                Err(e) => break Err(format!("wait for {}: {}", self.path.display(), e)),
            }
        };
        let stdout = fs::read_to_string(&out_path).unwrap_or_default();
        let stderr = fs::read_to_string(&err_path).unwrap_or_default();
        remove_output();
        let status = status?;
        if !status.success() {
            return Err(format!("{} {}: {}", self.path.display(), status, tail(&stderr)));
        }
        parse_result(&stdout)
    }
}

/// The last lines of a tool's stderr, for an error message.
fn tail(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().rev().take(5).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// Each tensor's name and dimensions, by name: llama.cpp saves a model's
/// tensors in an order of its own, not the order of the file it loaded.
fn shape_of(layout: &gguf::Layout) -> Vec<(String, Vec<u64>)> {
    let mut shape: Vec<(String, Vec<u64>)> =
        layout.tensors.iter().map(|(name, dims, _)| (name.clone(), dims.clone())).collect();
    shape.sort();
    shape
}

/// The loss and sample count in `fl_llama`'s output.
fn parse_result(stdout: &str) -> Result<(f32, u32), String> {
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("fl-llama: loss "))
        .ok_or_else(|| format!("no result in {:?}", stdout))?;
    let (loss, samples) = line
        .split_once(" samples ")
        .ok_or_else(|| format!("malformed result {:?}", line))?;
    let loss: f32 = loss.trim().parse().map_err(|_| format!("malformed loss {:?}", loss))?;
    let samples: u32 =
        samples.trim().parse().map_err(|_| format!("malformed sample count {:?}", samples))?;
    if !loss.is_finite() || samples == 0 {
        return Err(format!("implausible result {:?}", line));
    }
    Ok((loss, samples))
}

impl Model for Llama {
    fn name(&self) -> &'static str {
        self.name
    }

    fn initial(&self) -> Result<Vec<u8>, String> {
        let blob = fs::read(&self.base_model)
            .map_err(|e| format!("read {}: {}", self.base_model.display(), e))?;
        self.check(&blob)?;
        Ok(blob)
    }

    /// A blob of this model is a GGUF file with the base model's tensors,
    /// names and dimensions, every value of them finite. Their order and places in
    /// the file may differ: llama.cpp writes them its own way when it saves a
    /// model.
    fn check(&self, blob: &[u8]) -> Result<(), String> {
        let layout = gguf::layout(blob)?;
        if &shape_of(&layout) != self.shape()? {
            return Err("not the tensors of this model".to_string());
        }
        for (name, _, range) in &layout.tensors {
            if blob[range.clone()]
                .chunks(4)
                .any(|v| !f32::from_le_bytes(v.try_into().unwrap()).is_finite())
            {
                return Err(format!("tensor {} has a value that is not finite", name));
            }
        }
        Ok(())
    }

    fn evaluate(&self, global: &[u8]) -> Result<f32, String> {
        self.evaluate_on(global, &self.data)
    }

    fn evaluate_heldout(&self, global: &[u8]) -> Option<Result<f32, String>> {
        Some(self.evaluate_on(global, &self.heldout))
    }

    fn train(&self, global: &[u8]) -> Result<(Vec<u8>, u32), String> {
        let model = self.stage(global)?;
        let trained = self.work.join("trained.gguf");
        let training =
            Training { out: &trained, epochs: EPOCHS, learning_rate: LEARNING_RATE };
        let request = Request {
            model: &model,
            data: &self.data,
            train: Some(training),
            timeout: self.timeout,
        };
        let result = self
            .step
            .run(&request, &self.work)
            .and_then(|(_, samples)| {
                let blob = fs::read(&trained)
                    .map_err(|e| format!("read {}: {}", trained.display(), e))?;
                self.check(&blob)?;
                Ok((blob, samples))
            });
        let _ = fs::remove_file(&model);
        let _ = fs::remove_file(&trained);
        result
    }

    /// FedAvg written into the round's global model, so the result keeps the
    /// global's metadata (hyperparameters, tokenizer) whatever an update's
    /// header says.
    fn aggregate(&self, global: &[u8], updates: &[(Vec<u8>, u32)]) -> Result<Vec<u8>, String> {
        gguf::average(global, updates)
    }

    /// A round's steps take about 220 s under TCG, each of them stopped after
    /// STEP_TIMEOUT, so three of them fit with room.
    fn step_budget(&self) -> Option<Duration> {
        Some(STEP_BUDGET)
    }
}

impl Drop for Llama {
    /// The work directory is the process's own: remove it when the model goes.
    /// (fl_vm exits on a failure without dropping it; its files are then left
    /// behind, in a guest the test stops.)
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.work);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Mutex, MutexGuard};

    /// Held by every test that writes and runs a fake tool. Tests run in
    /// threads of one process, and a fork for one test's tool, before its
    /// exec, also holds open another test's tool as it is being written, which
    /// then fails to run (ETXTBSY).
    static TOOL: Mutex<()> = Mutex::new(());

    fn serialize() -> MutexGuard<'static, ()> {
        TOOL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parses_the_result_line() {
        assert_eq!(parse_result("x\nfl-llama: loss 1.500000 samples 6\n"), Ok((1.5, 6)));
        assert!(parse_result("").is_err());
        assert!(parse_result("fl-llama: loss nan samples 6").is_err());
        assert!(parse_result("fl-llama: loss 1.0 samples 0").is_err());
        assert!(parse_result("fl-llama: loss 1.0").is_err());
    }

    /// A stand-in for fl_llama: `eval` prints a loss that depends on the
    /// data file's name, `train` copies the model to --out, a data file named
    /// "fail..." makes it fail and "slow..." makes it hang. The tests that run
    /// it are Linux's only: the Fuchsia target, where this crate's tests also
    /// run, has no /bin/sh and cannot exec a script. There, the real fl_llama
    /// path is what target.guest.fl_llama_round exercises.
    const FAKE_TOOL: &str = r#"#!/bin/sh
cmd=$1; shift
while [ $# -gt 0 ]; do
  case $1 in
    --model) model=$2 ;; --data) data=$2 ;; --out) out=$2 ;;
  esac
  shift 2
done
case $data in *fail*) echo "fl_llama: no" >&2; exit 1 ;;
  *slow*) echo "fl_llama: slow" >&2; exec sleep 30 ;; esac
case $cmd in
  eval) case $data in *heldout*) echo "fl-llama: loss 2.5 samples 2" ;;
                      *) echo "fl-llama: loss 1.25 samples 6" ;; esac ;;
  train) cp "$model" "$out" && echo "fl-llama: loss 1.0 samples 6" ;;
esac
"#;

    fn fixture(name: &str, data: &str) -> (Llama, PathBuf) {
        let dir = std::env::temp_dir().join(format!("fl_model_llama_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("fl_llama");
        fs::write(&tool, FAKE_TOOL).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let llama = Llama::with_paths(
            NAME,
            Box::new(Tool { path: tool }),
            dir.join("base.gguf"),
            dir.join(data),
            dir.join("heldout.txt"),
            dir.join("work"),
        );
        (llama, dir)
    }

    /// A GGUF file with no metadata and one F32 tensor of `n` values.
    fn tiny_gguf(n: u64) -> Vec<u8> {
        let mut out = b"GGUF".to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes());
        out.push(b'w');
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        while out.len() % 32 != 0 {
            out.push(0);
        }
        out.resize(out.len() + 4 * n as usize, 0);
        out
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn evaluates_trains_and_cleans_up() {
        let _tool = serialize();
        let (llama, dir) = fixture("ok", "edge.txt");
        let model = tiny_gguf(4);
        fs::write(dir.join("base.gguf"), &model).unwrap();
        assert_eq!(llama.initial().unwrap(), model);
        assert_eq!(llama.evaluate(&model), Ok(1.25));
        assert_eq!(llama.evaluate_heldout(&model), Some(Ok(2.5)));
        assert_eq!(llama.train(&model), Ok((model.clone(), 6)));
        assert_eq!(fs::read_dir(dir.join("work")).unwrap().count(), 0, "work files left");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn reports_a_failing_tool() {
        let _tool = serialize();
        let (llama, dir) = fixture("fail", "fail.txt");
        fs::write(dir.join("base.gguf"), tiny_gguf(1)).unwrap();
        let err = llama.evaluate(&tiny_gguf(1)).unwrap_err();
        assert!(err.contains("fl_llama: no"), "{}", err);
        assert!(llama.train(&tiny_gguf(1)).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_another_shape_and_non_finite_values() {
        let _tool = serialize();
        let (llama, dir) = fixture("shape", "edge.txt");
        fs::write(dir.join("base.gguf"), tiny_gguf(4)).unwrap();
        assert!(llama.check(&tiny_gguf(4)).is_ok());
        assert!(llama.check(&tiny_gguf(5)).is_err());
        let mut nan = tiny_gguf(4);
        let at = nan.len() - 4;
        nan[at..].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(llama.check(&nan).is_err());
        let mut inf = tiny_gguf(4);
        inf[at..].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert!(llama.check(&inf).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn kills_a_tool_that_runs_over() {
        let _tool = serialize();
        let (llama, dir) = fixture("slow", "slow.txt");
        let llama = llama.with_timeout(Duration::from_millis(300));
        fs::write(dir.join("base.gguf"), tiny_gguf(1)).unwrap();
        let started = Instant::now();
        let err = llama.evaluate(&tiny_gguf(1)).unwrap_err();
        assert!(err.contains("ran over"), "{}", err);
        assert!(err.contains("fl_llama: slow"), "{}", err);
        assert!(started.elapsed() < Duration::from_secs(5));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_a_model_that_is_not_gguf() {
        let _tool = serialize();
        let (llama, dir) = fixture("bad", "edge.txt");
        fs::write(dir.join("base.gguf"), b"not a model").unwrap();
        assert!(llama.initial().is_err());
        assert!(llama.check(b"not a model").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
