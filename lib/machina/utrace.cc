// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2024 The GoldenRiverTek Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <atomic>
#include <vector>

#include <iostream>
#include <thread>

#include <acrn/atomic.h>

#include <libfdt.h>
#include <zircon/device/ktrace.h>
#include <zircon/device/sysinfo.h>
#include <zircon/nbl_trace/nbl_trace.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include "garnet/lib/machina/fdt_utils.h"
#include "garnet/lib/machina/utrace.h"
#include "lib/fsl/handles/object_info.h"

static constexpr char kResourcePath[] = "/dev/misc/sysinfo";
static zx_status_t get_root_resource(zx::resource* resource) {
  int fd = open(kResourcePath, O_RDWR);
  if (fd < 0)
    return ZX_ERR_IO;
  zx_handle_t rsc_handle;
  ssize_t n = ioctl_sysinfo_get_root_resource(fd, &rsc_handle);
  resource->reset(rsc_handle);
  close(fd);
  return n < 0 ? ZX_ERR_IO : ZX_OK;
}

static bool is_fifo_mode(ktrace_ringbuf_t* rb) {
  return (rb->mode == KTRACE_MODE_FIFO);
}

static bool is_snapshot_mode(ktrace_ringbuf_t* rb) {
  return (rb->mode == KTRACE_MODE_SNAPSHOT);
}

static volatile char* ktrace_start_addr(ktrace_ringbuf_t* rb) {
  return is_snapshot_mode(rb) ? (rb->data + rb->meta_len) : rb->data;
}

static uint32_t ktrace_buf_len(ktrace_ringbuf_t* rb) {
  return is_snapshot_mode(rb) ? (rb->sz - rb->meta_len) : rb->sz;
}

static bool should_alloc_again(ktrace_ringbuf_t* rb,
                               uint64_t off,
                               size_t size) {
  bool wrapped = ((off % ktrace_buf_len(rb)) < size);

  // Here we filled a dummy trace record to skip the wrapped buffer
  if (unlikely(wrapped)) {
    // each trace record is guaranteed to be mutiplier of 4, and ring buffer
    // size is also multiplier of 4. Thus, we can simply cast the off to
    // uint32_t.
    auto tag = (uint32_t*)(ktrace_start_addr(rb) + (off % ktrace_buf_len(rb)));
    *tag = KTRACE_TAG(DUMMY_EVT, 0, size);
  }

  return wrapped;
}

static void* utrace_alloc_space(std::shared_ptr<machina::Utrace> trace,
                                uint32_t tag) {
  FXL_CHECK(trace != nullptr);
  if (trace == nullptr)
    return nullptr;
  auto rb = reinterpret_cast<ktrace_ringbuf_t*>(trace->GetTraceBuf(GRP_KTRACE));
  if (!(rb && rb->enable.load() && (KTRACE_GROUP(tag) & rb->grpmask)))
    return nullptr;

  if (unlikely(KTRACE_GRP_META == KTRACE_GROUP(tag))) {
    if (is_snapshot_mode(rb)) {
        auto len = KTRACE_LEN(tag);
        uint64_t off = (uint32_t)(rb->meta_write_pos.fetch_add(len));
        if (unlikely(off > KTRACE_META_LEN)) {
            rb->enable.store(0);
            return nullptr;
        }
        return (uint8_t*)rb->data + off;
    }
  }

  auto len = KTRACE_LEN(tag);
  uint64_t off = (uint64_t)(rb->write_pos.fetch_add(len));

  if (unlikely(should_alloc_again(rb, off, len)))
    off = (uint64_t)(rb->write_pos.fetch_add(len));

  if (unlikely(is_fifo_mode(rb) &&
               ((off - rb->read_pos) > ktrace_buf_len(rb)))) {
    // buf is overflow, just stop recording
    rb->enable.store(0);
    return nullptr;
  }

  return (uint8_t*)ktrace_start_addr(rb) + (off % ktrace_buf_len(rb));
}

