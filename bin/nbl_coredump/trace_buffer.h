// Copyright 2026 The GoldenRiverTek Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_NBL_COREDUMP_TRACE_BUFFER_H_
#define GARNET_BIN_NBL_COREDUMP_TRACE_BUFFER_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/types.h>

namespace nbl_coredump {

zx_vaddr_t GetTraceBuf(uint32_t group,
                       zx_vaddr_t trace_mem_va,
                       size_t trace_mem_size);

}  // namespace nbl_coredump

#endif  // GARNET_BIN_NBL_COREDUMP_TRACE_BUFFER_H_
