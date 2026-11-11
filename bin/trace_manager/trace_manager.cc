// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "trace_manager.h"
#include "lib/fxl/logging.h"
#include <zircon/device/ktrace.h>
#include <fcntl.h>
#include <utility>

namespace tracing {

zx::vmo TraceManager::DuplicateVmo(const zx::vmo& vmo) {
  zx::vmo dup;
  FXL_LOG(INFO) << "nbl_trace: DuplicateVmo: original handle = " << vmo.get();
  zx_status_t status = vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "nbl_trace: DuplicateVmo failed: " << status;
  } else {
    FXL_LOG(INFO) << "nbl_trace: DuplicateVmo succeeded, dup handle = " << dup.get();
  }
  return dup;
}

uint32_t TraceManager::KtraceAddMetaEvent(int fd, const char* event_name) {
    uint32_t meta_event_id = 0;

    if (!event_name || event_name[0] == '\0') {
        return meta_event_id;
    }

    size_t name_len = strlen(event_name);
    if (name_len >= ZX_MAX_NAME_LEN) {
        return meta_event_id;
    }

    ssize_t result = fdio_ioctl(
        fd,
        IOCTL_KTRACE_ADD_EVENT_META,
        event_name,
        name_len,
        &meta_event_id,
        sizeof(meta_event_id)
    );

    if (result < 0) {
        FXL_LOG(ERROR) << "nbl_trace: ioctl error: " << result;
        meta_event_id = 0;
    } else {
        FXL_LOG(INFO) << "nbl_trace: add event '" << event_name << "', ID: " << meta_event_id;
    }

    return meta_event_id;
}

TraceManager::TraceManager(component::ApplicationContext* application_context) {
  FXL_LOG(INFO) << "nbl_trace: TraceManager initialed";
  application_context->outgoing_services()->AddService<utrace_link::TraceService>(
      [this](fidl::InterfaceRequest<utrace_link::TraceService> request) {
        trace_registry_bindings_.AddBinding(this, std::move(request));
      });
}

void TraceManager::GetMetaEventId(::fidl::StringPtr event_name,
                                  GetMetaEventIdCallback callback) {
    if (!event_name) {
        FXL_LOG(INFO) << "nbl_trace: GetMetaEventId: event_name is null";
        callback(0);
        return;
    }

    FXL_LOG(INFO) << "nbl_trace: GetMetaEventId: event_name = " << *event_name;

    int ktrace_fd = open(KTRACE_DEVICE_PATH, O_RDWR);
    if (ktrace_fd < 0) {
        fprintf(stderr, "nbl_trace: cannot open ktrace device\n");
        callback(0);
        return;
    }

    uint32_t new_event_id = KtraceAddMetaEvent(ktrace_fd, event_name->c_str());

    close(ktrace_fd);
    callback(new_event_id);
}

void TraceManager::SetTraceVmo(zx::vmo vmo, size_t size) {
    std::lock_guard<std::mutex> lock(mutex_);
    trace_vmo_ = std::move(vmo);
    trace_size_ = size;
    last_duplicate_vmo_status_ = ZX_OK;
}

void TraceManager::GetPhysicalVmo(GetPhysicalVmoCallback callback) {
  zx::vmo dup_vmo;
  {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!trace_vmo_.is_valid()) {
      callback(zx::vmo(), 0);
      return;
    }

    zx_status_t status = trace_vmo_.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_vmo);
    if (status != ZX_OK) {
      if (last_duplicate_vmo_status_ != status) {
        FXL_LOG(ERROR) << "nbl_trace: trace VMO duplicate failed: status=" << status;
        last_duplicate_vmo_status_ = status;
      }
      callback(zx::vmo(), 0);
      return;
    }

    last_duplicate_vmo_status_ = ZX_OK;

    FXL_LOG(INFO) << "nbl_trace: Duplicated VMO handle=" << dup_vmo.get()
                  << " from stored copy=" << trace_vmo_.get();
  }
  callback(std::move(dup_vmo), trace_size_);
}

TraceManager::~TraceManager() = default;

}  // namespace tracing
