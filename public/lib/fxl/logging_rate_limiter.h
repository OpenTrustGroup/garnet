// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_FXL_LOGGING_RATE_LIMITER_H_
#define LIB_FXL_LOGGING_RATE_LIMITER_H_

#include <chrono>
#include <cstdint>
#include <mutex>

#include "lib/fxl/logging.h"

namespace fxl {

/// Default: max 10 logs per 5 seconds, drop excess logs silently.
class LogRateLimiter {
 public:
  using Clock = std::chrono::steady_clock;
  using Duration = Clock::duration;

  static constexpr uint64_t DEFAULT_INTERVAL_MS = 5000;
  static constexpr uint32_t DEFAULT_BURST = 10;

  LogRateLimiter()
      : window_(std::chrono::milliseconds(DEFAULT_INTERVAL_MS)),
        max_count_(DEFAULT_BURST) {}

  bool AllowLog() {
    auto now = Clock::now();
    std::lock_guard<std::mutex> lock(mutex_);

    if (now - window_start_ >= window_) {
      window_start_ = now;
      count_ = 0;
    }

    if (count_ < max_count_) {
      count_++;
      return true;
    }

    return false;
  }

 private:
  Duration window_;
  uint32_t max_count_;
  std::mutex mutex_;
  Clock::time_point window_start_ = Clock::now();
  uint32_t count_ = 0;

  FXL_DISALLOW_COPY_AND_ASSIGN(LogRateLimiter);
};

}  // namespace fxl

// The limiter is per call site, so its name carries the line number: two uses
// in one scope would otherwise be a redefinition. A double-underscore name is
// reserved to the implementation, so the pasted name has none.
#define FXL_LOG_RATELIMITER_JOIN(a, b) a##b
#define FXL_LOG_RATELIMITER_NAME(line) FXL_LOG_RATELIMITER_JOIN(fxl_log_rate_limiter_, line)

// Note this expands to a declaration followed by an expression rather than to a
// single statement, so a branch around it needs braces.
#define FXL_LOG_RATELIMITED(severity) \
  static ::fxl::LogRateLimiter FXL_LOG_RATELIMITER_NAME(__LINE__); \
  FXL_LAZY_STREAM( \
    FXL_LOG_STREAM(severity), \
    FXL_LOG_IS_ON(severity) && FXL_LOG_RATELIMITER_NAME(__LINE__).AllowLog() \
  )

#define FXL_LOG_ERR_RATELIMITED() \
  FXL_LOG_RATELIMITED(ERROR)

#define FXL_LOG_WARN_RATELIMITED() \
  FXL_LOG_RATELIMITED(WARNING)

#define FXL_LOG_INFO_RATELIMITED() \
  FXL_LOG_RATELIMITED(INFO)

#endif  // LIB_FXL_LOGGING_RATE_LIMITER_H_
