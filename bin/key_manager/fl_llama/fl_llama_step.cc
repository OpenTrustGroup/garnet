// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Only the public llama.h / ggml-opt.h API is used, so this does not need
// llama.cpp's `common` library (argument parsing, chat templates, downloads).
// Training and evaluation both run through llama_opt_epoch(), so the two
// report the same loss: evaluation is an epoch whose every window is
// validation data. With one thread the result is the same on every run:
// llama_opt_epoch() goes through the windows in order, without shuffling.

#include "garnet/bin/key_manager/fl_llama/fl_llama_step.h"

#include <cerrno>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <exception>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include "ggml-opt.h"
#include "llama.h"

// The Rust declarations of these check the same sizes.
static_assert(sizeof(fl_llama_args_t) == 56, "change lib.rs with this struct");
static_assert(sizeof(fl_llama_result_t) == 16, "change lib.rs with this struct");

namespace {

// llama.cpp logs every tensor it loads; only warnings and errors are passed
// on, each as it comes: a step that is killed or aborts must not take with it
// what explains it.
void LogWarnings(ggml_log_level level, const char* text, void* /*user_data*/) {
  if (level == GGML_LOG_LEVEL_WARN || level == GGML_LOG_LEVEL_ERROR) {
    fputs(text, stderr);
  }
}

struct Deleter {
  void operator()(FILE* file) const { fclose(file); }
  void operator()(llama_model* model) const { llama_model_free(model); }
  void operator()(llama_context* context) const { llama_free(context); }
  void operator()(ggml_opt_dataset* dataset) const {
    ggml_opt_dataset_free(dataset);
  }
  void operator()(ggml_opt_result* result) const {
    ggml_opt_result_free(result);
  }
};
template <typename T>
using Owned = std::unique_ptr<T, Deleter>;

std::string ReadFile(const std::string& path, std::string* contents) {
  Owned<FILE> file(fopen(path.c_str(), "rb"));
  if (file == nullptr) {
    return "cannot open " + path + ": " + strerror(errno);
  }
  char buffer[4096];
  size_t n;
  while ((n = fread(buffer, 1, sizeof(buffer), file.get())) > 0) {
    contents->append(buffer, n);
  }
  return ferror(file.get()) == 0 ? "" : "cannot read " + path;
}

ggml_opt_optimizer_params OptimizerParams(void* user_data) {
  ggml_opt_optimizer_params params =
      ggml_opt_get_default_optimizer_params(nullptr);
  params.adamw.alpha = *static_cast<const float*>(user_data);
  params.adamw.wd = 0.0f;
  return params;
}

// The caller's `cancelled`, remembered: a graph llama.cpp gave up leaves
// values that mean nothing, so the step must fail even if the caller were to
// change its answer.
struct Cancel {
  const fl_llama_args_t* args;
  bool seen;
};

bool Cancelled(void* user_data) {
  auto* cancel = static_cast<Cancel*>(user_data);
  // Thread 0 of the graph's threads alone asks, so `seen` has one writer.
  if (!cancel->seen && cancel->args->cancelled != nullptr) {
    cancel->seen = cancel->args->cancelled(cancel->args->user_data) != 0;
  }
  return cancel->seen;
}

// Returns why the step failed, or an empty string.
std::string Run(const fl_llama_args_t& args, fl_llama_result_t* result) {
  std::string text;
  std::string failure = ReadFile(args.data, &text);
  if (!failure.empty()) {
    return failure;
  }

  llama_model_params model_params = llama_model_default_params();
  // Training writes to the weights, which a memory-mapped model cannot take.
  model_params.load_mode = LLAMA_LOAD_MODE_NONE;
  model_params.n_gpu_layers = 0;
  Owned<llama_model> model(
      llama_model_load_from_file(args.model, model_params));
  if (model == nullptr) {
    return std::string("cannot load ") + args.model;
  }

  Cancel cancel{&args, false};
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
  context_params.abort_callback = Cancelled;
  context_params.abort_callback_data = &cancel;
  Owned<llama_context> context(
      llama_init_from_model(model.get(), context_params));
  if (context == nullptr) {
    return "cannot create a context";
  }
  if (llama_n_ctx(context.get()) != args.ctx) {
    return "a window of " + std::to_string(args.ctx) +
           " tokens became a context of " +
           std::to_string(llama_n_ctx(context.get())) +
           "; use a multiple of 256";
  }

  const llama_vocab* vocab = llama_model_get_vocab(model.get());
  int32_t n_tokens = -llama_tokenize(vocab, text.data(),
                                     static_cast<int32_t>(text.size()), nullptr,
                                     0, true, false);
  std::vector<llama_token> tokens(n_tokens > 0 ? n_tokens : 0);
  if (n_tokens <= 0 ||
      llama_tokenize(vocab, text.data(), static_cast<int32_t>(text.size()),
                     tokens.data(), n_tokens, true, false) != n_tokens) {
    return std::string("cannot tokenize ") + args.data;
  }

  // Overlapping windows of ctx tokens, each labelled with the next token, as
  // llama.cpp's own finetune example cuts its dataset (common.cpp,
  // common_opt_dataset_init).
  const int64_t window = args.ctx;
  const int64_t stride = window / 2;
  const int64_t n_data =
      (static_cast<int64_t>(tokens.size()) - window - 1) / stride;
  if (n_data < 1) {
    return std::string(args.data) + " has " + std::to_string(tokens.size()) +
           " tokens, too few for windows of " + std::to_string(args.ctx);
  }
  Owned<ggml_opt_dataset> dataset(
      ggml_opt_dataset_init(GGML_TYPE_I32, GGML_TYPE_I32, window, window,
                            n_data, /*ndata_shard=*/1));
  auto* inputs =
      static_cast<llama_token*>(ggml_opt_dataset_data(dataset.get())->data);
  auto* labels =
      static_cast<llama_token*>(ggml_opt_dataset_labels(dataset.get())->data);
  for (int64_t i = 0; i < n_data; i++) {
    memcpy(inputs + i * window, tokens.data() + i * stride,
           window * sizeof(llama_token));
    memcpy(labels + i * window, tokens.data() + i * stride + 1,
           window * sizeof(llama_token));
  }

  float learning_rate = args.learning_rate;
  llama_opt_params opt_params = {
      /*n_ctx_train=*/0,
      /*param_filter=*/llama_opt_param_filter_all,
      /*param_filter_ud=*/nullptr,
      /*get_opt_pars=*/OptimizerParams,
      /*get_opt_pars_ud=*/&learning_rate,
      /*optimizer_type=*/GGML_OPT_OPTIMIZER_TYPE_ADAMW,
  };
  llama_opt_init(context.get(), model.get(), opt_params);

  Owned<ggml_opt_result> train_result(ggml_opt_result_init());
  Owned<ggml_opt_result> eval_result(ggml_opt_result_init());
  const bool train = args.out != nullptr;
  // Training: every window trains. Evaluation: every window is validation
  // data, which the optimizer only measures.
  const int64_t split = train ? n_data : 0;
  const uint32_t epochs = train ? args.epochs : 1;
  for (uint32_t epoch = 0; epoch < epochs && !cancel.seen; epoch++) {
    ggml_opt_result_reset(train_result.get());
    ggml_opt_result_reset(eval_result.get());
    llama_opt_epoch(context.get(), dataset.get(), train_result.get(),
                    eval_result.get(), split, nullptr, nullptr);
  }
  // llama_opt_epoch() returns nothing: it does not say that it gave up.
  if (cancel.seen) {
    return "cancelled";
  }
  double loss = NAN;
  double uncertainty = 0.0;
  ggml_opt_result_loss(train ? train_result.get() : eval_result.get(), &loss,
                       &uncertainty);
  if (!std::isfinite(loss)) {
    return "the loss is not finite";
  }
  if (train) {
    llama_model_save_to_file(model.get(), args.out);
  }
  result->loss = loss;
  result->samples = n_data;
  return "";
}

}  // namespace

int32_t fl_llama_step(const fl_llama_args_t* args, fl_llama_result_t* result,
                      char* error, size_t error_size) {
  // llama.cpp's log callback and backend are the process's, so steps take
  // turns.
  static std::mutex one_step;
  int32_t status = 1;
  // No exception may reach a caller that is not C++.
  try {
    std::lock_guard<std::mutex> guard(one_step);
    std::string failure;
    llama_log_set(LogWarnings, nullptr);
    llama_backend_init();
    try {
      failure = Run(*args, result);
    } catch (const std::exception& e) {
      failure = std::string("exception: ") + e.what();
    } catch (...) {
      failure = "unknown exception";
    }
    llama_backend_free();
    if (failure.empty()) {
      status = 0;
    } else {
      snprintf(error, error_size, "%s", failure.c_str());
    }
  } catch (...) {
    snprintf(error, error_size, "out of memory");
  }
  return status;
}
