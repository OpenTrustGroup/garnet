// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// End-to-end integration test for the out-of-process virtio_vsock bridge. It
// launches the virtio_vsock device component through VirtioVsockProxy, hands it
// a guest context id over the hand-written v2 FIDL client, and drives the virtio
// setup handshake (Start, then ConfigureQueue x3 + Ready). No guest is booted;
// the proxy queues are programmed directly to stand in for the guest driver. A
// successful Start proves the VirtioVsock.Start wire encoding (StartInfo +
// guest_cid + listeners vector) decodes on the real Rust device.

#include <cstring>

#include <lib/zx/channel.h>

#include "garnet/bin/guest/virtio_vsock_proxy.h"
#include "garnet/lib/machina/phys_mem.h"
#include "garnet/lib/machina/virtio_device_client.h"
#include "garnet/lib/machina/virtio_queue.h"
#include "gtest/gtest.h"
#include "lib/app/cpp/application_context.h"
#include "lib/fsl/tasks/message_loop.h"

namespace {

// vsock uses three queues: rx (0), tx (1), event (2). Each gets its own split
// virtqueue region inside the shared guest-memory VMO.
constexpr uint16_t kNumQueues = 3;
constexpr uint16_t kQueueSize = 8;
constexpr size_t kGuestMemSize = 1 << 20;  // 1 MiB.
constexpr uint32_t kGuestCid = 3;  // fuchsia.virtualization DEFAULT_GUEST_CID.

// Per-queue ring layout: 0x4000 reserved per queue, desc/avail/used 0x1000 apart.
constexpr uint64_t kQueueBase = 0x1000;
constexpr uint64_t kQueueStride = 0x4000;

TEST(VirtioVsockProxyIntegration, LaunchesAndCompletesHandshake) {
  // The FIDL launcher proxy binds to the thread-default dispatcher; create the
  // loop first. It is never run: the proxy's interrupt wait must not fire (it
  // would call NotifyGuest on a device with no PCI bus).
  fsl::MessageLoop loop;
  std::unique_ptr<component::ApplicationContext> context =
      component::ApplicationContext::CreateFromStartupInfo();

  machina::PhysMem phys;
  ASSERT_EQ(phys.Init(kGuestMemSize), ZX_OK);
  std::memset(reinterpret_cast<void*>(phys.addr()), 0, kGuestMemSize);

  VirtioVsockProxy vsock(phys, loop.async(), context->launcher().get());

  // Stand in for the guest driver programming the three queue registers.
  for (uint16_t i = 0; i < kNumQueues; ++i) {
    machina::VirtioQueue* queue = vsock.queue(i);
    ASSERT_NE(queue, nullptr);
    const uint64_t base = kQueueBase + i * kQueueStride;
    queue->set_size(kQueueSize);
    queue->set_desc_addr(base);
    queue->set_avail_addr(base + 0x1000);
    queue->set_used_addr(base + 0x2000);
  }

  // Launch the device and hand it the guest context id. A successful Start proves
  // the VirtioVsock.Start wire encoding decodes on the real Rust device.
  ASSERT_EQ(vsock.Start(kGuestCid), ZX_OK);

  // Run the virtio setup handshake (ConfigureQueue x3 + Ready) and a queue kick.
  vsock.OnDeviceReady();
  EXPECT_EQ(vsock.HandleQueueNotify(0), ZX_OK);
}

TEST(VirtioVsockProxyIntegration, HostVsockEndpointRegistersListener) {
  fsl::MessageLoop loop;
  std::unique_ptr<component::ApplicationContext> context =
      component::ApplicationContext::CreateFromStartupInfo();

  machina::PhysMem phys;
  ASSERT_EQ(phys.Init(kGuestMemSize), ZX_OK);
  std::memset(reinterpret_cast<void*>(phys.addr()), 0, kGuestMemSize);

  VirtioVsockProxy vsock(phys, loop.async(), context->launcher().get());
  for (uint16_t i = 0; i < kNumQueues; ++i) {
    machina::VirtioQueue* queue = vsock.queue(i);
    ASSERT_NE(queue, nullptr);
    const uint64_t base = kQueueBase + i * kQueueStride;
    queue->set_size(kQueueSize);
    queue->set_desc_addr(base);
    queue->set_avail_addr(base + 0x1000);
    queue->set_used_addr(base + 0x2000);
  }
  ASSERT_EQ(vsock.Start(kGuestCid), ZX_OK);
  vsock.OnDeviceReady();

  // Reach the device's host-facing endpoint (channel-forwarded from the VMM
  // proxy) and register a host listener. A successful Listen proves the
  // HostVsockEndpoint forwarding path and the Listen wire encoding.
  zx::channel endpoint;
  ASSERT_EQ(vsock.ConnectToHostVsockEndpoint(&endpoint), ZX_OK);

  zx::channel acceptor_client, acceptor_server;
  ASSERT_EQ(zx::channel::create(0, &acceptor_client, &acceptor_server), ZX_OK);

  machina::HostVsockEndpointClient host_endpoint(std::move(endpoint));
  EXPECT_EQ(host_endpoint.Listen(/*port=*/12345, std::move(acceptor_client)),
            ZX_OK);
}

}  // namespace