void utrace(uint32_t tag,
            uint8_t meta_category,
            uint8_t meta_event,
            uint8_t meta_a,
            uint64_t a,
            uint8_t meta_b,
            uint64_t b,
            uint8_t meta_c,
            uint64_t c,
            uint8_t meta_d,
            uint64_t d) {
  auto trace = machina::Utrace::GetInstanceNoLock();
  if (!trace)
    return;
  FXL_CHECK(trace != nullptr);
  ktrace_rec_comm_t* rec = (ktrace_rec_comm_t*)utrace_alloc_space(trace, tag);
  if (rec == nullptr)
    return;
  rec->ts = zx_ticks_get();
  rec->tag = tag;
  rec->tid = (uint32_t)(fsl::GetCurrentThreadKoid());
  rec->curr_cpu = 0;
  rec->meta_mask = (uint64_t)meta_d | ((uint64_t)meta_c << 8) |
                   ((uint64_t)meta_b << 16) | ((uint64_t)meta_a << 24) |
                   ((uint64_t)meta_event << 32) |
                   ((uint64_t)meta_category << 40);
  rec->a = a;
  rec->b = b;
  rec->c = c;
  rec->d = d;
}

namespace machina {

static constexpr char kKtraceDevPath[] = "/dev/misc/ktrace";

// Static methods should be defined outside the class.
std::shared_ptr<Utrace> Utrace::pinstance_{nullptr};
std::mutex Utrace::mutex_;

// The first time we call GetInstance we will lock the storage location
// and then we make sure again that the variable is null and then we
// set the value. RU:
std::shared_ptr<Utrace> Utrace::GetInstance(void) {
  std::lock_guard<std::mutex> lock(mutex_);
  if (pinstance_ == nullptr)
    pinstance_ = std::shared_ptr<Utrace>(new Utrace());
  return pinstance_;
}

zx_status_t Utrace::SetTraceBufToKernel(void) {
  int fd = open(kKtraceDevPath, O_WRONLY);
  if (fd < 0) {
    FXL_LOG(ERROR) << "failed to open ktrace!";
    return ZX_ERR_BAD_PATH;
  }

  uint64_t args[2] = {trace_mem_pa_, trace_mem_sz_};

  FXL_LOG(INFO) << "Utrace::SetTraceBufToKernel, pa: " << args[0]
                << ", size: " << args[1];

  zx_status_t status = ioctl_nbl_trace_set_buf(fd, args);
  if (status != ZX_OK)
    FXL_LOG(ERROR) << "ioctl_nbl_trace_set_buf failed: status=" << status;

  close(fd);
  return status;
}

zx_status_t Utrace::MapTraceBuf(Guest& guest, bool is_sos) {
  if (!trace_mem_pa_ || !trace_mem_sz_)
    return ZX_ERR_NOT_FOUND;

  if (guest.vmar() == ZX_HANDLE_INVALID)
    return ZX_ERR_INVALID_ARGS;

  zx::vmo vmo;
  zx::resource root_resource;

  zx_status_t status = get_root_resource(&root_resource);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to get root resource " << status;
    return status;
  }

  status = zx_vmo_create_physical(root_resource.get(), trace_mem_pa_,
                                  trace_mem_sz_, vmo.reset_and_get_address());
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to create physical VMO " << status;
    return status;
  }

  status = vmo.set_cache_policy(ZX_CACHE_POLICY_CACHED);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to set cache policy on VMO " << status;
    return status;
  }

  // mapping for nebula internal use
  uint32_t map_flags = ZX_VM_FLAG_PERM_READ | ZX_VM_FLAG_PERM_WRITE;
  status = zx_vmar_map(zx_vmar_root_self(), map_flags, 0, vmo.get(), 0,
                       trace_mem_sz_, &trace_mem_va_);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to map trace physical memory " << status;
    return status;
  }

  FXL_CHECK(vmo);
  trace_vmo_ = std::move(vmo);

  return ZX_OK;
}

