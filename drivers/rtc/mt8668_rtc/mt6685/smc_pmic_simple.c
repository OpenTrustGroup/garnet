// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2024 The GoldenRiverTek Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/threads.h>
#include <ddk/debug.h>
#include <ddk/device.h>
#include <ddk/driver.h>
#include <string.h>

#include "smc_pmic_simple.h"

void smc_pmic_init(smc_pmic_client_t* client, uint8_t sid) {
    mtx_init(&client->lock, mtx_plain);
    client->sid = sid;
    client->vm_id = PMIC_SMC_VM_ID;
    client->pmic_hyp_base = NULL;
}

void smc_pmic_set_shared_memory(smc_pmic_client_t* client, void* base,
                                uint8_t vm_id) {
    client->pmic_hyp_base = base;
    client->vm_id = vm_id;
}

void smc_pmic_cleanup(smc_pmic_client_t* client) {
    client->sid = -1;
    client->pmic_hyp_base = NULL;
}

static zx_status_t pmic_hyp_write_request(smc_pmic_client_t* client,
                                          enum mtk_spmi_cmd_op cmd,
                                          uint16_t addr, uint32_t data,
                                          size_t len) {
    if (!client->pmic_hyp_base || client->vm_id >= VM_COUNT)
        return ZX_ERR_BAD_STATE;

    struct pmif_req request = {
        .sid = client->sid,
        .opc = cmd,
        .addr = addr,
        .data = data,
        .len = len,
    };
    volatile uint8_t* dst = client->pmic_hyp_base +
                            client->vm_id * sizeof(request);

    for (size_t i = 0; i < sizeof(request); ++i)
        dst[i] = ((const uint8_t*)&request)[i];

#if defined(__aarch64__)
    __asm__ volatile("dmb oshst" ::: "memory");
#endif
    return ZX_OK;
}

static zx_status_t smc_call(smc_pmic_client_t* client,
                            enum mtk_spmi_cmd_op cmd, uint16_t addr,
                            uint32_t data, size_t len,
                            zx_smc_result_t* result)
{
    zx_status_t status;
    zx_smc_parameters_t parameters;

    if (!result || len == 0 || len > PMIF_BYTECNT_MAX)
        return ZX_ERR_INVALID_ARGS;

    *result = (zx_smc_result_t){0};
    status = pmic_hyp_write_request(client, cmd, addr, data, len);
    if (status != ZX_OK)
        return status;

    parameters.func_id = MTK_SIP_KERNEL_PMIC_CONTROL;
    parameters.arg1 = CMD_TYPE(MTK_SPMI_CTRL);
    parameters.arg2 = SPMI_SMC_CMDA(client->vm_id, cmd, 0);
    parameters.arg3 = 0;
    parameters.arg4 = 0;
    parameters.arg5 = 0;
    parameters.arg6 = 0;
    parameters.client_id = 0;
    parameters.secure_os_id = 0;

    status = zx_smc_call(get_root_resource(), &parameters, result);
    if (status != ZX_OK) {
        zxlogf(ERROR, "%s Failed to send smcall %d\n", __func__, status);
        return status;
    }
    return ZX_OK;
}

int smc_pmic_write_reg(smc_pmic_client_t* client, uint16_t addr, uint8_t data) {
    mtx_lock(&client->lock);

    zx_smc_result_t result;
    zx_status_t status = smc_call(client, MTK_SPMI_WRITE, addr, data, 1, &result);

    mtx_unlock(&client->lock);

    if (status != ZX_OK)
        return status;
    if (result.arg2 != 0) {
        return ZX_ERR_IO;
    }

    return ZX_OK;
}

int smc_pmic_read_reg(smc_pmic_client_t* client, uint16_t addr, uint8_t* data) {
    mtx_lock(&client->lock);

    zx_smc_result_t result;
    zx_status_t status = smc_call(client, MTK_SPMI_READ, addr, 0, 1, &result);

    mtx_unlock(&client->lock);

    if (status != ZX_OK)
        return status;
    if (result.arg2 != 0) {
        return ZX_ERR_IO;
    }

    *data = (uint8_t)(result.arg1 & 0xFFFF);
    return ZX_OK;
}

int smc_pmic_bulk_write(smc_pmic_client_t* client, uint16_t start_addr,
                        const uint16_t* data, size_t count) {
    if (count == 0 || count > 16) {
        return ZX_ERR_INVALID_ARGS;
    }

    uint8_t bytes[32];
    for (size_t i = 0; i < count; i++) {
        bytes[i * 2] = (uint8_t)(data[i] & 0xFF);
        bytes[i * 2 + 1] = (uint8_t)((data[i] >> 8) & 0xFF);
    }

    mtx_lock(&client->lock);

    zx_status_t status = ZX_OK;
    uint16_t addr = start_addr;
    size_t offset = 0;
    size_t remaining = count * 2;

    while (remaining > 0 && status == ZX_OK) {
        size_t chunk = remaining > PMIF_BYTECNT_MAX ? PMIF_BYTECNT_MAX : remaining;
        uint32_t request_data = 0;
        memcpy(&request_data, &bytes[offset], chunk);

        zx_smc_result_t result;
        status = smc_call(client, MTK_SPMI_WRITE, addr, request_data, chunk, &result);

        if (status != ZX_OK || result.arg2 != 0) {
            status = ZX_ERR_IO;
            break;
        }

        addr += chunk;
        offset += chunk;
        remaining -= chunk;
    }

    mtx_unlock(&client->lock);
    return status;
}

int smc_pmic_bulk_read(smc_pmic_client_t* client, uint16_t start_addr,
                       uint16_t* data, size_t count) {
    if (count == 0 || count > 16) {
        return ZX_ERR_INVALID_ARGS;
    }

    uint8_t bytes[32];

    mtx_lock(&client->lock);

    zx_status_t status = ZX_OK;
    uint16_t addr = start_addr;
    size_t offset = 0;
    size_t remaining = count * 2;

    while (remaining > 0 && status == ZX_OK) {
        size_t chunk = remaining > PMIF_BYTECNT_MAX ? PMIF_BYTECNT_MAX : remaining;

        zx_smc_result_t result;
        status = smc_call(client, MTK_SPMI_READ, addr, 0, chunk, &result);

        if (status != ZX_OK || result.arg2 != 0) {
            status = ZX_ERR_IO;
            break;
        }

        uint32_t response_data = (uint32_t)result.arg1;
        memcpy(&bytes[offset], &response_data, chunk);

        addr += chunk;
        offset += chunk;
        remaining -= chunk;
    }

    mtx_unlock(&client->lock);

    if (status == ZX_OK) {
        for (size_t i = 0; i < count; i++) {
            data[i] = bytes[i * 2] | ((uint16_t)bytes[i * 2 + 1] << 8);
        }
    }

    return status;
}
