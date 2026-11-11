#include <stdio.h>
#include <stdatomic.h>
#include <zircon/syscalls.h>
#include <zircon/process.h>
#include <utrace/nbl_utrace.h>
#include "utrace_impl.h"

static struct nbl_utrace_buf g_utrace_buf = {0};
static atomic_bool trace_buffer_initialed = false;
static atomic_bool trace_buffer_mapping = false;
static atomic_int_fast64_t trace_buffer_retry_after = 0;
static atomic_uint trace_buffer_retry_count = 0;

static const zx_duration_t kTraceBufferInitialRetry = ZX_MSEC(5);
static const zx_duration_t kTraceBufferMaxRetry = ZX_MSEC(100);
static const zx_duration_t kTraceBufferErrorRetry = ZX_SEC(1);

static bool is_fifo_mode(utrace_ringbuf_t* rb) {
    return (rb->mode == KTRACE_MODE_FIFO);
}

static bool is_snapshot_mode(utrace_ringbuf_t* rb) {
    return (rb->mode == KTRACE_MODE_SNAPSHOT);
}

static volatile char* ktrace_start_addr(utrace_ringbuf_t* rb) {
    return is_snapshot_mode(rb) ?
        (rb->data + rb->meta_len) : rb->data;
}

static uint32_t ktrace_buf_len(utrace_ringbuf_t* rb) {
    return is_snapshot_mode(rb) ?
        (rb->sz - rb->meta_len) : rb->sz;
}

static zx_koid_t get_current_thread_koid(void) {
  zx_info_handle_basic_t info;
  zx_status_t status =
      zx_object_get_info(zx_thread_self(), ZX_INFO_HANDLE_BASIC, &info,
                         sizeof(info), NULL, NULL);
  return status == ZX_OK ? info.koid : ZX_KOID_INVALID;
}

static void* get_trace_buf(struct nbl_utrace_buf* trace, uint32_t group) {
    if (!trace->buf)
        return NULL;

    nbl_trace_header_t* header = trace->buf;
    if (header->magic != NBL_TRACE_MAGIC)
        // trace buffer is not ready
        return NULL;

    nbl_tracer_info_t* info = &header->tracers[group];
    if (!info->supported)
        // this tracer group is not supported
        return NULL;

    return trace->buf + header->buf_offs + info->buf_offs;
}

static bool should_alloc_again(utrace_ringbuf_t* rb, uint64_t off, size_t size) {
    bool wrapped = ((off % ktrace_buf_len(rb)) < size);

    // Here we filled a dummy trace record to skip the wrapped buffer
    if (unlikely(wrapped)) {
        // each trace record is guaranteed to be multiplier of 4, and ring buffer size is also
        // multiplier of 4. Thus, we can simply cast the off to uint32_t.
        uint32_t* tag =
            (uint32_t*)(ktrace_start_addr(rb) + (off % ktrace_buf_len(rb)));
        *tag = KTRACE_TAG(DUMMY_EVT, 0, size);
    }

    return wrapped;
}

static inline bool ready_to_go(struct nbl_utrace_buf* trace) {
    return trace && trace->vmo && trace->size && trace->buf;
}

static void* alloc_space(struct nbl_utrace_buf* trace, uint32_t tag,
        bool always) {
    if (!ready_to_go(trace))
        return NULL;

    uint16_t group = KTRACE_GROUP(tag);
    utrace_ringbuf_t* rb = get_trace_buf(trace, GRP_KTRACE);
    if (!rb)
        return NULL;

    if (!always) {
        uint32_t enable = atomic_load(&rb->enable);
        if (!enable) {
            return NULL;
        }

        if (!(group & rb->grpmask)) {
            return NULL;
        }
    }

    if (unlikely(KTRACE_GRP_META == KTRACE_GROUP(tag))) {
        if (is_snapshot_mode(rb)) {
            int len = KTRACE_LEN(tag);
            uint64_t off = (uint32_t)atomic_fetch_add(&rb->meta_write_pos, len);
            if (unlikely(off > KTRACE_META_LEN)) {
                atomic_store(&rb->enable, false);
                return NULL;
            }
            return (uint8_t*)rb->data + off;
        }
    }

    if (unlikely(KTRACE_GRP_META == KTRACE_GROUP(tag))) {
        if (is_snapshot_mode(rb)) {
            int len = KTRACE_LEN(tag);
            uint64_t off = (uint32_t)atomic_fetch_add(&rb->meta_write_pos, len);
            if (unlikely(off > KTRACE_META_LEN)) {
                atomic_store(&rb->enable, false);
                return NULL;
            }
            return (uint8_t*)rb->data + off;
        }
    }

    int len = KTRACE_LEN(tag);
    uint64_t off = atomic_fetch_add(&rb->write_pos, len);

    if (unlikely(should_alloc_again(rb, off, len)))
        off = atomic_fetch_add(&rb->write_pos, len);

    if (unlikely(is_fifo_mode(rb) &&
        ((off - rb->read_pos) > ktrace_buf_len(rb)))) {
        // buf is overflow, just stop recording
        atomic_store(&rb->enable, false);
        return NULL;
    }

    return (uint8_t*)ktrace_start_addr(rb) + (off % ktrace_buf_len(rb));
}

