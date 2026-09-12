// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/bin/guest/virtio_rng_proxy.h"

#include <lib/zx/guest.h>
#include <lib/zx/vmo.h>

#include "lib/fxl/logging.h"

namespace {

// The 2018 appmgr root loader resolves a bare package name to
// /pkgfs/packages/<name>/0 and its meta/<name>.cmx; it does not support the
// fuchsia-pkg:// scheme.
constexpr char kVirtioRngUrl[] = "virtio_rng";
constexpr char kVirtioRngService[] =
    "svc/fuchsia.virtualization.hardware.VirtioRng";

}  // namespace

zx_status_t VirtioRngProxy::Start() {
  zx::channel channel;
  zx::event event;
  zx::vmo vmo;
  zx_status_t status =
      Connect(kVirtioRngUrl, kVirtioRngService, &channel, &event, &vmo);
  if (status != ZX_OK) {
    return status;
  }

  client_ = std::make_unique<machina::VirtioRngClient>(std::move(channel));
  set_device_client(client_.get());

  // The guest handle is omitted (invalid): the 2018 VMM owns the notify path and
  // forwards kicks over FIDL, so the device does not set up a bell trap.
  status = client_->Start(/*trap_addr=*/0, /*trap_size=*/0, zx::guest(),
                          std::move(event), std::move(vmo),
                          this->phys_mem().phys_base());
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to start virtio_rng device: " << status;
    return status;
  }

  return BeginInterruptWait();
}
