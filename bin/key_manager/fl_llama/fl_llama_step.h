// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// One step of federated learning on a llama.cpp model, as a C function: the
// fl_llama program and, linked into fl_vm, //garnet/lib/rust/crates/fl_llama
// both call it. The Rust side declares these types by hand (src/lib.rs there);
// change the two together.

#ifndef GARNET_BIN_KEY_MANAGER_FL_LLAMA_FL_LLAMA_STEP_H_
#define GARNET_BIN_KEY_MANAGER_FL_LLAMA_FL_LLAMA_STEP_H_

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// The defaults of the fl_llama program. Tokens per training window: llama.cpp
// rounds a context up to a multiple of 256, and a window must fill the context
// for the K and V projections to receive gradients, so 256 is the smallest
// window that trains them all.
#define FL_LLAMA_CTX 256u
#define FL_LLAMA_THREADS 1

typedef struct {
  // The model (GGUF) and the text, as paths.
  const char* model;
  const char* data;
  // Where to write the trained model. NULL evaluates the model on the text
  // instead, changing nothing; epochs and learning_rate are then unused.
  const char* out;
  uint32_t ctx;
  uint32_t epochs;
  float learning_rate;
  int32_t threads;
  // Asked between the operations of the model's graph, possibly from another
  // thread; a nonzero answer ends the step with an error. May be NULL.
  int32_t (*cancelled)(void* user_data);
  void* user_data;
} fl_llama_args_t;

typedef struct {
  // Mean cross-entropy per token: of the last epoch when training.
  double loss;
  // Windows of the text the step went through.
  int64_t samples;
} fl_llama_result_t;

// Runs one step. Returns 0 and fills `result`, or returns nonzero with a
// NUL-terminated reason in `error`, which holds `error_size` bytes. What
// llama.cpp warns about goes to stderr at once, not into `error`. Steps in one
// process run one at a time: a second caller waits.
//
// A failed assertion inside llama.cpp still aborts the process.
int32_t fl_llama_step(const fl_llama_args_t* args, fl_llama_result_t* result,
                      char* error, size_t error_size);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif  // GARNET_BIN_KEY_MANAGER_FL_LLAMA_FL_LLAMA_STEP_H_
