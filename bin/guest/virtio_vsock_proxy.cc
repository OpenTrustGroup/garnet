// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/bin/guest/virtio_vsock_proxy.h"

#include <fbl/auto_lock.h>
#include <lib/zx/guest.h>
#include <lib/zx/vmo.h>

#include "lib/fxl/logging.h"

namespace {

// The 2018 appmgr root loader resolves a bare package name to
// /pkgfs/packages/<name>/0 and its meta/<name>.cmx; it does not support the
// fuchsia-pkg:// scheme.
constexpr char kVirtioVsockUrl[] = "virtio_vsock";
constexpr char kVirtioVsockService[] =
    "svc/fuchsia.virtualization.hardware.VirtioVsock";

}  // namespace

zx_status_t VirtioVsockProxy::Start(uint32_t guest_cid) {
  {
    // The guest reads its context id from the vsock device config space.
    fbl::AutoLock lock(&this->config_mutex_);
    this->config_.guest_cid = guest_cid;
  }

  zx::channel channel;
  zx::event event;
  zx::vmo vmo;
  zx_status_t status =
      Connect(kVirtioVsockUrl, kVirtioVsockService, &channel, &event, &vmo);
  if (status != ZX_OK) {
    return status;
  }

  client_ = std::make_unique<machina::VirtioVsockClient>(std::move(channel));
  set_device_client(client_.get());

  // The guest handle is omitted (invalid): the 2018 VMM owns the notify path and
  // forwards kicks over FIDL, so the device does not set up a bell trap. The
  // device is also given the guest context id; initial host listeners are empty
  // and added later over HostVsockEndpoint.
  status = client_->Start(/*trap_addr=*/0, /*trap_size=*/0, zx::guest(),
                          std::move(event), std::move(vmo),
                          this->phys_mem().phys_base(), guest_cid);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to start virtio_vsock device: " << status;
    return status;
  }

  return BeginInterruptWait();
}

zx_status_t VirtioVsockProxy::ConnectToHostVsockEndpoint(
    zx::channel* out_channel) {
  return ConnectToDeviceService("svc/fuchsia.virtualization.HostVsockEndpoint",
                                out_channel);
}