zx_status_t Utrace::PatchTraceDts(Guest& guest, uintptr_t guest_phys_base) {
  uintptr_t dtb_offset = guest.dtb_spec().base - guest_phys_base;
  size_t dtb_size = guest.dtb_spec().size;

  // Validate device tree.
  void* dtb = guest.phys_mem().as<void>(dtb_offset, dtb_size);

  int ret = fdt_open_into(dtb, dtb, dtb_size);
  if (ret < 0) {
    FXL_LOG(INFO) << "Invalid device tree";
    return ZX_ERR_IO_DATA_INTEGRITY;
  }

  int reserved_mem_offs = fdt_path_offset(dtb, "/reserved-memory");
  if (reserved_mem_offs < 0) {
    FXL_LOG(INFO) << "can not find /reserved-memory, now create a new node";

    reserved_mem_offs = fdt_add_subnode(dtb, 0, "reserved-memory");
    check_status(reserved_mem_offs, "reserved-memory");
    ret = fdt_setprop(dtb, reserved_mem_offs, "ranges", nullptr, 0);
    check_status(ret, "ranges");
    ret = fdt_setprop_cell(dtb, reserved_mem_offs, "#size-cells", 0x02);
    check_status(ret, "#size-cells");
    ret = fdt_setprop_cell(dtb, reserved_mem_offs, "#address-cells", 0x02);
    check_status(ret, "#address-cells");
  }

  int offs = fdt_node_offset_by_compatible(dtb, reserved_mem_offs,
                                            "mediatek,nbl_trace");
  if (offs < 0) {
    offs = fdt_subnode_offset(dtb, reserved_mem_offs, "nbl_trace");
  }
  if (offs < 0) {
    offs = fdt_add_subnode(dtb, reserved_mem_offs, "nbl_trace");
    check_status(offs, "nbl_trace");
  }

  ret = fdt_setprop_string(dtb, offs, "compatible", "mediatek,nbl_trace");
  check_status(ret, "compatible");
  ret = fdt_setprop_cells_u64(dtb, offs, "reg", 2, trace_mem_pa_,
                              trace_mem_sz_);
  check_status(ret, "reg");
  ret = fdt_setprop(dtb, offs, "no_map", nullptr, 0);
  check_status(ret, "no-map");

  fdt_pack(dtb);

  return ZX_OK;
}

zx_status_t Utrace::TraceMemFromDtb(Guest& guest,
                                    uintptr_t guest_phys_base,
                                    uint8_t enable) {
  uint64_t gpaddr, gsize;
  auto dtb_spec = guest.dtb_spec();
  uintptr_t dtb_offset = dtb_spec.base - guest_phys_base;
  size_t dtb_size = dtb_spec.size;
  size_t trace_enable = enable;

  // Validate device tree.
  void* dtb = guest.phys_mem().as<void>(dtb_offset, dtb_size);

  int ret = fdt_open_into(dtb, dtb, dtb_size);
  if (ret < 0) {
    FXL_LOG(ERROR) << "Invalid device tree";
    return ZX_ERR_IO_DATA_INTEGRITY;
  }

  int offs = fdt_path_offset(dtb, "/reserved-memory");
  if (offs < 0) {
    FXL_LOG(ERROR) << "/reserved-memory not found";
    return ZX_ERR_NO_RESOURCES;
  }

  offs = fdt_node_offset_by_compatible(dtb, offs, "mediatek,nbl_trace");
  if (offs < 0) {
    FXL_LOG(ERROR) << "mediatek,nbl_trace is not found";
    return ZX_ERR_NO_RESOURCES;
  }

  ret = fdt_getprop_cells_u64(dtb, offs, "reg", 2, &gpaddr, &gsize);
  if (ret < 0) {
    FXL_LOG(ERROR) << "mediatek,nbl_trace reg failed";
    return ZX_ERR_NO_RESOURCES;
  }

  FXL_LOG(INFO) << "nbl_trace: mem-enable " << trace_enable;

  if (gsize < NBL_TRACE_MIN_RESERVE_MEM) {
    FXL_LOG(ERROR) << "nbl_trace: reservation is smaller than the minimum "
                   << "buffer: size=0x" << std::hex << gsize;
    return ZX_ERR_OUT_OF_RANGE;
  }

  if (!trace_enable) {
    ret = fdt_setprop_cells_u64(dtb, offs, "reg", 2, gpaddr,
                                NBL_TRACE_MIN_RESERVE_MEM);
    check_status(ret, "reg");
  }

  trace_mem_pa_ = gpaddr;
  trace_mem_sz_ = gsize;

  fdt_pack(dtb);

  if (!trace_enable) {
    trace_mem_sz_ = NBL_TRACE_MIN_RESERVE_MEM;
  }

  FXL_LOG(INFO) << "nbl_trace: paddr & size " << trace_mem_pa_ << " "
                << trace_mem_sz_ << " #" << __func__;
  return ZX_OK;
}

