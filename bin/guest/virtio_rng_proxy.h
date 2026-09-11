// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_GUEST_VIRTIO_RNG_PROXY_H_
#define GARNET_BIN_GUEST_VIRTIO_RNG_PROXY_H_

#include <memory>

#include <virtio/virtio_ids.h>

#include "garnet/bin/guest/virtio_component_device.h"
#include "garnet/lib/machina/virtio_device_client.h"

// virtio-rng has no device-specific configuration space; VirtioComponentDevice
// still needs a config type, so use an empty placeholder.
struct VirtioRngConfig {};

// Out-of-process entropy device: a thin VirtioComponentDevice specialization that
// bridges to the virtio_rng device component via machina::VirtioRngClient. Only
// the device-specific Start() is defined here; the common transport bridging
// lives in VirtioComponentDevice.
class VirtioRngProxy
    : public VirtioComponentDevice<VIRTIO_ID_RNG, 1, VirtioRngConfig> {
 public:
  VirtioRngProxy(const machina::PhysMem& phys_mem, async_t* async,
                 component::ApplicationLauncher* launcher)
      : VirtioComponentDevice(phys_mem, async, launcher) {}

  // Launches the device component and hands it the interrupt event and the
  // guest-memory VMO. Call once at setup, before PciBus::Connect.
  zx_status_t Start();

 private:
  std::unique_ptr<machina::VirtioRngClient> client_;
};

#endif  // GARNET_BIN_GUEST_VIRTIO_RNG_PROXY_H_
