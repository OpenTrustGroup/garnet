// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_LIB_MACHINA_VIRTIO_FIDL_V2_H_
#define GARNET_LIB_MACHINA_VIRTIO_FIDL_V2_H_

#include <cstdint>
#include <vector>

#include <lib/zx/channel.h>
#include <zircon/types.h>

namespace machina {

// Ordinals for the fuchsia.virtualization.hardware methods the VMM drives. These
// are the 64-bit method ordinals emitted by fidlgen for the hardware binding;
// the hand-written client below must use the same values as the Rust device.
constexpr uint64_t kVirtioDeviceConfigureQueueOrdinal = 0x72b44fb963480b11ull;
constexpr uint64_t kVirtioDeviceNotifyQueueOrdinal = 0x6e3a61d652499244ull;
constexpr uint64_t kVirtioDeviceReadyOrdinal = 0x45707654f5d23c3full;
constexpr uint64_t kVirtioRngStartOrdinal = 0x620b3ed254febc0full;
constexpr uint64_t kVirtioVsockStartOrdinal = 0x56433562cf67ae0full;

// Ordinals for the fuchsia.virtualization.HostVsockEndpoint methods the VMM
// forwards to the vsock device on behalf of host clients.
constexpr uint64_t kHostVsockEndpointListenOrdinal = 0x0fd88f3b4767f2c7ull;
constexpr uint64_t kHostVsockEndpointConnectOrdinal = 0x4d12e10e946b43e4ull;

// Builds and sends a single request in the standard FIDL v2 wire format so the
// C++ VMM can drive ported Rust devices that decode with the ot-141 real Rust
// FIDL runtime, without importing a modern C++ FIDL runtime.
//
// Wire format (little-endian):
//   * 16-byte transactional header: txid(u32) | flags[3] | magic=1 |
//     ordinal(u64). flags[0] has the USE_V2_WIRE_FORMAT bit (0x02) set.
//     zx_channel_call fills the txid; one-way writes use txid 0.
//   * Body: the request struct laid out with FIDL v2 alignment, padded to a
//     multiple of 8 bytes. Callers insert padding explicitly via WritePadding.
//   * Handles: encoded inline as a 4-byte presence marker (0xFFFFFFFF present,
//     0 absent) at the handle field's offset; the handle itself travels in the
//     handle table, pushed in field order via AddHandle.
//
// The header/ordinal/send boilerplate is intentionally factored here so later
// devices (block, console, vsock, balloon) reuse it.
class V2Message {
 public:
  explicit V2Message(uint64_t ordinal);

  void WriteBool(bool value);
  void WriteU16(uint16_t value);
  void WriteU32(uint32_t value);
  void WriteU64(uint64_t value);

  // Appends |count| zero padding bytes (FIDL v2 struct/member alignment).
  void WritePadding(size_t count);

  // Moves |handle| into the message's handle table. Ownership transfers to the
  // channel on Call()/Send(); the caller must not close it afterwards.
  void AddHandle(zx_handle_t handle);

  // Issues a two-way call and blocks until the reply. Validates that the reply
  // carries the expected magic number and echoes this message's ordinal.
  zx_status_t Call(const zx::channel& channel);

  // Sends a one-way (fire-and-forget) request.
  zx_status_t Send(const zx::channel& channel);

 private:
  const uint64_t ordinal_;
  std::vector<uint8_t> bytes_;
  std::vector<zx_handle_t> handles_;
};

}  // namespace machina

#endif  // GARNET_LIB_MACHINA_VIRTIO_FIDL_V2_H_