zx_status_t Utrace::PatchNblCoredumpDts(Guest& guest,
                                         uintptr_t guest_phys_base) {
  if (!trace_mem_pa_ || !trace_mem_sz_ || guest.nbl_coredump_irq() < 32) {
    return ZX_ERR_INVALID_ARGS;
  }

  auto dtb_spec = guest.dtb_spec();
  uintptr_t dtb_offset = dtb_spec.base - guest_phys_base;
  void* dtb = guest.phys_mem().as<void>(dtb_offset, dtb_spec.size);
  int ret = fdt_open_into(dtb, dtb, dtb_spec.size);
  if (ret < 0) {
    FXL_LOG(ERROR) << "Invalid device tree";
    return ZX_ERR_IO_DATA_INTEGRITY;
  }

  int root_offs = fdt_path_offset(dtb, "/");
  if (root_offs < 0) {
    return ZX_ERR_NO_RESOURCES;
  }

  int device_offs = fdt_subnode_offset(dtb, root_offs, "nbl_coredump");
  if (device_offs < 0) {
    device_offs = fdt_add_subnode(dtb, root_offs, "nbl_coredump");
    check_status(device_offs, "nbl_coredump");
  }

  ret = fdt_setprop_string(dtb, device_offs, "compatible", "grt,nbl_coredump");
  check_status(ret, "compatible");
  ret = fdt_setprop_cells_u64(dtb, device_offs, "reg", 2, trace_mem_pa_,
                              trace_mem_sz_);
  check_status(ret, "reg");

  uint32_t cells_size = 3;
  guest.GetGICInterruptCellSize(dtb, cells_size);

  std::vector<uint32_t> props;
  props.push_back(cpu_to_fdt32(GIC_FDT_IRQ_TYPE_SPI));
  props.push_back(cpu_to_fdt32(guest.nbl_coredump_irq() - 32));
  props.push_back(cpu_to_fdt32(GIC_FDT_IRQ_FLAGS_EDGE_LO_HI));
  if (cells_size == 4) {
    props.push_back(0);
  }

  ret = fdt_setprop(dtb, device_offs, "interrupts", props.data(),
                    props.size() * sizeof(uint32_t));
  check_status(ret, "interrupts");

  fdt_pack(dtb);
  return ZX_OK;
}

zx_vaddr_t Utrace::GetTraceBuf(uint32_t group, size_t* buffer_size) {
  if (buffer_size != nullptr)
    *buffer_size = 0;

  if (!buf() || group >= GRP_TYPE_CNT ||
      trace_mem_sz_ < sizeof(nbl_trace_header_t))
    return 0;

  auto header = reinterpret_cast<nbl_trace_header_t*>(trace_mem_va_);
  if (header->magic != NBL_TRACE_MAGIC)
    // trace buffer is not ready
    return 0;

  if (header->tracer_cnt > GRP_TYPE_CNT || group >= header->tracer_cnt ||
      header->buf_offs < sizeof(*header) || header->buf_offs > trace_mem_sz_)
    return 0;

  auto info = &header->tracers[group];
  if (!info->supported)
    // this tracer group is not supported
    return 0;

  const size_t available_size = trace_mem_sz_ - header->buf_offs;
  if (info->buf_offs > available_size || info->buf_size == 0 ||
      info->buf_size > available_size - info->buf_offs)
    return 0;

  if (buffer_size != nullptr)
    *buffer_size = info->buf_size;

  return trace_mem_va_ + header->buf_offs + info->buf_offs;
}

}  // namespace machina
