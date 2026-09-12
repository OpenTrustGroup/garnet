// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/lib/machina/virtio_device_client.h"

#include "garnet/lib/machina/virtio_fidl_v2.h"

namespace machina {

// FIDL v2 handle presence marker: a present handle encodes as 0xFFFFFFFF inline
// and travels in the handle table; an absent optional handle encodes as 0.
constexpr uint32_t kHandlePresent = 0xFFFFFFFFu;
constexpr uint32_t kHandleAbsent = 0u;

zx_status_t VirtioDeviceClient::ConfigureQueue(uint16_t queue, uint16_t size,
                                               uint64_t desc, uint64_t avail,
                                               uint64_t used) {
  // VirtioQueueConfig { queue u16@0, size u16@2, desc u64@8, avail u64@16,
  // used u64@24 } — 32 bytes with 4 bytes of alignment padding after |size|.
  V2Message message(kVirtioDeviceConfigureQueueOrdinal);
  message.WriteU16(queue);
  message.WriteU16(size);
  message.WritePadding(4);
  message.WriteU64(desc);
  message.WriteU64(avail);
  message.WriteU64(used);
  return message.Call(channel_);
}

zx_status_t VirtioDeviceClient::NotifyQueue(uint16_t queue) {
  // Request struct { queue u16@0 } padded to the 8-byte message alignment.
  V2Message message(kVirtioDeviceNotifyQueueOrdinal);
  message.WriteU16(queue);
  message.WritePadding(6);
  return message.Send(channel_);
}

zx_status_t VirtioDeviceClient::Ready(uint32_t negotiated_features) {
  // Request struct { negotiated_features u32@0 } padded to 8 bytes.
  V2Message message(kVirtioDeviceReadyOrdinal);
  message.WriteU32(negotiated_features);
  message.WritePadding(4);
  return message.Call(channel_);
}

zx_status_t VirtioRngClient::Start(uint64_t trap_addr, uint64_t trap_size,
                                   zx::guest guest, zx::event event,
                                   zx::vmo vmo, uint64_t phys_base) {
  // StartInfo { trap{addr u64@0, size u64@8}, guest handle@16, event handle@20,
  // vmo handle@24, phys_base u64@32 } — 40 bytes, the u64 forcing 4 bytes of
  // padding after the handles. Handles encode as inline presence markers; the
  // table order is guest, event, vmo.
  V2Message message(kVirtioRngStartOrdinal);
  message.WriteU64(trap_addr);
  message.WriteU64(trap_size);
  const bool has_guest = guest.is_valid();
  message.WriteU32(has_guest ? kHandlePresent : kHandleAbsent);
  message.WriteU32(kHandlePresent);  // event is a required handle.
  message.WriteU32(kHandlePresent);  // vmo is a required handle.
  message.WritePadding(4);
  message.WriteU64(phys_base);
  if (has_guest) {
    message.AddHandle(guest.release());
  }
  message.AddHandle(event.release());
  message.AddHandle(vmo.release());
  return message.Call(channel_);
}

zx_status_t VirtioVsockClient::Start(uint64_t trap_addr, uint64_t trap_size,
                                     zx::guest guest, zx::event event,
                                     zx::vmo vmo, uint64_t phys_base,
                                     uint32_t guest_cid) {
  // VirtioVsock.Start(StartInfo start_info, uint32 guest_cid,
  // vector<Listener> listeners). Request struct layout (FIDL v2):
  //   StartInfo { trap{addr u64@0, size u64@8}, guest handle@16, event handle@20,
  //     vmo handle@24, phys_base u64@32 } — 40 bytes, the u64 forcing 4 bytes of
  //     padding after the handles;
  //   guest_cid u32@40 with 4 bytes of padding;
  //   listeners vector { count u64@48, present u64@56 } — 16 bytes.
  // The listeners vector is sent empty (but present); dynamic host listeners are
  // registered later over HostVsockEndpoint rather than at Start.
  V2Message message(kVirtioVsockStartOrdinal);
  message.WriteU64(trap_addr);
  message.WriteU64(trap_size);
  const bool has_guest = guest.is_valid();
  message.WriteU32(has_guest ? kHandlePresent : kHandleAbsent);
  message.WriteU32(kHandlePresent);  // event is a required handle.
  message.WriteU32(kHandlePresent);  // vmo is a required handle.
  message.WritePadding(4);
  message.WriteU64(phys_base);
  message.WriteU32(guest_cid);
  message.WritePadding(4);
  // Empty present vector: element count 0 with an all-ones data-present marker.
  message.WriteU64(0);
  message.WriteU64(0xFFFFFFFFFFFFFFFFull);
  if (has_guest) {
    message.AddHandle(guest.release());
  }
  message.AddHandle(event.release());
  message.AddHandle(vmo.release());
  return message.Call(channel_);
}

zx_status_t HostVsockEndpointClient::Listen(uint32_t port,
                                            zx::channel acceptor) {
  // Listen(uint32 port, client_end:HostVsockAcceptor acceptor). Request struct
  // { port u32@0, acceptor handle@4 } — 8 bytes; the acceptor handle travels in
  // the handle table.
  V2Message message(kHostVsockEndpointListenOrdinal);
  message.WriteU32(port);
  message.WriteU32(kHandlePresent);
  message.AddHandle(acceptor.release());
  return message.Call(channel_);
}

}  // namespace machina
