// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_GUEST_VIRTIO_VSOCK_PROXY_H_
#define GARNET_BIN_GUEST_VIRTIO_VSOCK_PROXY_H_

#include <memory>

#include <virtio/virtio_ids.h>
#include <virtio/vsock.h>

#include "garnet/bin/guest/virtio_component_device.h"
#include "garnet/lib/machina/virtio_device_client.h"

// Out-of-process vsock device: a VirtioComponentDevice specialization that
// bridges to the virtio_vsock device component via machina::VirtioVsockClient.
// Only the device-specific Start() is defined here; the common transport
// bridging lives in VirtioComponentDevice. vsock uses three queues (rx, tx,
// event) and a config space carrying the guest context id.
class VirtioVsockProxy
    : public VirtioComponentDevice<VIRTIO_ID_VSOCK, 3, virtio_vsock_config_t> {
 public:
  VirtioVsockProxy(const machina::PhysMem& phys_mem, async_t* async,
                   component::ApplicationLauncher* launcher)
      : VirtioComponentDevice(phys_mem, async, launcher) {}

  // Publishes |guest_cid| in the device config space, launches the device
  // component, and hands it the interrupt event, the guest-memory VMO, and the
  // guest context id. Call once at setup, before PciBus::Connect.
  zx_status_t Start(uint32_t guest_cid);

  // Opens a channel to the device's fuchsia.virtualization.HostVsockEndpoint
  // service so the host can Listen for and Connect to guest vsock ports. Valid
  // only after Start() has launched the device.
  zx_status_t ConnectToHostVsockEndpoint(zx::channel* out_channel);

  // Forwards an incoming HostVsockEndpoint request channel to the device, so the
  // vmm can publish HostVsockEndpoint on its own outgoing directory.
  zx_status_t ForwardHostVsockEndpoint(zx::channel request) {
    return ForwardToDeviceService(
        "svc/fuchsia.virtualization.HostVsockEndpoint", std::move(request));
  }

 private:
  std::unique_ptr<machina::VirtioVsockClient> client_;
};

#endif  // GARNET_BIN_GUEST_VIRTIO_VSOCK_PROXY_H_
