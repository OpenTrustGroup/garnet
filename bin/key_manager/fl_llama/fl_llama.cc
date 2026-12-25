// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// One step of federated learning on a llama.cpp model, run inside a Linux
// guest by //garnet/bin/key_manager/fl_vm.
//
//   fl_llama train --model IN.gguf --data TEXT --out OUT.gguf
//   fl_llama eval  --model IN.gguf --data TEXT
//
// `train` fine-tunes every parameter of the model on the text (upstream
// llama.cpp trains full models only; it cannot train a LoRA adapter yet) and
// writes the trained model; `eval` measures the model's loss on the text
// without changing it. Both print one line, which fl_vm parses:
//
//   fl-llama: loss <mean cross-entropy per token> samples <windows>
//
// The step itself is fl_llama_step(), in fl_llama_step.cc.

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <string>

#include "garnet/bin/key_manager/fl_llama/fl_llama_step.h"

namespace {

struct Args {
  std::string command;
  std::string model;
  std::string data;
  std::string out;
  uint32_t ctx = FL_LLAMA_CTX;
  uint32_t epochs = 2;
  float learning_rate = 1e-4f;
  int threads = FL_LLAMA_THREADS;
};

void Usage() {
  fprintf(stderr,
          "usage: fl_llama train --model IN.gguf --data TEXT --out OUT.gguf\n"
          "                      [--ctx N] [--epochs N] [--lr X] [--threads N]\n"
          "       fl_llama eval  --model IN.gguf --data TEXT [--ctx N]"
          " [--threads N]\n");
}

bool ParseUnsigned(const char* text, uint32_t* value) {
  char* end = nullptr;
  errno = 0;
  unsigned long parsed = strtoul(text, &end, 10);
  if (errno != 0 || end == text || *end != '\0' || parsed == 0 ||
      parsed > 1u << 20) {
    return false;
  }
  *value = static_cast<uint32_t>(parsed);
  return true;
}

bool ParseArgs(int argc, char** argv, Args* args) {
  if (argc < 2) {
    return false;
  }
  args->command = argv[1];
  if (args->command != "train" && args->command != "eval") {
    return false;
  }
  for (int i = 2; i < argc; i++) {
    std::string flag = argv[i];
    if (i + 1 >= argc) {
      fprintf(stderr, "fl_llama: %s needs a value\n", flag.c_str());
      return false;
    }
    const char* value = argv[++i];
    uint32_t number = 0;
    if (flag == "--model") {
      args->model = value;
    } else if (flag == "--data") {
      args->data = value;
    } else if (flag == "--out") {
      args->out = value;
    } else if (flag == "--ctx" && ParseUnsigned(value, &number)) {
      args->ctx = number;
    } else if (flag == "--epochs" && ParseUnsigned(value, &number)) {
      args->epochs = number;
    } else if (flag == "--threads" && ParseUnsigned(value, &number)) {
      args->threads = static_cast<int>(number);
    } else if (flag == "--lr") {
      char* end = nullptr;
      args->learning_rate = strtof(value, &end);
      if (end == value || *end != '\0' || !(args->learning_rate > 0.0f)) {
        fprintf(stderr, "fl_llama: bad --lr %s\n", value);
        return false;
      }
    } else {
      fprintf(stderr, "fl_llama: bad argument %s %s\n", flag.c_str(), value);
      return false;
    }
  }
  if (args->model.empty() || args->data.empty()) {
    return false;
  }
  if (args->command == "train" && args->out.empty()) {
    return false;
  }
  return true;
}

int Run(const Args& args) {
  fl_llama_args_t step = {};
  step.model = args.model.c_str();
  step.data = args.data.c_str();
  step.out = args.command == "train" ? args.out.c_str() : nullptr;
  step.ctx = args.ctx;
  step.epochs = args.epochs;
  step.learning_rate = args.learning_rate;
  step.threads = args.threads;
  fl_llama_result_t result = {};
  char error[4096] = "";
  if (fl_llama_step(&step, &result, error, sizeof(error)) != 0) {
    fprintf(stderr, "fl_llama: %s\n", error);
    return 1;
  }
  printf("fl-llama: loss %.6f samples %lld\n", result.loss,
         static_cast<long long>(result.samples));
  return 0;
}

}  // namespace

int main(int argc, char** argv) {
  Args args;
  if (!ParseArgs(argc, argv, &args)) {
    Usage();
    return 2;
  }
  return Run(args);
}
