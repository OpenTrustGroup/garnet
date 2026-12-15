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
// Only the public llama.h / ggml-opt.h API is used, so the tool does not need
// llama.cpp's `common` library (argument parsing, chat templates, downloads).
// Training and evaluation both run through llama_opt_epoch(), so the two
// report the same loss: evaluation is an epoch whose every window is
// validation data. With one thread the result is the same on every run:
// llama_opt_epoch() goes through the windows in order, without shuffling.

#include <cerrno>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#include "ggml-opt.h"
#include "llama.h"

namespace {

struct Args {
  std::string command;
  std::string model;
  std::string data;
  std::string out;
  // Tokens per training window. llama.cpp rounds a context up to a multiple
  // of 256, and a window must fill the context for the K and V projections to
  // receive gradients, so this is the smallest window that trains them all.
  uint32_t ctx = 256;
  uint32_t epochs = 2;
  float learning_rate = 1e-4f;
  int threads = 1;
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

bool ReadFile(const std::string& path, std::string* contents) {
  FILE* file = fopen(path.c_str(), "rb");
  if (file == nullptr) {
    fprintf(stderr, "fl_llama: cannot open %s: %s\n", path.c_str(),
            strerror(errno));
    return false;
  }
  char buffer[4096];
  size_t n;
  while ((n = fread(buffer, 1, sizeof(buffer), file)) > 0) {
    contents->append(buffer, n);
  }
  bool ok = ferror(file) == 0;
  fclose(file);
  return ok;
}

// llama.cpp logs every tensor it loads; keep only warnings and errors, which
// fl_vm passes on with the rest of the tool's stderr when a step fails.
void QuietLog(ggml_log_level level, const char* text, void* /*user_data*/) {
  if (level == GGML_LOG_LEVEL_WARN || level == GGML_LOG_LEVEL_ERROR) {
    fputs(text, stderr);
  }
}

struct OptimizerSettings {
  float learning_rate;
};

ggml_opt_optimizer_params OptimizerParams(void* user_data) {
  const auto* settings = static_cast<const OptimizerSettings*>(user_data);
  ggml_opt_optimizer_params params =
      ggml_opt_get_default_optimizer_params(nullptr);
  params.adamw.alpha = settings->learning_rate;
  params.adamw.wd = 0.0f;
  return params;
}

int Run(const Args& args) {
  std::string text;
  if (!ReadFile(args.data, &text)) {
    return 1;
  }

  llama_log_set(QuietLog, nullptr);
  llama_backend_init();

  llama_model_params model_params = llama_model_default_params();
  // Training writes to the weights, which a memory-mapped model cannot take.
  model_params.load_mode = LLAMA_LOAD_MODE_NONE;
  model_params.n_gpu_layers = 0;
  llama_model* model =
      llama_model_load_from_file(args.model.c_str(), model_params);
  if (model == nullptr) {
    fprintf(stderr, "fl_llama: cannot load %s\n", args.model.c_str());
    return 1;
  }

  llama_context_params context_params = llama_context_default_params();
  context_params.n_ctx = args.ctx;
  context_params.n_batch = args.ctx;
  context_params.n_ubatch = args.ctx;
  context_params.n_threads = args.threads;
  context_params.n_threads_batch = args.threads;
  // The backward pass has no F16 OUT_PROD and no flash attention.
  context_params.type_k = GGML_TYPE_F32;
  context_params.type_v = GGML_TYPE_F32;
  context_params.flash_attn_type = LLAMA_FLASH_ATTN_TYPE_DISABLED;
  context_params.no_perf = true;
  llama_context* context = llama_init_from_model(model, context_params);
  if (context == nullptr) {
    fprintf(stderr, "fl_llama: cannot create a context\n");
    llama_model_free(model);
    return 1;
  }

  if (llama_n_ctx(context) != args.ctx) {
    fprintf(stderr,
            "fl_llama: --ctx %u became a context of %u tokens; use a multiple"
            " of 256\n",
            args.ctx, llama_n_ctx(context));
    llama_free(context);
    llama_model_free(model);
    return 1;
  }

  const llama_vocab* vocab = llama_model_get_vocab(model);
  int32_t n_tokens = -llama_tokenize(vocab, text.data(),
                                     static_cast<int32_t>(text.size()), nullptr,
                                     0, true, false);
  std::vector<llama_token> tokens(n_tokens > 0 ? n_tokens : 0);
  if (n_tokens <= 0 ||
      llama_tokenize(vocab, text.data(), static_cast<int32_t>(text.size()),
                     tokens.data(), n_tokens, true, false) != n_tokens) {
    fprintf(stderr, "fl_llama: cannot tokenize %s\n", args.data.c_str());
    llama_free(context);
    llama_model_free(model);
    return 1;
  }

  // Overlapping windows of ctx tokens, each labelled with the next token, as
  // llama.cpp's own finetune example cuts its dataset (common.cpp,
  // common_opt_dataset_init).
  const int64_t window = args.ctx;
  const int64_t stride = window / 2 > 0 ? window / 2 : 1;
  const int64_t n_data =
      (static_cast<int64_t>(tokens.size()) - window - 1) / stride;
  if (n_data < 1) {
    fprintf(stderr, "fl_llama: %s has %zu tokens, too few for --ctx %u\n",
            args.data.c_str(), tokens.size(), args.ctx);
    llama_free(context);
    llama_model_free(model);
    return 1;
  }
  ggml_opt_dataset_t dataset = ggml_opt_dataset_init(
      GGML_TYPE_I32, GGML_TYPE_I32, window, window, n_data, /*ndata_shard=*/1);
  auto* inputs = static_cast<llama_token*>(ggml_opt_dataset_data(dataset)->data);
  auto* labels =
      static_cast<llama_token*>(ggml_opt_dataset_labels(dataset)->data);
  for (int64_t i = 0; i < n_data; i++) {
    memcpy(inputs + i * window, tokens.data() + i * stride,
           window * sizeof(llama_token));
    memcpy(labels + i * window, tokens.data() + i * stride + 1,
           window * sizeof(llama_token));
  }

  OptimizerSettings settings{args.learning_rate};
  llama_opt_params opt_params = {
      /*n_ctx_train=*/0,
      /*param_filter=*/llama_opt_param_filter_all,
      /*param_filter_ud=*/nullptr,
      /*get_opt_pars=*/OptimizerParams,
      /*get_opt_pars_ud=*/&settings,
      /*optimizer_type=*/GGML_OPT_OPTIMIZER_TYPE_ADAMW,
  };
  llama_opt_init(context, model, opt_params);

  ggml_opt_result_t train_result = ggml_opt_result_init();
  ggml_opt_result_t eval_result = ggml_opt_result_init();
  const bool train = args.command == "train";
  // Training: every window trains. Evaluation: every window is validation
  // data, which the optimizer only measures.
  const int64_t split = train ? n_data : 0;
  const uint32_t epochs = train ? args.epochs : 1;
  double loss = NAN;
  double uncertainty = 0.0;
  for (uint32_t epoch = 0; epoch < epochs; epoch++) {
    ggml_opt_result_reset(train_result);
    ggml_opt_result_reset(eval_result);
    llama_opt_epoch(context, dataset, train_result, eval_result, split,
                    nullptr, nullptr);
  }
  ggml_opt_result_loss(train ? train_result : eval_result, &loss, &uncertainty);
  ggml_opt_result_free(train_result);
  ggml_opt_result_free(eval_result);
  ggml_opt_dataset_free(dataset);

  int status = 0;
  if (!std::isfinite(loss)) {
    fprintf(stderr, "fl_llama: the loss is not finite\n");
    status = 1;
  } else if (train) {
    llama_model_save_to_file(model, args.out.c_str());
  }
  if (status == 0) {
    printf("fl-llama: loss %.6f samples %lld\n", loss,
           static_cast<long long>(n_data));
  }

  llama_free(context);
  llama_model_free(model);
  llama_backend_free();
  return status;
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
