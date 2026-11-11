// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "utrace_impl.h"

#include <inttypes.h>
#include <utility>
#include <atomic>
#include <fdio/util.h>
#include <zircon/syscalls.h>
#include <lib/zx/channel.h>
#include <lib/zx/vmo.h>
#include <string.h>
#include <stdio.h>

#define  TRACE_SERVICE_NAME     "/svc/utrace_link.TraceService"

zx_status_t get_meta_event_id(const char* event_name, uint32_t* out_id) {
    if (!event_name || !out_id) return ZX_ERR_INVALID_ARGS;

    size_t name_len = strlen(event_name);
    *out_id = 0;
    if (name_len > ZX_MAX_NAME_LEN) {
         return ZX_ERR_OUT_OF_RANGE;
    }

    uint32_t header_size = sizeof(fidl_message_header_t);
    uint32_t desc_size = sizeof(fidl_string_t);
    uint32_t aligned_name_len = FIDL_ALIGN(name_len);
    uint32_t payload_size = desc_size + aligned_name_len;
    uint32_t total_size = header_size + payload_size;

    uint8_t request_buffer[total_size];
    memset(request_buffer, 0, total_size);

    zx::channel registry_client, registry_service;
    zx_status_t status = zx::channel::create(0u, &registry_client, &registry_service);
    if (status != ZX_OK)
        return status;

    status = fdio_service_connect(TRACE_SERVICE_NAME, registry_service.release());
    if (status != ZX_OK) {
        printf("nbl_trace: failed to connect to service: %d\n", status);
        return status;
    }

    printf("nbl_trace: service connect success!\n");

    fidl_message_header_t* hdr = (fidl_message_header_t*)request_buffer;
    hdr->txid = 1;
    hdr->ordinal = GetMetaEventIdOrdinal;

    fidl_string_t* string_desc = (fidl_string_t*)(request_buffer + header_size);
    string_desc->size = (uint32_t)name_len;
    string_desc->data = (char*)FIDL_ALLOC_PRESENT;

    uint8_t* string_data = request_buffer + header_size + desc_size;
    memcpy(string_data, event_name, name_len);

    struct get_meta_event_id_response response;
    zx_handle_t handles[1];
    uint32_t actual_bytes, actual_handles;
    zx_status_t read_status;

    zx_channel_call_args_t args = {
        .wr_bytes = request_buffer,
        .wr_handles = nullptr,
        .rd_bytes = &response,
        .rd_handles = handles,
        .wr_num_bytes = total_size,
        .wr_num_handles = 0,
        .rd_num_bytes = sizeof(response),
        .rd_num_handles = 1,
    };

    status = zx_channel_call(
        registry_client.get(),
        0,
        zx_deadline_after(ZX_MSEC(100)),
        &args,
        &actual_bytes,
        &actual_handles,
        &read_status);

    if (status != ZX_OK) {
        printf("nbl_trace: zx_channel_call failed: %d\n", status);
        return status;
    }
    if (read_status != ZX_OK) {
        printf("nbl_trace: read phase failed: %d\n", read_status);
        return read_status;
    }

    if (actual_bytes != sizeof(response)) {
        printf("nbl_trace: unexpected response size %u (expected %zu)\n",
               actual_bytes, sizeof(response));
        return ZX_ERR_BAD_STATE;
    }
    if (response.hdr.ordinal != GetMetaEventIdOrdinal) {
        printf("nbl_trace: wrong ordinal %u\n", response.hdr.ordinal);
        return ZX_ERR_WRONG_TYPE;
    }

    *out_id = response.id;
    return ZX_OK;
}

