// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/lib/machina/virtio_fidl_v2.h"

#include <cstring>

namespace machina {

namespace {

constexpr size_t kHeaderSize = 16;
constexpr uint8_t kMagicNumber = 1;
// HeaderFlags::USE_V2_WIRE_FORMAT (bit 1) lives in the first at-rest flags byte.
constexpr uint8_t kUseV2WireFormat = 0x02;

template <typename T>
void AppendLe(std::vector<uint8_t>* bytes, T value) {
  for (size_t i = 0; i < sizeof(T); ++i) {
    bytes->push_back(static_cast<uint8_t>(value & 0xff));
    value >>= 8;
  }
}

uint64_t ReadLe64(const uint8_t* bytes) {
  uint64_t value = 0;
  for (size_t i = 0; i < sizeof(uint64_t); ++i) {
    value |= static_cast<uint64_t>(bytes[i]) << (8 * i);
  }
  return value;
}

}  // namespace

V2Message::V2Message(uint64_t ordinal) : ordinal_(ordinal) {
  bytes_.reserve(kHeaderSize);
  // txid (filled by the kernel for two-way calls, 0 for one-way) and flags.
  for (size_t i = 0; i < 8; ++i) {
    bytes_.push_back(0);
  }
  // flags[0]: request the FIDL v2 wire format (HeaderFlags::USE_V2_WIRE_FORMAT),
  // which the ot-141 real Rust runtime requires to decode the message.
  bytes_[4] = kUseV2WireFormat;
  bytes_[7] = kMagicNumber;
  AppendLe<uint64_t>(&bytes_, ordinal_);
}

void V2Message::WriteBool(bool value) {
  bytes_.push_back(value ? 1 : 0);
}

void V2Message::WriteU16(uint16_t value) { AppendLe<uint16_t>(&bytes_, value); }

void V2Message::WriteU32(uint32_t value) { AppendLe<uint32_t>(&bytes_, value); }

void V2Message::WriteU64(uint64_t value) { AppendLe<uint64_t>(&bytes_, value); }

void V2Message::WritePadding(size_t count) {
  bytes_.insert(bytes_.end(), count, 0);
}

void V2Message::AddHandle(zx_handle_t handle) { handles_.push_back(handle); }

zx_status_t V2Message::Call(const zx::channel& channel) {
  // The device replies with an empty struct: just the 16-byte header. Size the
  // buffer generously so a future non-empty response is not truncated.
  uint8_t reply[64];
  zx_channel_call_args_t args = {};
  args.wr_bytes = bytes_.data();
  args.wr_handles = handles_.data();
  args.wr_num_bytes = static_cast<uint32_t>(bytes_.size());
  args.wr_num_handles = static_cast<uint32_t>(handles_.size());
  args.rd_bytes = reply;
  args.rd_handles = nullptr;
  args.rd_num_bytes = sizeof(reply);
  args.rd_num_handles = 0;

  uint32_t actual_bytes = 0;
  uint32_t actual_handles = 0;
  zx_status_t read_status = ZX_OK;
  zx_status_t status =
      channel.call(0, zx::time::infinite(), &args, &actual_bytes,
                   &actual_handles, &read_status);
  // The channel consumes the write handles regardless of outcome; drop our
  // copies so they are not closed again.
  handles_.clear();
  if (status != ZX_OK) {
    return status;
  }
  if (actual_bytes < kHeaderSize || reply[7] != kMagicNumber ||
      ReadLe64(&reply[8]) != ordinal_) {
    return ZX_ERR_INTERNAL;
  }
  return ZX_OK;
}

zx_status_t V2Message::Send(const zx::channel& channel) {
  zx_status_t status =
      channel.write(0, bytes_.data(), static_cast<uint32_t>(bytes_.size()),
                    handles_.data(), static_cast<uint32_t>(handles_.size()));
  handles_.clear();
  return status;
}

}  // namespace machina
