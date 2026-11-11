// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#pragma once

#include <lib/fidl/coding.h>
#include <stdbool.h>
#include <stdint.h>
#include <zircon/types.h>
#include <zircon/compiler.h>

__BEGIN_CDECLS

#define GetMetaEventIdOrdinal ((uint32_t)1)
#define kRegistry_GetPhysicalVmo_Ordinal ((uint32_t)2)

struct GetPhysicalVmoResponse {
    FIDL_ALIGNDECL
    fidl_message_header_t hdr;
    uint32_t vmo_present;  // FIDL_HANDLE_PRESENT 或 FIDL_HANDLE_ABSENT
    size_t size;
};

struct get_meta_event_id_response {
    FIDL_ALIGNDECL
    fidl_message_header_t hdr;
    uint32_t id;
};

zx_status_t get_trace_vmo_and_size(zx_handle_t* out_vmo, size_t* out_size);
zx_status_t get_meta_event_id(const char* event_name, uint32_t* out_id);
__END_CDECLS