static zx_status_t get_physical_vmo(zx_handle_t registry_client, zx::vmo* out_vmo, size_t* out_size) {
    fidl_message_header_t request = {};
    request.ordinal = kRegistry_GetPhysicalVmo_Ordinal;
    static std::atomic<uint32_t> next_txid(1);
    uint32_t my_txid = next_txid.fetch_add(1);
    request.txid = my_txid;

    printf("nbl_trace: Sending request with txid=%u\n", my_txid);
    zx_status_t status = zx_channel_write(registry_client, 0, &request, sizeof(request), nullptr, 0);
    if (status != ZX_OK) {
        printf("nbl_trace: zx_channel_write failed: %d\n", status);
        return status;
    }
    printf("nbl_trace: Request sent.\n");

    zx_signals_t observed;
    status = zx_object_wait_one(registry_client, ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                 zx_deadline_after(ZX_MSEC(500)), &observed);
    if (status != ZX_OK) {
        printf("nbl_trace: zx_object_wait_one failed: %d\n", status);
        return status;
    }
    if (observed & ZX_CHANNEL_PEER_CLOSED) {
        printf("nbl_trace: Peer closed before response.\n");
        return ZX_ERR_PEER_CLOSED;
    }
    if (!(observed & ZX_CHANNEL_READABLE)) {
        printf("nbl_trace: No readable signal after wait.\n");
        return ZX_ERR_BAD_STATE;
    }
    printf("nbl_trace: Channel readable, proceeding to read.\n");

    uint8_t response_buffer[sizeof(GetPhysicalVmoResponse)];
    zx_handle_t response_handles[1];
    uint32_t actual_bytes, actual_handles;
    status = zx_channel_read(registry_client, 0, response_buffer, response_handles,
                              sizeof(response_buffer), 1, &actual_bytes, &actual_handles);
    if (status != ZX_OK) {
        printf("nbl_trace: zx_channel_read failed: %d\n", status);
        return status;
    }
    printf("nbl_trace: Read %u bytes, %u handles\n", actual_bytes, actual_handles);

    if (actual_bytes != sizeof(GetPhysicalVmoResponse)) {
        printf("nbl_trace: Unexpected response size: %u\n", actual_bytes);
        return ZX_ERR_BAD_STATE;
    }
    auto response = reinterpret_cast<GetPhysicalVmoResponse*>(response_buffer);
    if (response->hdr.txid != my_txid) {
        printf("nbl_trace: txid mismatch: expected %u, got %u\n", my_txid, response->hdr.txid);
        return ZX_ERR_BAD_STATE;
    }
    if (response->hdr.ordinal != kRegistry_GetPhysicalVmo_Ordinal) {
        printf("nbl_trace: Unexpected ordinal: %u\n", response->hdr.ordinal);
        return ZX_ERR_WRONG_TYPE;
    }

    if (response->vmo_present == FIDL_HANDLE_PRESENT) {
        if (actual_handles != 1) {
            printf("nbl_trace: Expected 1 handle, got %u\n", actual_handles);
            return ZX_ERR_BAD_STATE;
        }
        if (response->size == 0) {
            printf("nbl_trace: Received VMO with zero size\n");
            zx_handle_close(response_handles[0]);
            return ZX_ERR_BAD_STATE;
        }
        *out_vmo = zx::vmo(response_handles[0]);
        *out_size = response->size;
        printf("nbl_trace: Received VMO handle=%d, size=%zu\n", response_handles[0], response->size);
    } else if (response->vmo_present == FIDL_HANDLE_ABSENT) {
        return ZX_ERR_SHOULD_WAIT;
    } else {
        printf("nbl_trace: Unexpected VMO presence flag: %u\n", response->vmo_present);
        return ZX_ERR_BAD_STATE;
    }

    return ZX_OK;
}

zx_status_t get_trace_vmo_and_size(zx_handle_t* out_vmo, size_t* out_size) {

    zx::channel registry_client, registry_service;
    zx_status_t status = zx::channel::create(0u, &registry_client, &registry_service);
    if (status != ZX_OK) {
        printf("nbl_trace: failed to create trace VMO channel: %d\n", status);
        return status;
    }

    status = fdio_service_connect(TRACE_SERVICE_NAME, registry_service.release());
    if (status != ZX_OK) {
        printf("nbl_trace: failed to connect to service: %d\n", status);
        return status;
    }

    printf("nbl_trace: service connect success!\n");

    zx::vmo physical_vmo;
    size_t trace_size;
    status = get_physical_vmo(registry_client.get(), &physical_vmo, &trace_size);
    if (status == ZX_OK) {
        printf("nbl_trace: got physical VMO: handle %d, size %" PRIu64 "\n",
        physical_vmo.get(), trace_size);
        if (out_vmo) {
            *out_vmo = physical_vmo.release();
            *out_size = trace_size;
        }
    } else {
        if (out_vmo) {
            *out_vmo = ZX_HANDLE_INVALID;
            *out_size = 0;
        }
        return status;
    }

    return ZX_OK;
}
