// Copyright 2024 The GoldenRiverTek Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#pragma once

#include <zircon/types.h>

#ifdef __cplusplus
#include <atomic>
typedef std::atomic<uint64_t> atomic_ullong;
typedef std::atomic<uint32_t> atomic_uint;
#else
#include <stdatomic.h>
#endif

#include <zircon/ktrace.h>
#include <zircon/nbl_trace/ktrace.h>

typedef struct {
  uint64_t magic;
#define NBL_SCHED_TRACE_MAGIC 0x5472617363686564  // Trasched
  atomic_ullong write_pos;
  uint64_t read_pos;
#define KTRACE_MODE_FIFO        0
#define KTRACE_MODE_SNAPSHOT    1
  uint32_t mode:1;
  uint32_t sz:31;
  atomic_uint enable;
  // events we supported
  uint32_t support_events;
  uint32_t set_events;
  char events_name[TRACE_EVENT_CNT][EVENT_NAME_LEN_MAX];
  uint32_t state;
  uint32_t grpmask;
  uint32_t meta_len;
  atomic_uint meta_write_pos;
  atomic_uint meta_event_index;
  uint32_t reserved[28];
  char data[];

} utrace_ringbuf_t;

struct nbl_utrace_buf {
    zx_handle_t vmo;
    size_t size;
    void* buf;
};

#ifdef __cplusplus
extern "C" {
#endif

//nbl_trace_register_event is used to dynamically register
//event names and must only be called once during initialization.
uint32_t nbl_trace_register_event(const char* event_name);
void nbl_utrace_comm(uint32_t tag,
                 uint8_t meta_category,
                 uint8_t meta_event,
                 uint8_t meta_a,
                 uint64_t a,
                 uint8_t meta_b,
                 uint64_t b,
                 uint8_t meta_c,
                 uint64_t c,
                 uint8_t meta_d,
                 uint64_t d);

#ifdef __cplusplus
}
#endif
