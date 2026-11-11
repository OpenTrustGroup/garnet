// Copyright 2026 The GoldenRiverTek Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/bin/nbl_coredump/trace_buffer.h"

#include <nbl_trace/trace.h>

namespace nbl_coredump {

zx_vaddr_t GetTraceBuf(uint32_t group,
                       zx_vaddr_t trace_mem_va,
                       size_t trace_mem_size) {
  if (!trace_mem_va || trace_mem_size < sizeof(nbl_trace_header_t) ||
      group >= GRP_TYPE_CNT) {
    return 0;
  }

  auto header = reinterpret_cast<nbl_trace_header_t*>(trace_mem_va);
  if (header->magic != NBL_TRACE_MAGIC) {
    return 0;
  }

  if (header->tracer_cnt > GRP_TYPE_CNT || group >= header->tracer_cnt ||
      header->buf_offs < sizeof(*header) || header->buf_offs > trace_mem_size) {
    return 0;
  }

  auto info = &header->tracers[group];
  if (!info->supported) {
    return 0;
  }

  const size_t available_size = trace_mem_size - header->buf_offs;
  if (info->buf_offs > available_size ||
      info->buf_size < sizeof(nebula_core_dump_buf_t) ||
      info->buf_size > available_size - info->buf_offs) {
    return 0;
  }

  return trace_mem_va + header->buf_offs + info->buf_offs;
}

}  // namespace nbl_coredump
