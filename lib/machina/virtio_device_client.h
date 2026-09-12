// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_LIB_MACHINA_VIRTIO_DEVICE_CLIENT_H_
#define GARNET_LIB_MACHINA_VIRTIO_DEVICE_CLIENT_H_

#include <cstdint>
#include <utility>

#include <lib/zx/channel.h>
#include <lib/zx/event.h>
#include <lib/zx/guest.h>
#include <lib/zx/vmo.h>
#include <zircon/types.h>

namespace machina {

// Hand-written client for the fuchsia.virtualization.hardware.VirtioDevice base
// protocol. The VMM transport calls these in place of an in-process device: they
// encode each request in the FIDL v2 wire format (see virtio_fidl_v2.h) and
// send it over the device's service channel. The method signatures mirror the
// out-of-process controller seam so the ported VMM transport can drive them
// directly.
class VirtioDeviceClient {
 public:
  explicit VirtioDeviceClient(zx::channel channel)
      : channel_(std::move(channel)) {}

  // Configure |queue| with |size| and the guest-physical ring addresses.
  zx_status_t ConfigureQueue(uint16_t queue, uint16_t size, uint64_t desc,
                             uint64_t avail, uint64_t used);

  // Notify |queue| (one-way; primarily used for black-box testing).
  zx_status_t NotifyQueue(uint16_t queue);

  // Ready the device with the driver/device negotiated feature bits.
  zx_status_t Ready(uint32_t negotiated_features);

 protected:
  zx::channel channel_;
};

// Adds the VirtioRng.Start method, which hands the device its guest, interrupt
// event, physical-memory VMO, and notify-trap region.
class VirtioRngClient : public VirtioDeviceClient {
 public:
  using VirtioDeviceClient::VirtioDeviceClient;

  zx_status_t Start(uint64_t trap_addr, uint64_t trap_size, zx::guest guest,
                    zx::event event, zx::vmo vmo, uint64_t phys_base);
};

// Adds the VirtioVsock.Start method. Beyond the base VirtioDevice Start inputs
// (guest, interrupt event, physical-memory VMO, notify-trap region) it also
// hands the device the guest context id. The initial host listeners vector is
// sent empty; dynamic host listeners are added later over HostVsockEndpoint.
class VirtioVsockClient : public VirtioDeviceClient {
 public:
  using VirtioDeviceClient::VirtioDeviceClient;

  zx_status_t Start(uint64_t trap_addr, uint64_t trap_size, zx::guest guest,
                    zx::event event, zx::vmo vmo, uint64_t phys_base,
                    uint32_t guest_cid);
};

// Hand-written client for the fuchsia.virtualization.HostVsockEndpoint protocol
// the out-of-process vsock device serves alongside VirtioVsock. It lets the VMM
// (or a test) register host listeners on behalf of host clients; the acceptor
// channel travels in the handle table.
class HostVsockEndpointClient {
 public:
  explicit HostVsockEndpointClient(zx::channel channel)
      : channel_(std::move(channel)) {}

  // Registers a host listener on |port|. |acceptor| is the client end of a
  // HostVsockAcceptor the device calls back on guest-initiated connections.
  zx_status_t Listen(uint32_t port, zx::channel acceptor);

 private:
  zx::channel channel_;
};

}  // namespace machina

#endif  // GARNET_LIB_MACHINA_VIRTIO_DEVICE_CLIENT_H_
