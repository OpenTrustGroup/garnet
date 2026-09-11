// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// End-to-end integration test for the out-of-process virtio_rng bridge. It lays
// out a one-descriptor split virtqueue inside a shared guest-memory VMO, drives
// the VirtioRngProxy (which launches the virtio_rng device component and talks to
// it over the hand-written v2 FIDL client), and verifies the device fills the
// descriptor's buffer with entropy through the shared VMO. No guest is booted;
// the proxy queue is programmed directly to stand in for the guest driver.

#include <atomic>
#include <cstring>

#include <virtio/virtio_ring.h>

#include "garnet/bin/guest/virtio_rng_proxy.h"
#include "garnet/lib/machina/phys_mem.h"
#include "garnet/lib/machina/virtio_queue.h"
#include "gtest/gtest.h"
#include "lib/app/cpp/application_context.h"
#include "lib/fsl/tasks/message_loop.h"

namespace {

// Fixed guest-physical offsets (== VMO offsets; the device maps the VMO at base
// 0) for the split virtqueue and its data buffer.
constexpr uint64_t kDescOffset = 0x1000;
constexpr uint64_t kAvailOffset = 0x2000;
constexpr uint64_t kUsedOffset = 0x3000;
constexpr uint64_t kBufferOffset = 0x4000;
constexpr uint32_t kBufferSize = 64;
constexpr uint16_t kQueueSize = 8;
constexpr size_t kGuestMemSize = 1 << 20;  // 1 MiB.

template <typename T>
volatile T* At(const machina::PhysMem& phys, uint64_t offset) {
  return reinterpret_cast<volatile T*>(phys.addr() + offset);
}

TEST(VirtioRngProxyIntegration, DeviceFillsDescriptorWithEntropy) {
  // The FIDL launcher proxy binds to the thread-default dispatcher; create the
  // loop first. It is never run: the proxy's interrupt wait must not fire (it
  // would call NotifyGuest on a device with no PCI bus), so completion is
  // detected by polling the used ring instead.
  fsl::MessageLoop loop;
  std::unique_ptr<component::ApplicationContext> context =
      component::ApplicationContext::CreateFromStartupInfo();

  machina::PhysMem phys;
  ASSERT_EQ(phys.Init(kGuestMemSize), ZX_OK);
  std::memset(reinterpret_cast<void*>(phys.addr()), 0, kGuestMemSize);

  // Lay out a one-descriptor chain: a device-writable buffer for entropy.
  auto* desc = At<vring_desc>(phys, kDescOffset);
  desc[0].addr = kBufferOffset;
  desc[0].len = kBufferSize;
  desc[0].flags = VRING_DESC_F_WRITE;
  desc[0].next = 0;

  auto* avail = At<vring_avail>(phys, kAvailOffset);
  avail->flags = 0;
  avail->ring[0] = 0;
  std::atomic_thread_fence(std::memory_order_release);
  avail->idx = 1;

  auto* used = At<vring_used>(phys, kUsedOffset);
  used->flags = 0;
  used->idx = 0;

  VirtioRngProxy rng(phys, loop.async(), context->launcher().get());

  // Stand in for the guest driver programming the queue registers.
  machina::VirtioQueue* queue = rng.queue(0);
  ASSERT_NE(queue, nullptr);
  queue->set_size(kQueueSize);
  queue->set_desc_addr(kDescOffset);
  queue->set_avail_addr(kAvailOffset);
  queue->set_used_addr(kUsedOffset);

  // Launch the device and run the virtio setup handshake.
  ASSERT_EQ(rng.Start(), ZX_OK);
  rng.OnDeviceReady();
  ASSERT_EQ(rng.HandleQueueNotify(0), ZX_OK);

  // Wait for the device to return the descriptor in the used ring.
  const zx::time deadline = zx::deadline_after(zx::sec(10));
  while (used->idx == 0 && zx::clock::get(ZX_CLOCK_MONOTONIC) < deadline) {
    zx::nanosleep(zx::deadline_after(zx::msec(10)));
  }
  std::atomic_thread_fence(std::memory_order_acquire);

  ASSERT_EQ(used->idx, 1) << "device did not complete the descriptor";
  EXPECT_EQ(used->ring[0].id, 0u);
  EXPECT_GT(used->ring[0].len, 0u) << "device reported no bytes written";

  // Confirm entropy actually landed in the shared buffer.
  const volatile uint8_t* buffer =
      reinterpret_cast<const volatile uint8_t*>(phys.addr() + kBufferOffset);
  bool any_nonzero = false;
  for (uint32_t i = 0; i < kBufferSize; ++i) {
    if (buffer[i] != 0) {
      any_nonzero = true;
      break;
    }
  }
  EXPECT_TRUE(any_nonzero) << "entropy buffer is still all zero";
}

}  // namespace