static zx_status_t map_trace_buf() {
    size_t size = 0;
    zx_status_t status;
    zx_handle_t vmo = ZX_HANDLE_INVALID;
    status = get_trace_vmo_and_size(&vmo, &size);
    if (status != ZX_OK) {
        return status;
    }

    status = zx_vmo_set_cache_policy(vmo, ZX_CACHE_POLICY_CACHED);
    if (status != ZX_OK) {
        printf("nbl_trace: Failed to set cache policy on VMO: %d\n", status);
        zx_handle_close(vmo);
        return status;
    }

    uint32_t map_flags = ZX_VM_FLAG_PERM_READ | ZX_VM_FLAG_PERM_WRITE |
                         ZX_VM_FLAG_MAP_CONTIGUOUS;
    status = zx_vmar_map(zx_vmar_root_self(), map_flags, 0, vmo, 0, size,
                         (zx_vaddr_t*)&g_utrace_buf.buf);
    if (status != ZX_OK) {
        printf("nbl_trace: Failed to map trace physical memory: %d\n", status);
        zx_handle_close(vmo);
        return status;
    }

    g_utrace_buf.size = size;
    g_utrace_buf.vmo = vmo;

    return status;
}

static zx_duration_t next_trace_buffer_retry_delay(void) {
    uint32_t retry_count = atomic_fetch_add(&trace_buffer_retry_count, 1);
    zx_duration_t delay = kTraceBufferInitialRetry;

    while (retry_count > 0 && delay < kTraceBufferMaxRetry) {
        delay *= 2;
        --retry_count;
    }

    return delay > kTraceBufferMaxRetry ? kTraceBufferMaxRetry : delay;
}

static bool prepare_trace_buf(void) {
    zx_time_t now = zx_clock_get(ZX_CLOCK_MONOTONIC);
    zx_time_t retry_after = atomic_load(&trace_buffer_retry_after);
    if (now < retry_after) {
        return false;
    }

    bool expected = false;
    if (!atomic_compare_exchange_strong(&trace_buffer_mapping, &expected, true)) {
        return false;
    }

    if (atomic_load(&trace_buffer_initialed)) {
        atomic_store(&trace_buffer_mapping, false);
        return true;
    }

    zx_status_t status = map_trace_buf();
    if (status == ZX_OK) {
        atomic_store(&trace_buffer_retry_count, 0);
        atomic_store(&trace_buffer_initialed, true);
        atomic_store(&trace_buffer_mapping, false);
        printf("nbl_trace: trace buf map success\n");
        return true;
    }

    zx_duration_t delay = status == ZX_ERR_SHOULD_WAIT ?
        next_trace_buffer_retry_delay() : kTraceBufferErrorRetry;
    atomic_store(&trace_buffer_retry_after, now + delay);
    atomic_store(&trace_buffer_mapping, false);
    return false;
}

uint32_t nbl_trace_register_event(const char* event_name) {
    uint32_t new_event_id = 0;
    if (!event_name || event_name[0] == '\0') {
        printf("nbl_trace: Invalid event name\n");
        return 0;
    }

    get_meta_event_id(event_name, &new_event_id);

    return new_event_id;
}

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
                 uint64_t d) {
    if (unlikely(!atomic_load(&trace_buffer_initialed))) {
        if (!prepare_trace_buf()) {
            return;
        }
    }

    ktrace_rec_comm_t* rec = (ktrace_rec_comm_t*)alloc_space(&g_utrace_buf, tag, false);
    if (rec == NULL)
        return;

    rec->ts = zx_ticks_get();
    rec->tag = tag;
    rec->tid = (uint32_t)get_current_thread_koid();
    rec->curr_cpu = 0;
    rec->meta_mask = (uint64_t)meta_d |
                     ((uint64_t)meta_c << 8) |
                     ((uint64_t)meta_b << 16) |
                     ((uint64_t)meta_a << 24) |
                     ((uint64_t)meta_event << 32) |
                     ((uint64_t)meta_category << 40);
    rec->a = a;
    rec->b = b;
    rec->c = c;
    rec->d = d;
}
