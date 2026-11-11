// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_GUEST_TRACE_MANAGER_APP_H_
#define GARNET_BIN_GUEST_TRACE_MANAGER_APP_H_

#include <memory>

#include <fuchsia/cpp/utrace_link.h>

#include <mutex>
#include "lib/app/cpp/application_context.h"
#include "lib/fidl/cpp/binding_set.h"
#include "lib/fxl/macros.h"

namespace tracing {

#define KTRACE_DEVICE_PATH "/dev/misc/ktrace"

class TraceManager : public utrace_link::TraceService {
 public:
  TraceManager(component::ApplicationContext* application_context);
  ~TraceManager();
  void SetTraceVmo(zx::vmo vmo, size_t size);

 private:
  void GetMetaEventId(::fidl::StringPtr event_name,
                      GetMetaEventIdCallback callback) override;
  fidl::BindingSet<utrace_link::TraceService> trace_registry_bindings_;
  std::mutex mutex_;
  zx::vmo trace_vmo_;
  size_t trace_size_;
  zx_status_t last_duplicate_vmo_status_ = ZX_OK;
  zx::vmo DuplicateVmo(const zx::vmo& vmo);
  uint32_t KtraceAddMetaEvent(int fd, const char* event_name);

  void GetPhysicalVmo(GetPhysicalVmoCallback callback) override;
};

}  // namespace tracing

#endif  // GARNET_BIN_GUEST_TRACE_MANAGER_APP_H_
