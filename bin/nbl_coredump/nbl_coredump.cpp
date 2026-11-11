// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <errno.h>
#include <algorithm>
#include <atomic>
#include <fbl/unique_ptr.h>
#include <fcntl.h>
#include <fdio/namespace.h>
#include <fdio/util.h>
#include <fdio/watcher.h>
#include <fuchsia/cpp/machina.h>
#include <inspector/inspector.h>
#include <inttypes.h>
#include <lib/zx/event.h>
#include <lib/zx/process.h>
#include <lib/zx/time.h>
#include <mutex>
#include <pretty/hexdump.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <task-utils/walker.h>
#include <threads.h>
#include <unistd.h>
#include <zircon/assert.h>
#include <zircon/crashlogger.h>
#include <zircon/device/ktrace.h>
#include <zircon/device/sysinfo.h>
#include <zircon/ktrace.h>
#include <zircon/process.h>
#include <zircon/processargs.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/exception.h>
#include <zircon/syscalls/port.h>
#include <zircon/threads.h>
#include <nbl_trace/trace.h>
#include <memory>
#include <string>
#include <utility>
#include <vector>
#include "../../lib/machina/utrace.h"
#include "garnet/bin/nbl_coredump/trace_buffer.h"
#include "third_party/crashpad/minidump/minidump_context_writer.h"
#include "third_party/crashpad/minidump/minidump_crashpad_info_writer.h"
#include "third_party/crashpad/minidump/minidump_exception_writer.h"
#include "third_party/crashpad/minidump/minidump_file_writer.h"
#include "third_party/crashpad/minidump/minidump_memory_info_writer.h"
#include "third_party/crashpad/minidump/minidump_memory_writer.h"
#include "third_party/crashpad/minidump/minidump_misc_info_writer.h"
#include "third_party/crashpad/minidump/minidump_module_writer.h"
#include "third_party/crashpad/minidump/minidump_simple_string_dictionary_writer.h"
#include "third_party/crashpad/minidump/minidump_system_info_writer.h"
#include "third_party/crashpad/minidump/minidump_thread_writer.h"
#include "third_party/crashpad/snapshot/memory_snapshot.h"
#include "third_party/crashpad/util/file/file_writer.h"
#include "third_party/crashpad/util/misc/uuid.h"
#include "third_party/crashpad/minidump/minidump_module_writer.h"

using namespace crashpad;

static zx::resource g_root_resource;

static std::atomic<nebula_core_dump_buf_t*> g_core_dump_buf(nullptr);

// copy from utils-impl.h
#define MAX_BUILDID_SIZE 64

// copy freom dso-list-impl.h
struct inspector_dsoinfo {
  struct inspector_dsoinfo* next;
  zx_vaddr_t base;
  char buildid[MAX_BUILDID_SIZE * 2 + 1];
  bool debug_file_tried;
  zx_status_t debug_file_status;
  char* debug_file;
  char name[];
};

static int verbosity_level = 0;

static zx_handle_t g_service_channel = ZX_HANDLE_INVALID;
static std::mutex g_service_channel_lock;
static zx::event g_service_state_event;
static uint64_t g_service_generation = 0;
static std::atomic<bool> g_ktrace_device_watcher_started(false);
static zx_handle_t dev_handle = ZX_HANDLE_INVALID;
static thrd_t g_crashlogger_service_thread;
static thrd_t g_trace_buffer_thread;
static thrd_t g_ktrace_device_watcher_thread;

static std::unique_ptr<component::ApplicationContext> g_application_context;

// The task that we are monitoring.
static zx_handle_t subject = ZX_HANDLE_INVALID;

// If true then s/w breakpoint instructions do not kill the process.
// After the backtrace is printed the thread quietly resumes.
// TODO: The default is on for now for development purposes.
// Ultimately will want to switch this to off.
static bool swbreak_backtrace_enabled = true;

// Same as basename, except will not modify |path|.
// This assumes there are no trailing /s.

static const char* cl_basename(const char* path) {
  const char* base = strrchr(path, '/');
  return base ? base + 1 : path;
}

void do_print_error(const char* file, int line, const char* fmt, ...) {
  const char* base = cl_basename(file);
  va_list args;
  va_start(args, fmt);
  fprintf(stderr, "crashlogger: %s:%d: ", base, line);
  vfprintf(stderr, fmt, args);
  fprintf(stderr, "\n");
  va_end(args);
}

void do_print_zx_error(const char* file,
                       int line,
                       const char* what,
                       zx_status_t status) {
  do_print_error(file, line, "%s: %d (%s)", what, status,
                 zx_status_get_string(status));
}

#define print_error(fmt...)                  \
  do {                                       \
    do_print_error(__FILE__, __LINE__, fmt); \
  } while (0)

#define print_zx_error(what, status)                     \
  do {                                                   \
    do_print_zx_error(__FILE__, __LINE__, (what),        \
                      static_cast<zx_status_t>(status)); \
  } while (0)

// While this should never fail given a valid handle,
// returns ZX_KOID_INVALID on failure.

static zx_koid_t get_koid(zx_handle_t handle) {
  zx_info_handle_basic_t info;
  if (zx_object_get_info(handle, ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                         NULL, NULL) < 0) {
    // This shouldn't ever happen, so don't just ignore it.
    fprintf(stderr, "Eh? ZX_INFO_HANDLE_BASIC failed\n");
    return ZX_KOID_INVALID;
  }
  return info.koid;
}

// Return true if the thread is to be resumed "successfully" (meaning the o/s
// won't kill it, and thus the kill process).

static bool is_resumable_swbreak(uint32_t excp_type) {
  if (excp_type == ZX_EXCP_SW_BREAKPOINT && swbreak_backtrace_enabled)
    return true;
  return false;
}

// ARM64 specific magic check
int have_swbreak_magic(const zx_thread_state_general_regs_t* regs) {
  return regs->r[0] == CRASHLOGGER_RESUME_MAGIC;
}

const char* excp_type_to_str(uint32_t type) {
  switch (type) {
    case ZX_EXCP_GENERAL:
      return "general fault";
    case ZX_EXCP_FATAL_PAGE_FAULT:
      return "fatal page fault";
    case ZX_EXCP_UNDEFINED_INSTRUCTION:
      return "undefined instruction";
    case ZX_EXCP_SW_BREAKPOINT:
      return "sw breakpoint";
    case ZX_EXCP_HW_BREAKPOINT:
      return "hw breakpoint";
    case ZX_EXCP_UNALIGNED_ACCESS:
      return "alignment fault";
    case ZX_EXCP_POLICY_ERROR:
      return "policy error";
    default:
      return "unknown fault";
  }
}

constexpr uint64_t kSysExceptionKey = 1166444u;
constexpr uint64_t kSelfExceptionKey = 0x646a65u;

// How much memory to dump, in bytes.
// Space for this is allocated on the stack, so this can't be too large.
constexpr size_t kMemoryDumpSize = 1024;
// Must less then kMemoryDumpSize
constexpr size_t kMemoryDumpLen = 256;

// Handle of the thread we're dumping.
// This is used by both the main thread and the self-dumper thread.
// However there is no need to lock it as the self-dumper thread only runs
// when the main thread has crashed.
zx_handle_t crashed_thread = ZX_HANDLE_INVALID;

// The exception that |crashed_thread| got.
uint32_t crashed_thread_excp_type;

bool write_general_regs(zx_handle_t thread, void* buf, size_t buf_size) {
  // The syscall takes a uint32_t.
  auto to_xfer = static_cast<uint32_t>(buf_size);
  auto status =
      zx_thread_write_state(thread, ZX_THREAD_STATE_GENERAL_REGS, buf, to_xfer);
  if (status < 0) {
    print_zx_error("unable to access general regs", status);
    return false;
  }
  return true;
}

zx_status_t MapTraceBuf(const nbl_trace_buf_info_t& trace_buf_info) {
  uintptr_t trace_mem_pa_ = trace_buf_info.phys_addr;
  size_t trace_mem_sz_ = trace_buf_info.size;
  zx_vaddr_t trace_mem_va_ = 0;
  zx::vmo vmo;
  zx_status_t status = ZX_ERR_BAD_HANDLE;

  if (g_core_dump_buf.load(std::memory_order_acquire)) {
    return ZX_OK;
  }

  if (!g_root_resource.is_valid()) {
    FXL_LOG(ERROR) << "nbl_coredump: root_resource is invalid ";
    return status;
  }

  if (trace_mem_pa_ == 0 || trace_mem_sz_ < sizeof(nbl_trace_header_t)) {
    FXL_LOG(ERROR) << "nbl_coredump: trace buffer is invalid ";
    return ZX_ERR_INVALID_ARGS;
  }

  status = zx_vmo_create_physical(g_root_resource.get(), trace_mem_pa_,
                                  trace_mem_sz_, vmo.reset_and_get_address());
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "nbl_coredump: Failed to create physical VMO " << status;
    return status;
  }

  status = vmo.set_cache_policy(ZX_CACHE_POLICY_CACHED);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "nbl_coredump: Failed to set cache policy on VMO "
                   << status;
    return status;
  }

  // mapping for nebula internal use
  uint32_t map_flags = ZX_VM_FLAG_PERM_READ | ZX_VM_FLAG_PERM_WRITE;
  status = zx_vmar_map(zx_vmar_root_self(), map_flags, 0, vmo.get(), 0,
                       trace_mem_sz_, &trace_mem_va_);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "nbl_coredump: Failed to map trace physical memory "
                   << status;
    return status;
  }

  auto core_dump_buf =
      reinterpret_cast<nebula_core_dump_buf_t*>(nbl_coredump::GetTraceBuf(
          GRP_NEBULA_CORE_DUMP, trace_mem_va_, trace_mem_sz_));
  if (!core_dump_buf) {
    FXL_LOG(INFO) << "nbl_coredump: core dump trace buffer is unavailable";
    zx_vmar_unmap(zx_vmar_root_self(), trace_mem_va_, trace_mem_sz_);
    return ZX_ERR_NOT_FOUND;
  }

  FXL_CHECK(vmo);
  g_core_dump_buf.store(core_dump_buf, std::memory_order_release);

  return ZX_OK;
}

static bool RegisterCrashloggerService() {
  zx_handle_t server_end = ZX_HANDLE_INVALID;

  // IOCTL_KTRACE_SET_NBL_COREDUMP_SERVICE transfers one server endpoint to
  // this process.  Keep it as the sole owner so concurrent callers cannot
  // replace the kernel's client endpoint with a new channel.
  std::lock_guard<std::mutex> guard(g_service_channel_lock);
  if (g_service_channel != ZX_HANDLE_INVALID) {
    return true;
  }

  int ktrace_fd = open("/dev/misc/ktrace", O_RDWR);
  if (ktrace_fd < 0) {
    int err = errno;
    printf("nbl_coredump: Failed to open /dev/misc/ktrace: %s (%d)\n",
           strerror(err), err);
    return false;
  }

  ssize_t result = fdio_ioctl(ktrace_fd, IOCTL_KTRACE_SET_NBL_COREDUMP_SERVICE,
                              NULL, 0, &server_end, sizeof(server_end));
  close(ktrace_fd);

  if (result < 0 || server_end == ZX_HANDLE_INVALID) {
    printf("nbl_coredump: Failed to register service via ktrace: %zd\n",
           result);
    return false;
  }

  g_service_channel = server_end;
  ++g_service_generation;
  g_service_state_event.signal(0, ZX_USER_SIGNAL_0);
  printf("nbl_coredump: crashlogger service registered\n");

  return true;
}

static bool HasCrashloggerService() {
  std::lock_guard<std::mutex> guard(g_service_channel_lock);
  return g_service_channel != ZX_HANDLE_INVALID;
}

static zx_status_t WatchMiscDirectory(int,
                                      int event,
                                      const char* filename,
                                      void*) {
  if (event == WATCH_EVENT_ADD_FILE && strcmp(filename, "misc") == 0) {
    return ZX_ERR_STOP;
  }
  return ZX_OK;
}

static zx_status_t WatchKtraceDevice(int,
                                     int event,
                                     const char* filename,
                                     void*) {
  if (event != WATCH_EVENT_ADD_FILE || strcmp(filename, "ktrace") != 0) {
    return ZX_OK;
  }

  if (HasCrashloggerService() || RegisterCrashloggerService()) {
    return ZX_ERR_STOP;
  }

  return ZX_OK;
}

static int WaitForKtraceDevice(void*) {
  int misc_fd = open("/dev/misc", O_RDONLY | O_DIRECTORY);
  if (misc_fd < 0) {
    int dev_fd = open("/dev", O_RDONLY | O_DIRECTORY);
    if (dev_fd < 0) {
      FXL_LOG(ERROR) << "nbl_coredump: cannot watch /dev for misc: "
                     << strerror(errno);
      g_ktrace_device_watcher_started.store(false);
      return ZX_ERR_BAD_PATH;
    }

    zx_status_t status = fdio_watch_directory(dev_fd, WatchMiscDirectory,
                                              ZX_TIME_INFINITE, nullptr);
    close(dev_fd);
    if (status != ZX_ERR_STOP) {
      FXL_LOG(ERROR) << "nbl_coredump: /dev watcher failed: " << status;
      g_ktrace_device_watcher_started.store(false);
      return status;
    }

    misc_fd = open("/dev/misc", O_RDONLY | O_DIRECTORY);
    if (misc_fd < 0) {
      FXL_LOG(ERROR) << "nbl_coredump: /dev/misc is unavailable after add "
                     << "event: " << strerror(errno);
      g_ktrace_device_watcher_started.store(false);
      return ZX_ERR_BAD_PATH;
    }
  }

  zx_status_t status = fdio_watch_directory(misc_fd, WatchKtraceDevice,
                                            ZX_TIME_INFINITE, nullptr);
  close(misc_fd);
  if (status != ZX_ERR_STOP) {
    FXL_LOG(ERROR) << "nbl_coredump: ktrace device watcher failed: " << status;
  }
  g_ktrace_device_watcher_started.store(false);
  return status == ZX_ERR_STOP ? ZX_OK : status;
}

static void StartKtraceDeviceWatcher() {
  bool expected = false;
  if (!g_ktrace_device_watcher_started.compare_exchange_strong(expected,
                                                               true)) {
    return;
  }

  int ret = thrd_create(&g_ktrace_device_watcher_thread, WaitForKtraceDevice,
                        nullptr);
  if (ret != thrd_success) {
    FXL_LOG(ERROR) << "nbl_coredump: failed to create ktrace device watcher: "
                   << ret;
    g_ktrace_device_watcher_started.store(false);
    return;
  }
  zx_handle_t thread_handle =
      thrd_get_zx_handle(g_ktrace_device_watcher_thread);
  if (thread_handle != ZX_HANDLE_INVALID) {
    zx_object_set_property(thread_handle, ZX_PROP_NAME, "nbl_coredump_dev",
                           sizeof("nbl_coredump_dev") - 1);
  }
  thrd_detach(g_ktrace_device_watcher_thread);
}

static bool BorrowCrashloggerService(zx_handle_t* service_handle,
                                     uint64_t* generation) {
  std::lock_guard<std::mutex> guard(g_service_channel_lock);
  if (g_service_channel == ZX_HANDLE_INVALID) {
    return false;
  }

  // The endpoint returned by IOCTL_KTRACE_SET_NBL_COREDUMP_SERVICE has no
  // ZX_RIGHT_DUPLICATE.  The monitor only waits on this borrowed handle; all
  // close and write operations are serialized by g_service_channel_lock.
  *service_handle = g_service_channel;
  *generation = g_service_generation;
  return true;
}

static bool InvalidateCrashloggerService(uint64_t generation) {
  std::lock_guard<std::mutex> guard(g_service_channel_lock);
  if (g_service_channel == ZX_HANDLE_INVALID ||
      g_service_generation != generation) {
    return false;
  }

  zx_handle_close(g_service_channel);
  g_service_channel = ZX_HANDLE_INVALID;
  ++g_service_generation;
  g_service_state_event.signal(0, ZX_USER_SIGNAL_0);
  return true;
}

static int MonitorCrashloggerService(void*) {
  for (;;) {
    g_service_state_event.signal(ZX_USER_SIGNAL_0, 0);

    zx_handle_t service_handle = ZX_HANDLE_INVALID;
    uint64_t generation = 0;
    if (!BorrowCrashloggerService(&service_handle, &generation)) {
      if (RegisterCrashloggerService()) {
        continue;
      }

      StartKtraceDeviceWatcher();
      zx_signals_t observed = 0;
      zx_status_t status = g_service_state_event.wait_one(
          ZX_USER_SIGNAL_0, zx::time::infinite(), &observed);
      if (status != ZX_OK) {
        FXL_LOG(ERROR) << "nbl_coredump: service state wait failed: " << status;
        return status;
      }
      continue;
    }

    zx_wait_item_t wait_items[] = {
        {service_handle, ZX_CHANNEL_PEER_CLOSED, 0},
        {g_service_state_event.get(), ZX_USER_SIGNAL_0, 0},
    };
    zx_status_t status = zx_object_wait_many(
        wait_items, sizeof(wait_items) / sizeof(wait_items[0]),
        ZX_TIME_INFINITE);
    if (status != ZX_OK) {
      FXL_LOG(ERROR) << "nbl_coredump: service monitor wait failed: " << status;
      return status;
    }
    if (wait_items[1].pending & ZX_USER_SIGNAL_0) {
      continue;
    }
    if (wait_items[0].pending & ZX_CHANNEL_PEER_CLOSED) {
      InvalidateCrashloggerService(generation);
    }
  }
}

static int WaitAndMapTraceBuffer(void*) {
  if (!g_root_resource.is_valid()) {
    FXL_LOG(ERROR) << "nbl_coredump: root_resource is invalid; cannot wait for "
                   << "trace buffer";
    return ZX_ERR_BAD_HANDLE;
  }

  uint64_t trace_args[2] = {};
  zx_status_t status = zx_ktrace_control(
      g_root_resource.get(), KTRACE_WAIT_NBL_TRACE_READY, 0, trace_args);
  if (status != ZX_OK) {
    printf("nbl_coredump: trace initialization failed: %d\n", status);
    return status;
  }

  nbl_trace_buf_info_t trace_buf_info = {};
  trace_buf_info.phys_addr = trace_args[0];
  trace_buf_info.size = trace_args[1];
  status = MapTraceBuf(trace_buf_info);
  if (status == ZX_OK) {
    printf("nbl_coredump: core dump trace buffer is ready\n");
  } else {
    printf("nbl_coredump: core dump trace buffer is unavailable: %d\n", status);
  }
  return status;
}

void send_crash_dump_signal() {
  const char* response = "nebula process crashed";
  zx_status_t status = ZX_ERR_BAD_STATE;
  {
    std::lock_guard<std::mutex> guard(g_service_channel_lock);
    if (g_service_channel == ZX_HANDLE_INVALID) {
      FXL_LOG(ERROR) << "nbl_coredump: crashlogger service is unavailable";
      return;
    }
    status = zx_channel_write(g_service_channel, 0, response, strlen(response),
                              NULL, 0);
  }

  if (status == ZX_OK) {
    printf("nbl_coredump: Message send successfully\n");
    return;
  }

  printf("nbl_coredump: Failed to send message: %d (%s)\n", status,
         zx_status_get_string(status));
  if (status == ZX_ERR_PEER_CLOSED) {
    // Let the monitor own invalidation.  Closing the shared handle here could
    // cancel its wait and turn a peer close into a terminal monitor failure.
    g_service_state_event.signal(0, ZX_USER_SIGNAL_0);
  }
}

static bool StartCrashloggerService() {
  zx_status_t status = zx::event::create(0, &g_service_state_event);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "nbl_coredump: failed to create service state event: "
                   << status;
    return false;
  }

  const bool service_registered = RegisterCrashloggerService();
  if (!service_registered) {
    FXL_LOG(ERROR) << "nbl_coredump: initial service registration failed";
    StartKtraceDeviceWatcher();
  }
  int ret = thrd_create(&g_crashlogger_service_thread,
                        MonitorCrashloggerService, nullptr);
  if (ret != thrd_success) {
    FXL_LOG(ERROR) << "nbl_coredump: failed to create service monitor thread: "
                   << ret;
  } else {
    zx_handle_t thread_handle =
        thrd_get_zx_handle(g_crashlogger_service_thread);
    if (thread_handle != ZX_HANDLE_INVALID) {
      zx_object_set_property(thread_handle, ZX_PROP_NAME, "nbl_coredump_svc",
                             sizeof("nbl_coredump_svc") - 1);
    }
    thrd_detach(g_crashlogger_service_thread);
  }

  ret = thrd_create(&g_trace_buffer_thread, WaitAndMapTraceBuffer, nullptr);
  if (ret != thrd_success) {
    FXL_LOG(ERROR) << "nbl_coredump: failed to create trace wait thread: "
                   << ret;
  } else {
    zx_handle_t thread_handle = thrd_get_zx_handle(g_trace_buffer_thread);
    if (thread_handle != ZX_HANDLE_INVALID) {
      zx_object_set_property(thread_handle, ZX_PROP_NAME, "nbl_coredump_trace",
                             sizeof("nbl_coredump_trace") - 1);
    }
    thrd_detach(g_trace_buffer_thread);
  }
  return service_registered;
}

void dump_memory(zx_handle_t proc, uintptr_t start, size_t len) {
  // Make sure we're not allocating an excessive amount of stack.
  ZX_DEBUG_ASSERT(len <= kMemoryDumpSize);

  uint8_t buf[len];
  auto res = zx_process_read_memory(proc, start, buf, len, &len);
  if (res < 0) {
    printf("failed reading %p memory; error : %d\n", (void*)start, res);
  } else if (len != 0) {
    printf("stack len is %zu\n", len);
    hexdump_ex(buf, kMemoryDumpLen, start);
  }
}

void resume_thread(zx_handle_t thread, bool handled) {
  uint32_t options = ZX_RESUME_EXCEPTION;
  if (!handled)
    options |= ZX_RESUME_TRY_NEXT;
  auto status = zx_task_resume(thread, options);
  if (status != ZX_OK) {
    print_zx_error("unable to \"resume\" thread", status);
  }
}

void resume_thread_from_exception(zx_handle_t thread,
                                  uint32_t excp_type,
                                  const zx_thread_state_general_regs_t* gregs) {
  if (is_resumable_swbreak(excp_type) && gregs != nullptr &&
      have_swbreak_magic(gregs)) {
    zx_thread_state_general_regs_t regs = *gregs;
    // Skip past the brk instruction.
    regs.pc += 4;
    if (!write_general_regs(thread, &regs, sizeof(regs)))
      goto Fail;

    resume_thread(thread, true);
    return;
  }

  // For now, we turn policy exceptions into non-fatal warnings, by
  // resuming the thread when these exceptions occur.
  if (excp_type == ZX_EXCP_POLICY_ERROR) {
    resume_thread(thread, true);
    return;
  }

Fail:
  // Tell the o/s to "resume" the thread by killing the process, the
  // exception has not been handled.
  resume_thread(thread, false);
}

namespace {

class ProcessEnumerator final : public TaskEnumerator {
 public:
  zx_handle_t get_process() { return process_; }
  ProcessEnumerator(zx_koid_t pid, zx_rights_t rights)
      : pid_(pid), rights_(rights) {}

 private:
  zx_status_t OnProcess(int depth,
                        zx_handle_t process,
                        zx_koid_t koid,
                        zx_koid_t parent_koid) override {
    if (koid == pid_) {
      ZX_ASSERT(process_ == ZX_HANDLE_INVALID);

      zx_status_t status = zx_handle_duplicate(process, rights_, &process_);
      if (status != ZX_OK)
        return status;
    }
    return ZX_OK;
  }

  bool has_on_process() const final { return true; }
  zx_handle_t process_ = ZX_HANDLE_INVALID;
  zx_koid_t pid_;
  zx_rights_t rights_;
};

static zx_status_t find_process_by_id(zx_handle_t job,
                                      zx_koid_t pid,
                                      zx_rights_t rights,
                                      zx_handle_t* process_out) {
  fbl::AllocChecker ac;
  auto enumerator =
      fbl::make_unique_checked<ProcessEnumerator>(&ac, pid, rights);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  zx_status_t status = enumerator->WalkJobTree(job);
  if (status != ZX_OK) {
    return ZX_ERR_NOT_FOUND;
  }

  *process_out = enumerator->get_process();
  return ZX_OK;
}

static zx_obj_type_t get_type(zx_handle_t handle) {
  zx_info_handle_basic_t info;
  zx_status_t status = zx_object_get_info(subject, ZX_INFO_HANDLE_BASIC, &info,
                                          sizeof(info), nullptr, nullptr);
  return status == ZX_OK ? info.type : ZX_OBJ_TYPE_NONE;
}

static zx_status_t subject_get_child(zx_koid_t pid,
                                     zx_rights_t rights,
                                     zx_handle_t* out) {
  zx_obj_type_t subject_type = get_type(subject);
  zx_koid_t subject_koid = get_koid(subject);

  switch (subject_type) {
    case ZX_OBJ_TYPE_PROCESS:
      if (pid != subject_koid)
        return ZX_ERR_NOT_FOUND;
      *out = subject;
      return ZX_OK;
    case ZX_OBJ_TYPE_JOB:
      return find_process_by_id(subject, pid, rights, out);
  }

  return ZX_ERR_WRONG_TYPE;
}

}  // anonymous namespace

class SharedMemoryWriter : public crashpad::FileWriterInterface {
 public:
  SharedMemoryWriter(uint8_t* buffer, size_t buffer_size)
      : buffer_(buffer), buffer_size_(buffer_size), offset_(0) {}

  ~SharedMemoryWriter() override = default;

  bool Write(const void* data, size_t size) override {
    if (offset_ + size > buffer_size_) {
      fprintf(
          stderr,
          "nbl_coredump: Buffer overflow: offset=%zu, size=%zu, capacity=%zu\n",
          offset_, size, buffer_size_);
      return false;
    }

    memcpy(buffer_ + offset_, data, size);
    offset_ += size;
    return true;
  }

  bool WriteIoVec(std::vector<WritableIoVec>* iovecs) override {
    for (const auto& iovec : *iovecs) {
      if (!Write(iovec.iov_base, iovec.iov_len)) {
        return false;
      }
    }
    return true;
  }

  FileOffset Seek(FileOffset offset, int whence) override {
    size_t new_offset = offset_;

    switch (whence) {
      case SEEK_SET:
        if (offset < 0 || static_cast<size_t>(offset) > buffer_size_) {
          return -1;
        }
        new_offset = offset;
        break;
      case SEEK_CUR:
        if (offset_ + offset < 0 ||
            static_cast<size_t>(offset_ + offset) > buffer_size_) {
          return -1;
        }
        new_offset = offset_ + offset;
        break;
      case SEEK_END:
        if (offset > 0 || static_cast<size_t>(-offset) > buffer_size_) {
          return -1;
        }
        new_offset = buffer_size_ + offset;
        break;
      default:
        return -1;
    }

    offset_ = new_offset;
    return static_cast<FileOffset>(offset_);
  }

  size_t offset() const { return offset_; }

 private:
  uint8_t* buffer_;
  size_t buffer_size_;
  size_t offset_;
};

class StackMemorySnapshotImpl : public MemorySnapshot {
 public:
  StackMemorySnapshotImpl(uint64_t address, std::vector<uint8_t> data)
      : address_(address), data_(std::move(data)) {}

  uint64_t Address() const override { return address_; }
  size_t Size() const override { return data_.size(); }

  bool Read(Delegate* delegate) const override {
    return delegate->MemorySnapshotDelegateRead(
        const_cast<void*>(reinterpret_cast<const void*>(data_.data())),
        data_.size());
  }

  const MemorySnapshot* MergeWithOtherSnapshot(
      const MemorySnapshot* other) const override {
    return nullptr;
  }

 private:
  uint64_t address_;
  std::vector<uint8_t> data_;
};

class ManagedMemorySnapshot {
 public:
  static std::unique_ptr<ManagedMemorySnapshot> Create(uint64_t address,
                                                       size_t size,
                                                       zx_handle_t process) {
    std::vector<uint8_t> data(size);
    size_t actual = 0;

    zx_status_t status =
        zx_process_read_memory(process, address, data.data(), size, &actual);

    if (status != ZX_OK || actual != size) {
      memset(data.data(), 0, size);
    }

    return std::unique_ptr<ManagedMemorySnapshot>(
        new ManagedMemorySnapshot(address, std::move(data)));
  }

  const MemorySnapshot* snapshot() const { return snapshot_.get(); }

 private:
  ManagedMemorySnapshot(uint64_t address, std::vector<uint8_t> data)
      : snapshot_(std::make_unique<StackMemorySnapshotImpl>(address,
                                                            std::move(data))) {}

  std::unique_ptr<StackMemorySnapshotImpl> snapshot_;
};

static std::unique_ptr<MinidumpContextWriter> CreateARM64ContextWriter(
    zx_handle_t thread_handle) {
  zx_thread_state_general_regs_t zircon_regs;
  zx_status_t status = inspector_read_general_regs(thread_handle, &zircon_regs);
  if (status != ZX_OK) {
    fprintf(stderr, "nbl_coredump: Failed to read thread registers: %d (%s)\n",
            status, zx_status_get_string(status));
    return nullptr;
  }

  struct ContextWrapper {
    crashpad::CPUContext cpu_context;
    crashpad::CPUContextARM64 arm64_context;
  };

  ContextWrapper wrapper;
  memset(&wrapper, 0, sizeof(wrapper));

  wrapper.cpu_context.architecture = crashpad::kCPUArchitectureARM64;
  wrapper.cpu_context.arm64 = &wrapper.arm64_context;

  for (int i = 0; i < 30; ++i) {
    wrapper.cpu_context.arm64->regs[i] = zircon_regs.r[i];
  }

  wrapper.cpu_context.arm64->regs[29] = zircon_regs.r[29];  // x29 (fp)
  wrapper.cpu_context.arm64->regs[30] = zircon_regs.lr;     // x30 (lr)

  wrapper.cpu_context.arm64->sp = zircon_regs.sp;
  wrapper.cpu_context.arm64->pc = zircon_regs.pc;
  wrapper.cpu_context.arm64->spsr = zircon_regs.cpsr;

  std::unique_ptr<MinidumpContextWriter> context_writer =
      MinidumpContextWriter::CreateFromSnapshot(&wrapper.cpu_context);

  if (!context_writer && verbosity_level >= 1) {
    fprintf(stderr,
            "nbl_coredump: Failed to create context writer for ARM64\n");
  }

  return context_writer;
}

static bool AddSystemInfoStream(MinidumpFileWriter& minidump_file) {
  std::unique_ptr<MinidumpSystemInfoWriter> system_info_writer(
      new MinidumpSystemInfoWriter());

  system_info_writer->SetCPUArchitecture(kMinidumpCPUArchitectureARM64);

  // In ARM64, the ProcessorLevel and ProcessorRevision fields are used
  // 0x41 indicates ARM, 0xD03 indicates Cortex-A53, and 0x3 is the revision
  // version
  system_info_writer->SetCPULevelAndRevision(0x41, 0x3);

  system_info_writer->SetCPUCount(8);

  // Set the OS platform identifier
  // Note: kMinidumpOSFuchsia might not be defined; we need to check or use a
  // default value
  // If it's not defined, use kMinidumpOSUnknown or kMinidumpOSLinux as a
  // fallback
  system_info_writer->SetOS(kMinidumpOSFuchsia);

  system_info_writer->SetOSType(kMinidumpOSTypeWorkstation);

  system_info_writer->SetOSVersion(1, 0, 0);

  system_info_writer->SetCSDVersion("Fuchsia");

  system_info_writer->SetSuiteMask(0);

  system_info_writer->SetCPUOtherFeatures(0, 0);

  return minidump_file.AddStream(std::move(system_info_writer));
}

static bool AddMiscInfoStream(MinidumpFileWriter& minidump_file,
                              zx_handle_t process_handle) {
  const zx_koid_t process_koid = get_koid(process_handle);
  if (process_koid == ZX_KOID_INVALID) {
    fprintf(stderr, "nbl_coredump: Failed to get process KOID\n");
    return false;
  }
  if (process_koid > UINT32_MAX) {
    fprintf(stderr,
            "nbl_coredump: Process KOID %zu cannot be represented in the "
            "minidump process ID field\n",
            process_koid);
    return false;
  }

  std::unique_ptr<MinidumpMiscInfoWriter> misc_info_writer(
      new MinidumpMiscInfoWriter());
  misc_info_writer->SetProcessID(static_cast<uint32_t>(process_koid));
  return minidump_file.AddStream(std::move(misc_info_writer));
}

static bool AddExceptionInfoStream(MinidumpFileWriter& minidump_file,
                                   zx_handle_t thread_handle,
                                   zx_koid_t thread_koid,
                                   const zx_exception_report_t& report) {
  std::unique_ptr<MinidumpExceptionWriter> exception_writer(
      new MinidumpExceptionWriter());

  exception_writer->SetThreadID(static_cast<uint32_t>(thread_koid));
  exception_writer->SetExceptionCode(report.header.type);
  exception_writer->SetExceptionFlags(report.context.arch.u.arm_64.esr);

  zx_thread_state_general_regs_t regs;
  if (inspector_read_general_regs(thread_handle, &regs) == ZX_OK) {
    if (report.header.type == ZX_EXCP_UNDEFINED_INSTRUCTION ||
        report.header.type == ZX_EXCP_SW_BREAKPOINT ||
        report.header.type == ZX_EXCP_HW_BREAKPOINT) {
      exception_writer->SetExceptionAddress(regs.pc);
    } else {
      exception_writer->SetExceptionAddress(report.context.arch.u.arm_64.far);
    }

    std::unique_ptr<MinidumpContextWriter> context_writer =
        CreateARM64ContextWriter(thread_handle);
    if (context_writer) {
      exception_writer->SetContext(std::move(context_writer));
    }
  } else {
    exception_writer->SetExceptionAddress(report.context.arch.u.arm_64.far);
  }

  std::vector<uint64_t> exception_information = {
      report.header.type, report.context.arch.u.arm_64.esr,
      report.context.arch.u.arm_64.far};
  exception_writer->SetExceptionInformation(exception_information);

  return minidump_file.AddStream(std::move(exception_writer));
}

struct ThreadInfo {
  zx_koid_t koid = ZX_KOID_INVALID;
  zx_handle_t handle = ZX_HANDLE_INVALID;
  std::string name;
  uint32_t state = ZX_THREAD_STATE_RUNNING;
  zx_thread_state_general_regs_t regs = {};
  bool regs_valid = false;
  bool is_crashed_thread = false;
  bool owns_handle = false;
  bool suspended_by_us = false;
};

constexpr zx_duration_t kThreadSnapshotTimeout = ZX_SEC(2);
constexpr size_t kMinidumpMetadataReserve = 512 * 1024;
constexpr size_t kStackSnapshotBudget =
    NBL_CORE_DUMP_MAX_SIZE - kMinidumpMetadataReserve;
constexpr size_t kCrashedThreadStackTarget = 512 * 1024;
constexpr size_t kFallbackStackCaptureSize = 64 * 1024;
constexpr size_t kStackReadChunkSize = 16 * 1024;

static_assert(NBL_CORE_DUMP_MAX_SIZE > kMinidumpMetadataReserve,
              "core dump buffer is too small for stack snapshots");

class ScopedThreadSnapshot {
 public:
  ~ScopedThreadSnapshot() {
    for (auto& thread : threads_) {
      if (thread.suspended_by_us && thread.handle != ZX_HANDLE_INVALID) {
        zx_status_t status = zx_task_resume(thread.handle, 0);
        if (status != ZX_OK && status != ZX_ERR_BAD_STATE &&
            verbosity_level >= 1) {
          fprintf(stderr,
                  "nbl_coredump: Failed to resume thread %zu: %d (%s)\n",
                  thread.koid, status, zx_status_get_string(status));
        }
      }
      if (thread.owns_handle && thread.handle != ZX_HANDLE_INVALID) {
        zx_handle_close(thread.handle);
      }
    }
  }

  std::vector<ThreadInfo>& threads() { return threads_; }
  const std::vector<ThreadInfo>& threads() const { return threads_; }

 private:
  std::vector<ThreadInfo> threads_;
};

static ThreadInfo* FindThread(std::vector<ThreadInfo>* threads,
                              zx_koid_t koid) {
  for (auto& thread : *threads) {
    if (thread.koid == koid) {
      return &thread;
    }
  }
  return nullptr;
}

static zx_status_t GetProcessThreadKoids(zx_handle_t process_handle,
                                         std::vector<zx_koid_t>* thread_koids) {
  size_t available = 0;
  zx_status_t status = zx_object_get_info(
      process_handle, ZX_INFO_PROCESS_THREADS, nullptr, 0, nullptr, &available);
  if (status != ZX_OK) {
    return status;
  }

  if (available == 0) {
    thread_koids->clear();
    return ZX_OK;
  }

  for (size_t attempt = 0; attempt < 4; ++attempt) {
    thread_koids->resize(available);
    size_t actual = 0;
    size_t current_available = 0;
    status = zx_object_get_info(
        process_handle, ZX_INFO_PROCESS_THREADS, thread_koids->data(),
        thread_koids->size() * sizeof((*thread_koids)[0]), &actual,
        &current_available);
    if (status != ZX_OK) {
      thread_koids->clear();
      return status;
    }

    if (actual >= current_available) {
      thread_koids->resize(actual);
      return ZX_OK;
    }

    available = current_available;
    if (attempt == 3) {
      thread_koids->resize(actual);
      fprintf(stderr,
              "nbl_coredump: Thread list kept changing; using %zu of %zu "
              "threads\n",
              actual, current_available);
      return ZX_OK;
    }
  }

  return ZX_ERR_INTERNAL;
}

static bool ReadThreadInfo(zx_handle_t thread_handle,
                           zx_info_thread_t* thread_info) {
  zx_status_t status =
      zx_object_get_info(thread_handle, ZX_INFO_THREAD, thread_info,
                         sizeof(*thread_info), nullptr, nullptr);
  if (status != ZX_OK && verbosity_level >= 2) {
    fprintf(stderr, "nbl_coredump: Failed to read thread state: %d (%s)\n",
            status, zx_status_get_string(status));
  }
  return status == ZX_OK;
}

static bool CaptureOneThread(
    zx_handle_t process_handle,
    zx_handle_t crashed_thread_handle,
    zx_koid_t crashed_thread_koid,
    const zx_thread_state_general_regs_t* crashed_thread_regs,
    zx_koid_t thread_koid,
    zx_time_t deadline,
    std::vector<ThreadInfo>* threads) {
  ThreadInfo thread;
  thread.koid = thread_koid;
  thread.is_crashed_thread = thread_koid == crashed_thread_koid;

  if (thread.is_crashed_thread) {
    thread.handle = crashed_thread_handle;
    thread.regs_valid = crashed_thread_regs != nullptr;
    if (thread.regs_valid) {
      thread.regs = *crashed_thread_regs;
    }
  } else {
    zx_status_t status = zx_object_get_child(
        process_handle, thread_koid, ZX_RIGHT_SAME_RIGHTS, &thread.handle);
    if (status != ZX_OK) {
      if (verbosity_level >= 2) {
        fprintf(stderr, "nbl_coredump: Failed to open thread %zu: %d (%s)\n",
                thread_koid, status, zx_status_get_string(status));
      }
      return false;
    }
    thread.owns_handle = true;
  }

  zx_info_thread_t zircon_thread_info = {};
  if (ReadThreadInfo(thread.handle, &zircon_thread_info)) {
    thread.state = zircon_thread_info.state;
  }

  if (thread.state == ZX_THREAD_STATE_DEAD ||
      thread.state == ZX_THREAD_STATE_DYING) {
    if (thread.owns_handle) {
      zx_handle_close(thread.handle);
    }
    return false;
  }

  const bool already_stopped = thread.is_crashed_thread ||
                               thread.state == ZX_THREAD_STATE_SUSPENDED ||
                               zircon_thread_info.wait_exception_port_type !=
                                   ZX_EXCEPTION_PORT_TYPE_NONE;
  if (!already_stopped) {
    zx_status_t status = zx_task_suspend(thread.handle);
    if (status != ZX_OK) {
      if (verbosity_level >= 1) {
        fprintf(stderr, "nbl_coredump: Failed to suspend thread %zu: %d (%s)\n",
                thread.koid, status, zx_status_get_string(status));
      }
      zx_handle_close(thread.handle);
      return false;
    }
    thread.suspended_by_us = true;

    zx_signals_t observed = 0;
    status = zx_object_wait_one(thread.handle,
                                ZX_THREAD_SUSPENDED | ZX_THREAD_TERMINATED,
                                deadline, &observed);
    if (status != ZX_OK || (observed & ZX_THREAD_TERMINATED)) {
      if (verbosity_level >= 1) {
        fprintf(stderr,
                "nbl_coredump: Thread %zu did not suspend: %d (%s), "
                "signals=0x%x\n",
                thread.koid, status, zx_status_get_string(status), observed);
      }
      zx_task_resume(thread.handle, 0);
      zx_handle_close(thread.handle);
      return false;
    }

    if (ReadThreadInfo(thread.handle, &zircon_thread_info)) {
      thread.state = zircon_thread_info.state;
    }
  }

  if (!thread.regs_valid) {
    zx_status_t status =
        inspector_read_general_regs(thread.handle, &thread.regs);
    thread.regs_valid = status == ZX_OK;
    if (!thread.regs_valid && verbosity_level >= 1) {
      fprintf(stderr,
              "nbl_coredump: Failed to read registers for thread %zu: %d "
              "(%s)\n",
              thread.koid, status, zx_status_get_string(status));
    }
  }

  char thread_name[ZX_MAX_NAME_LEN] = {};
  zx_status_t name_status = zx_object_get_property(
      thread.handle, ZX_PROP_NAME, thread_name, sizeof(thread_name));
  if (name_status == ZX_OK) {
    thread_name[sizeof(thread_name) - 1] = '\0';
    thread.name = thread_name;
  } else {
    thread.name = thread.is_crashed_thread ? "crashed_thread" : "unknown";
  }

  threads->push_back(std::move(thread));
  return true;
}

static void CaptureAllThreads(
    zx_handle_t process_handle,
    zx_handle_t crashed_thread_handle,
    zx_koid_t crashed_thread_koid,
    const zx_thread_state_general_regs_t* crashed_thread_regs,
    ScopedThreadSnapshot* snapshot) {
  const zx_time_t deadline = zx_deadline_after(kThreadSnapshotTimeout);
  std::vector<zx_koid_t> observed_koids;

  while (true) {
    std::vector<zx_koid_t> thread_koids;
    zx_status_t status = GetProcessThreadKoids(process_handle, &thread_koids);
    if (status != ZX_OK) {
      fprintf(stderr,
              "nbl_coredump: Failed to enumerate process threads: %d (%s)\n",
              status, zx_status_get_string(status));
      break;
    }

    bool found_new_thread = false;
    for (zx_koid_t thread_koid : thread_koids) {
      if (std::find(observed_koids.begin(), observed_koids.end(),
                    thread_koid) != observed_koids.end()) {
        continue;
      }

      found_new_thread = true;
      observed_koids.push_back(thread_koid);
      CaptureOneThread(process_handle, crashed_thread_handle,
                       crashed_thread_koid, crashed_thread_regs, thread_koid,
                       deadline, &snapshot->threads());
    }

    if (!found_new_thread) {
      break;
    }
    if (zx_clock_get(ZX_CLOCK_MONOTONIC) >= deadline) {
      fprintf(stderr,
              "nbl_coredump: Timed out while stabilizing process threads; "
              "continuing with %zu captured threads\n",
              snapshot->threads().size());
      break;
    }
  }

  if (!FindThread(&snapshot->threads(), crashed_thread_koid) &&
      crashed_thread_handle != ZX_HANDLE_INVALID) {
    CaptureOneThread(process_handle, crashed_thread_handle, crashed_thread_koid,
                     crashed_thread_regs, crashed_thread_koid, deadline,
                     &snapshot->threads());
  }

  std::stable_sort(snapshot->threads().begin(), snapshot->threads().end(),
                   [](const ThreadInfo& lhs, const ThreadInfo& rhs) {
                     return lhs.is_crashed_thread && !rhs.is_crashed_thread;
                   });
}

static zx_status_t GetProcessMaps(zx_handle_t process_handle,
                                  std::vector<zx_info_maps_t>* maps) {
  size_t available = 0;
  zx_status_t status = zx_object_get_info(process_handle, ZX_INFO_PROCESS_MAPS,
                                          nullptr, 0, nullptr, &available);
  if (status != ZX_OK) {
    return status;
  }

  for (size_t attempt = 0; attempt < 4; ++attempt) {
    maps->resize(available);
    size_t actual = 0;
    size_t current_available = 0;
    status = zx_object_get_info(process_handle, ZX_INFO_PROCESS_MAPS,
                                maps->data(), maps->size() * sizeof((*maps)[0]),
                                &actual, &current_available);
    if (status != ZX_OK) {
      maps->clear();
      return status;
    }
    if (actual >= current_available) {
      maps->resize(actual);
      return ZX_OK;
    }
    available = current_available;
  }

  maps->clear();
  return ZX_ERR_BUFFER_TOO_SMALL;
}

static bool FindReadableMapping(const std::vector<zx_info_maps_t>& maps,
                                uint64_t address,
                                size_t* bytes_to_mapping_end) {
  for (const auto& map : maps) {
    if (map.type != ZX_INFO_MAPS_TYPE_MAPPING || address < map.base ||
        address - map.base >= map.size ||
        !(map.u.mapping.mmu_flags & ZX_VM_FLAG_PERM_READ)) {
      continue;
    }

    *bytes_to_mapping_end = map.size - (address - map.base);
    return true;
  }
  return false;
}

static std::unique_ptr<SnapshotMinidumpMemoryWriter> CaptureThreadStackMemory(
    zx_handle_t process_handle,
    const ThreadInfo& thread_info,
    const std::vector<zx_info_maps_t>& maps,
    size_t max_capture_size,
    std::vector<std::unique_ptr<StackMemorySnapshotImpl>>* snapshot_storage,
    size_t* captured_size) {
  *captured_size = 0;
  if (verbosity_level >= 3) {
    printf("nbl_coredump: Starting stack capture for thread %zu\n",
           thread_info.koid);
  }

  if (!thread_info.regs_valid || thread_info.regs.sp == 0 ||
      max_capture_size == 0) {
    if (verbosity_level >= 2) {
      printf(
          "nbl_coredump: No valid registers for thread %zu, skipping stack "
          "capture\n",
          thread_info.koid);
    }
    return nullptr;
  }
  const uint64_t stack_pointer = thread_info.regs.sp;

  if (verbosity_level >= 3) {
    printf("nbl_coredump: Thread %zu - SP=0x%016" PRIx64 "\n", thread_info.koid,
           stack_pointer);
  }

  size_t bytes_to_mapping_end = 0;
  size_t target_size = max_capture_size;
  const bool mapping_found =
      FindReadableMapping(maps, stack_pointer, &bytes_to_mapping_end);
  if (mapping_found) {
    target_size = std::min(target_size, bytes_to_mapping_end);
  } else {
    target_size = std::min(target_size, kFallbackStackCaptureSize);
    if (verbosity_level >= 1) {
      fprintf(stderr,
              "nbl_coredump: No readable mapping contains SP for thread %zu; "
              "trying %zu bytes\n",
              thread_info.koid, target_size);
    }
  }

  std::vector<uint8_t> stack_data;
  stack_data.reserve(target_size);
  while (stack_data.size() < target_size) {
    const size_t old_size = stack_data.size();
    if (old_size > UINT64_MAX - stack_pointer) {
      break;
    }
    const size_t chunk_size =
        std::min(kStackReadChunkSize, target_size - old_size);
    stack_data.resize(old_size + chunk_size);

    size_t actual_read = 0;
    zx_status_t status = zx_process_read_memory(
        process_handle, stack_pointer + old_size, stack_data.data() + old_size,
        chunk_size, &actual_read);
    if (actual_read < chunk_size) {
      stack_data.resize(old_size + actual_read);
    }
    if (status != ZX_OK || actual_read < chunk_size) {
      if (verbosity_level >= 1) {
        fprintf(stderr,
                "nbl_coredump: Stack read stopped for thread %zu after %zu "
                "bytes: %d (%s)\n",
                thread_info.koid, stack_data.size(), status,
                zx_status_get_string(status));
      }
      break;
    }
  }

  if (stack_data.empty()) {
    return nullptr;
  }

  if (verbosity_level >= 2) {
    const size_t available_stack_size =
        mapping_found ? bytes_to_mapping_end : target_size;
    printf(
        "nbl_coredump: Captured %zu of %zu stack bytes for thread %zu at "
        "0x%016" PRIx64 "%s\n",
        stack_data.size(), available_stack_size, thread_info.koid,
        stack_pointer,
        stack_data.size() < available_stack_size ||
                (mapping_found && target_size < bytes_to_mapping_end)
            ? " (truncated)"
            : "");
  }

  auto memory_snapshot = std::make_unique<StackMemorySnapshotImpl>(
      stack_pointer, std::move(stack_data));

  auto memory_writer =
      std::make_unique<SnapshotMinidumpMemoryWriter>(memory_snapshot.get());

  *captured_size = memory_snapshot->Size();
  snapshot_storage->push_back(std::move(memory_snapshot));

  return memory_writer;
}

static std::unique_ptr<MinidumpContextWriter> CreateARM64ContextWriterFromRegs(
    const zx_thread_state_general_regs_t* zircon_regs) {
  if (!zircon_regs) {
    return nullptr;
  }

  struct ContextWrapper {
    crashpad::CPUContext cpu_context;
    crashpad::CPUContextARM64 arm64_context;
  };

  ContextWrapper wrapper;
  memset(&wrapper, 0, sizeof(wrapper));

  wrapper.cpu_context.architecture = crashpad::kCPUArchitectureARM64;
  wrapper.cpu_context.arm64 = &wrapper.arm64_context;

  for (int i = 0; i < 30; ++i) {
    wrapper.cpu_context.arm64->regs[i] = zircon_regs->r[i];
  }

  wrapper.cpu_context.arm64->regs[29] = zircon_regs->r[29];  // x29 (fp)
  wrapper.cpu_context.arm64->regs[30] = zircon_regs->lr;     // x30 (lr)

  wrapper.cpu_context.arm64->sp = zircon_regs->sp;
  wrapper.cpu_context.arm64->pc = zircon_regs->pc;
  wrapper.cpu_context.arm64->spsr = zircon_regs->cpsr;

  return MinidumpContextWriter::CreateFromSnapshot(&wrapper.cpu_context);
}

static std::unique_ptr<MinidumpContextWriter> CreateThreadContext(
    const ThreadInfo& thread_info,
    const zx_thread_state_general_regs_t* crashed_thread_regs = nullptr) {
  std::unique_ptr<MinidumpContextWriter> context_writer;
  if (thread_info.is_crashed_thread && crashed_thread_regs) {
    context_writer = CreateARM64ContextWriterFromRegs(crashed_thread_regs);
  } else if (thread_info.regs_valid) {
    context_writer = CreateARM64ContextWriterFromRegs(&thread_info.regs);
  }
  if (context_writer) {
    return context_writer;
  }

  auto empty_context_writer = std::make_unique<MinidumpContextARM64Writer>();
  memset(empty_context_writer->context(), 0, sizeof(MinidumpContextARM64));
  return std::unique_ptr<MinidumpContextWriter>(empty_context_writer.release());
}

static bool AddDetailedThreadListStream(
    MinidumpFileWriter& minidump_file,
    zx_handle_t process_handle,
    zx_handle_t crashed_thread_handle,
    zx_koid_t crashed_thread_koid,
    const zx_thread_state_general_regs_t* crashed_thread_regs,
    MinidumpMemoryListWriter* memory_list_writer,
    std::vector<std::unique_ptr<StackMemorySnapshotImpl>>* snapshot_storage) {
  std::unique_ptr<MinidumpThreadListWriter> thread_list_writer(
      new MinidumpThreadListWriter());
  thread_list_writer->SetMemoryListWriter(memory_list_writer);

  ScopedThreadSnapshot thread_snapshot;
  CaptureAllThreads(process_handle, crashed_thread_handle, crashed_thread_koid,
                    crashed_thread_regs, &thread_snapshot);
  const auto& threads = thread_snapshot.threads();

  if (threads.empty()) {
    fprintf(stderr, "nbl_coredump: No threads available for minidump\n");
    return false;
  }

  if (verbosity_level >= 2) {
    printf("nbl_coredump: Processing %zu threads for minidump\n",
           threads.size());
  }

  std::vector<zx_info_maps_t> maps;
  zx_status_t maps_status = GetProcessMaps(process_handle, &maps);
  if (maps_status != ZX_OK) {
    fprintf(stderr,
            "nbl_coredump: Failed to read process maps: %d (%s); using "
            "bounded stack reads\n",
            maps_status, zx_status_get_string(maps_status));
  }

  size_t remaining_stack_budget = kStackSnapshotBudget;
  for (size_t thread_index = 0; thread_index < threads.size(); ++thread_index) {
    const auto& thread_info = threads[thread_index];
    if (verbosity_level >= 3) {
      printf("nbl_coredump: Adding thread %zu (%s) to minidump\n",
             thread_info.koid, thread_info.name.c_str());
    }

    std::unique_ptr<MinidumpThreadWriter> thread_writer(
        new MinidumpThreadWriter());

    thread_writer->SetThreadID(static_cast<uint32_t>(thread_info.koid));

    std::unique_ptr<MinidumpContextWriter> context_writer =
        CreateThreadContext(thread_info, crashed_thread_regs);

    if (context_writer) {
      thread_writer->SetContext(std::move(context_writer));
    }

    if (thread_info.regs_valid && remaining_stack_budget > 0) {
      const size_t threads_left = threads.size() - thread_index;
      size_t thread_stack_budget = remaining_stack_budget / threads_left;
      if (thread_info.is_crashed_thread) {
        thread_stack_budget =
            std::min(remaining_stack_budget,
                     std::max(thread_stack_budget, kCrashedThreadStackTarget));
      }

      size_t captured_size = 0;
      auto memory_writer = CaptureThreadStackMemory(
          process_handle, thread_info, maps, thread_stack_budget,
          snapshot_storage, &captured_size);

      if (memory_writer) {
        thread_writer->SetStack(std::move(memory_writer));
        remaining_stack_budget -= captured_size;
      }
    }

    thread_writer->SetTEB(0);

    thread_list_writer->AddThread(std::move(thread_writer));
  }

  if (verbosity_level >= 2) {
    printf(
        "nbl_coredump: Added %zu threads to minidump, captured %zu stack "
        "bytes\n",
        threads.size(), kStackSnapshotBudget - remaining_stack_budget);
  }

  if (!minidump_file.AddStream(std::move(thread_list_writer))) {
    fprintf(stderr,
            "nbl_coredump: Failed to add thread list stream to minidump\n");
    return false;
  }

  return true;
}

static bool AddModuleListStream(MinidumpFileWriter& minidump_file,
                                inspector_dsoinfo_t* dso_list) {
  std::unique_ptr<MinidumpModuleListWriter> module_list_writer(
      new MinidumpModuleListWriter());

  if (!dso_list) {
    if (verbosity_level >= 2) {
      fprintf(stderr,
              "nbl_coredump: Warning: DSO list is null, creating empty module "
              "list\n");
    }
    return minidump_file.AddStream(std::move(module_list_writer));
  }

  inspector_dsoinfo_t* main_module = nullptr;
  for (inspector_dsoinfo_t* dso = dso_list; dso != nullptr; dso = dso->next) {
    if (strcmp(dso->name, "app") == 0 || strncmp(dso->name, "app:", 4) == 0) {
      main_module = dso;
      break;
    }
  }

  std::vector<inspector_dsoinfo_t*> ordered_modules;
  if (main_module) {
    ordered_modules.push_back(main_module);
  }
  for (inspector_dsoinfo_t* dso = dso_list; dso != nullptr; dso = dso->next) {
    if (dso != main_module) {
      ordered_modules.push_back(dso);
    }
  }

  int module_count = 0;
  for (inspector_dsoinfo_t* dso : ordered_modules) {
    std::unique_ptr<MinidumpModuleWriter> module_writer(
        new MinidumpModuleWriter());

    const char* module_name = (dso->name[0] != '\0') ? dso->name : "unknown";
    module_writer->SetName(module_name);
    module_writer->SetImageBaseAddress(dso->base);
    module_writer->SetImageSize(0);
    module_writer->SetTimestamp(0);

    module_writer->SetFileVersion(1, 0, 0, 0);
    module_writer->SetProductVersion(1, 0, 0, 0);

    if (dso->buildid[0] != '\0' && strlen(dso->buildid) >= 2) {
      size_t buildid_str_len = strlen(dso->buildid);

      if (buildid_str_len % 2 == 0) {
        size_t binary_len = buildid_str_len / 2;
        std::vector<uint8_t> buildid_binary(binary_len);

        bool conversion_ok = true;
        for (size_t i = 0; i < binary_len; i++) {
          char hex_byte[3] = {dso->buildid[i * 2], dso->buildid[i * 2 + 1],
                              '\0'};
          char* endptr = nullptr;

          if (!isxdigit((unsigned char)hex_byte[0]) ||
              !isxdigit((unsigned char)hex_byte[1])) {
            conversion_ok = false;
            break;
          }

          unsigned long byte_val = strtoul(hex_byte, &endptr, 16);
          if (endptr != hex_byte + 2 || byte_val > 0xFF) {
            conversion_ok = false;
            break;
          }

          buildid_binary[i] = static_cast<uint8_t>(byte_val);
        }

        if (conversion_ok) {
          auto buildid_writer =
              std::make_unique<MinidumpModuleCodeViewRecordBuildIDWriter>();

          buildid_writer->SetBuildID(buildid_binary);

          module_writer->SetCodeViewRecord(std::move(buildid_writer));

          if (verbosity_level >= 3) {
            printf(
                "nbl_coredump: Added BuildID CodeView record for module: %s\n",
                module_name);
            printf("nbl_coredump: BuildID (hex): %s\n", dso->buildid);
            printf("nbl_coredump: BuildID (binary size): %zu bytes\n",
                   buildid_binary.size());
          }

          module_list_writer->AddModule(std::move(module_writer));
          module_count++;
          continue;
        }
      }
    }

    auto codeview_writer =
        std::make_unique<MinidumpModuleCodeViewRecordPDB70Writer>();

    crashpad::UUID uuid;
    uuid.InitializeWithNew();

    codeview_writer->SetUUIDAndAge(uuid, 0);

    std::string pdb_name;
    if (module_name[0] != '\0') {
      const char* last_slash = strrchr(module_name, '/');
      if (last_slash) {
        pdb_name = last_slash + 1;
      } else {
        pdb_name = module_name;
      }

      size_t dot_pos = pdb_name.find_last_of('.');
      if (dot_pos != std::string::npos) {
        pdb_name = pdb_name.substr(0, dot_pos);
      }
    } else {
      pdb_name = "unknown";
    }

    pdb_name += ".pdb";
    codeview_writer->SetPDBName(pdb_name);

    module_writer->SetCodeViewRecord(std::move(codeview_writer));

    if (verbosity_level >= 3) {
      printf(
          "nbl_coredump: Created default PDB70 CodeView record for module: "
          "%s\n",
          module_name);
      printf("nbl_coredump: PDB name: %s\n", pdb_name.c_str());
    }

    module_list_writer->AddModule(std::move(module_writer));
    module_count++;
  }

  if (verbosity_level >= 2) {
    printf("nbl_coredump: Added %d modules to minidump\n", module_count);
  }

  return minidump_file.AddStream(std::move(module_list_writer));
}

static bool AddCrashpadInfoStream(MinidumpFileWriter& minidump_file) {
  std::unique_ptr<MinidumpCrashpadInfoWriter> crashpad_info_writer(
      new MinidumpCrashpadInfoWriter());

  UUID report_id;
  report_id.InitializeWithNew();
  crashpad_info_writer->SetReportID(report_id);

  UUID client_id;
  client_id.InitializeWithNew();
  crashpad_info_writer->SetClientID(client_id);

  std::unique_ptr<MinidumpSimpleStringDictionaryWriter>
      simple_annotations_writer(new MinidumpSimpleStringDictionaryWriter());

  std::unique_ptr<MinidumpSimpleStringDictionaryEntryWriter> entry1(
      new MinidumpSimpleStringDictionaryEntryWriter());
  entry1->SetKeyValue("product", "FuchsiaCrashLogger");
  simple_annotations_writer->AddEntry(std::move(entry1));

  std::unique_ptr<MinidumpSimpleStringDictionaryEntryWriter> entry2(
      new MinidumpSimpleStringDictionaryEntryWriter());
  entry2->SetKeyValue("version", "1.0.0");
  simple_annotations_writer->AddEntry(std::move(entry2));

  std::unique_ptr<MinidumpSimpleStringDictionaryEntryWriter> entry3(
      new MinidumpSimpleStringDictionaryEntryWriter());
  entry3->SetKeyValue("platform", "Fuchsia");
  simple_annotations_writer->AddEntry(std::move(entry3));

  std::unique_ptr<MinidumpSimpleStringDictionaryEntryWriter> entry4(
      new MinidumpSimpleStringDictionaryEntryWriter());
  entry4->SetKeyValue("dump_type", "minidump");
  simple_annotations_writer->AddEntry(std::move(entry4));

  std::unique_ptr<MinidumpSimpleStringDictionaryEntryWriter> entry5(
      new MinidumpSimpleStringDictionaryEntryWriter());
  entry5->SetKeyValue("crash_time", std::to_string(time(nullptr)));
  simple_annotations_writer->AddEntry(std::move(entry5));

  crashpad_info_writer->SetSimpleAnnotations(
      std::move(simple_annotations_writer));

  if (!crashpad_info_writer->IsUseful() && verbosity_level >= 2) {
    fprintf(stderr, "nbl_coredump: Crashpad info stream may not be useful\n");
  }

  return minidump_file.AddStream(std::move(crashpad_info_writer));
}

#if 0
static void SaveMinidumpToFile(MinidumpFileWriter& minidump_file,
                               const std::string& output_path) {
  if (output_path.empty()) {
    return;
  }

  crashpad::FileWriter file_writer;
  base::FilePath file_path(output_path);

  if (!file_writer.Open(file_path, crashpad::FileWriteMode::kCreateOrFail,
                        crashpad::FilePermissions::kOwnerOnly)) {
    fprintf(stderr, "nbl_coredump: Failed to open file for minidump: %s\n",
            output_path.c_str());
    return;
  }

  if (minidump_file.WriteEverything(&file_writer)) {
    printf("nbl_coredump: Minidump also saved to file: %s\n", output_path.c_str());
  } else {
    fprintf(stderr, "nbl_coredump: Failed to write minidump to file: %s\n",
            output_path.c_str());
  }

  file_writer.Close();
}
#endif

static bool generate_minidump_with_thread(
    zx_handle_t process_handle,
    zx_handle_t thread_handle,
    zx_koid_t thread_koid,
    const zx_thread_state_general_regs_t* thread_regs,
    const zx_exception_report_t& exception_report,
    const std::string& output_path,
    inspector_dsoinfo_t* dso_list) {
  if (process_handle == ZX_HANDLE_INVALID) {
    fprintf(stderr, "nbl_coredump: Invalid process handle for minidump\n");
    return false;
  }

  nebula_core_dump_buf_t* core_dump_buf =
      g_core_dump_buf.load(std::memory_order_acquire);
  if (!core_dump_buf) {
    fprintf(stderr, "nbl_coredump: Core dump buffer is null\n");
    return false;
  }

  if (verbosity_level >= 1) {
    printf(
        "=== BEGIN MINIDUMP GENERATION (pid=%zu, tid=%zu, exception=%u) ===\n",
        get_koid(process_handle), thread_koid, exception_report.header.type);
  }

  std::vector<std::unique_ptr<StackMemorySnapshotImpl>> snapshot_storage;
  MinidumpFileWriter minidump_file;

  std::unique_ptr<MinidumpMemoryListWriter> memory_list_writer(
      new MinidumpMemoryListWriter());
  MinidumpMemoryListWriter* memory_list_writer_ptr = memory_list_writer.get();

  if (!AddSystemInfoStream(minidump_file)) {
    fprintf(stderr, "nbl_coredump: Failed to add system info stream\n");
  }

  if (!AddMiscInfoStream(minidump_file, process_handle)) {
    fprintf(stderr, "nbl_coredump: Failed to add process info stream\n");
  }

  if (!AddExceptionInfoStream(minidump_file, thread_handle, thread_koid,
                              exception_report)) {
    fprintf(stderr, "nbl_coredump: Failed to add exception info stream\n");
  }

  if (!AddDetailedThreadListStream(minidump_file, process_handle, thread_handle,
                                   thread_koid, thread_regs,
                                   memory_list_writer_ptr, &snapshot_storage)) {
    fprintf(stderr, "nbl_coredump: Failed to add thread list stream\n");
    return false;
  }

  if (!AddModuleListStream(minidump_file, dso_list)) {
    fprintf(stderr, "nbl_coredump: Failed to add module list stream\n");
  }

  if (!minidump_file.AddStream(std::move(memory_list_writer))) {
    fprintf(stderr, "nbl_coredump: Failed to add memory list stream\n");
    return false;
  }

  if (!AddCrashpadInfoStream(minidump_file)) {
    fprintf(stderr, "nbl_coredump: Failed to add crashpad info stream\n");
  }

  __atomic_store_n(&core_dump_buf->size, 0u, __ATOMIC_RELEASE);
  memset(core_dump_buf->nebula_core_dump, 0, NBL_CORE_DUMP_MAX_SIZE);
  SharedMemoryWriter memory_writer(core_dump_buf->nebula_core_dump,
                                   NBL_CORE_DUMP_MAX_SIZE);

  if (!minidump_file.WriteEverything(&memory_writer)) {
    fprintf(stderr, "nbl_coredump: Failed to write minidump to memory\n");
    return false;
  }

  size_t dump_size = memory_writer.offset();
  __atomic_store_n(&core_dump_buf->size, static_cast<uint32_t>(dump_size),
                   __ATOMIC_RELEASE);

  send_crash_dump_signal();

  printf("nbl_coredump: %zu bytes written to shared memory\n", dump_size);
  if (verbosity_level >= 1) {
    printf("=== END MINIDUMP GENERATION ===\n");
  }

  if (!output_path.empty()) {
    // SaveMinidumpToFile(minidump_file, output_path);
  }

  return dump_size > 0;
}

static bool generate_core_dump_handle_with_thread(
    zx_handle_t process_handle,
    zx_handle_t thread_handle,
    zx_koid_t thread_koid,
    const zx_thread_state_general_regs_t* thread_regs,
    const zx_exception_report_t& exception_report,
    const std::string& output_path,
    inspector_dsoinfo_t* dso_list) {
  return generate_minidump_with_thread(process_handle, thread_handle,
                                       thread_koid, thread_regs,
                                       exception_report, output_path, dso_list);
}

void process_report(uint64_t pid,
                    uint64_t tid,
                    uint32_t type,
                    bool use_libunwind) {
  if (!ZX_EXCP_IS_ARCH(type) && type != ZX_EXCP_POLICY_ERROR)
    return;

  zx_handle_t process;
  zx_status_t status = subject_get_child(pid, ZX_RIGHT_SAME_RIGHTS, &process);
  if (status < 0) {
    printf("failed to get a handle to [%" PRIu64 "] : error %d\n", pid, status);
    return;
  }

  zx_handle_t thread;
  status = zx_object_get_child(process, tid, ZX_RIGHT_SAME_RIGHTS, &thread);
  if (status < 0) {
    printf("failed to get a handle to [%" PRIu64 ".%" PRIu64 "] : error %d\n",
           pid, tid, status);
    zx_handle_close(process);
    return;
  }

  zx_handle_t process_for_minidump = ZX_HANDLE_INVALID;
  zx_status_t dup_status =
      zx_handle_duplicate(process, ZX_RIGHT_SAME_RIGHTS, &process_for_minidump);

  if (dup_status != ZX_OK) {
    printf("WARNING: Failed to duplicate process handle for minidump: %d\n",
           dup_status);
    process_for_minidump = process;
  }

  // Record the crashed thread so that if we crash then self_dump_func
  // can (try to) "resume" the thread so that it's not left hanging.
  crashed_thread = thread;
  crashed_thread_excp_type = type;

  zx_exception_report_t report;
  status = zx_object_get_info(thread, ZX_INFO_THREAD_EXCEPTION_REPORT, &report,
                              sizeof(report), NULL, NULL);
  if (status < 0) {
    printf("failed to get exception report for [%" PRIu64 ".%" PRIu64
           "] : error %d\n",
           pid, tid, status);
    zx_handle_close(process);
    zx_handle_close(thread);
    return;
  }
  auto context = report.context;

  zx_thread_state_general_regs_t reg_buf;
  zx_thread_state_general_regs_t* regs = nullptr;
  zx_vaddr_t pc = 0, sp = 0, fp = 0;
  const char* arch = "aarch64";
  const char* fatal = "fatal ";

  char core_dump_path[256];
  bool core_dump_success = false;
  inspector_dsoinfo_t* dso_list = NULL;

  if (inspector_read_general_regs(thread, &reg_buf) != ZX_OK)
    goto Fail;
  // Delay setting this until here so Fail will know we now have the regs.
  regs = &reg_buf;

  arch = "aarch64";
  pc = regs->pc;
  sp = regs->sp;
  fp = regs->r[29];

  if (is_resumable_swbreak(type))
    fatal = "";
  // TODO: Remove this and make policy exceptions fatal.
  if (type == ZX_EXCP_POLICY_ERROR)
    fatal = "";

  char process_name[ZX_MAX_NAME_LEN];
  status = zx_object_get_property(process, ZX_PROP_NAME, process_name,
                                  sizeof(process_name));
  if (status < 0) {
    strlcpy(process_name, "unknown", sizeof(process_name));
  }

  char thread_name[ZX_MAX_NAME_LEN];
  status = zx_object_get_property(thread, ZX_PROP_NAME, thread_name,
                                  sizeof(thread_name));
  if (status < 0) {
    strlcpy(thread_name, "unknown", sizeof(thread_name));
  }

  printf("<== %sexception: process %s[%" PRIu64 "] thread %s[%" PRIu64 "]\n",
         fatal, process_name, pid, thread_name, tid);
  printf("<== %s, PC at 0x%" PRIxPTR "\n", excp_type_to_str(report.header.type),
         pc);

  inspector_print_general_regs(stdout, regs, &context.arch.u.arm_64);

  // Only output the Fault address register and ESR if there's a data fault.
  if (ZX_EXCP_FATAL_PAGE_FAULT == report.header.type) {
    printf(" far %#18" PRIx64 " esr %#18x\n", context.arch.u.arm_64.far,
           context.arch.u.arm_64.esr);
  }

  printf("bottom of user stack:\n");
  dump_memory(process, sp, kMemoryDumpSize);

  printf("arch: %s\n", arch);

  dso_list = inspector_dso_fetch_list(process);
  inspector_dso_print_list(stdout, dso_list);
  inspector_print_backtrace(stdout, process, thread, dso_list, pc, sp, fp,
                            use_libunwind);

  snprintf(core_dump_path, sizeof(core_dump_path),
           "/data/core.pid%" PRIu64 ".tid%" PRIu64 ".dump", pid, tid);

  core_dump_success = generate_core_dump_handle_with_thread(
      process_for_minidump, thread, tid, regs, report, core_dump_path, dso_list);

  if (dso_list) {
    inspector_dso_free_list(dso_list);
  }

  if (process_for_minidump != process &&
      process_for_minidump != ZX_HANDLE_INVALID) {
    zx_handle_close(process_for_minidump);
  }

  if (!core_dump_success && verbosity_level >= 1) {
    printf("nbl_coredump: Core dump generation failed or was incomplete\n");
  }

Fail:
  if (verbosity_level >= 1)
    printf("Done handling thread %" PRIu64 ".%" PRIu64 ".\n", get_koid(process),
           get_koid(thread));

  // allow the thread (and then process) to die, unless the exception is
  // to just trigger a backtrace (if enabled)
  resume_thread_from_exception(thread, type, regs);
  crashed_thread = ZX_HANDLE_INVALID;
  crashed_thread_excp_type = 0u;

  zx_handle_close(thread);
  zx_handle_close(process);
}

zx_status_t bind_subject_exception_port(zx_handle_t eport) {
  return zx_task_bind_exception_port(subject, eport, kSysExceptionKey, 0);
}

zx_status_t unbind_subject_exception_port() {
  return zx_task_bind_exception_port(subject, ZX_HANDLE_INVALID,
                                     kSysExceptionKey, 0);
}

int self_dump_func(void* arg) {
  zx_handle_t ex_port =
      static_cast<zx_handle_t>(reinterpret_cast<uintptr_t>(arg));

  // TODO: There may be exceptions we can recover from, but for now KISS
  // and just terminate on any exception.

  zx_port_packet_t packet;
  zx_port_wait(ex_port, ZX_TIME_INFINITE, &packet, 0);
  if (packet.key != kSelfExceptionKey) {
    print_error("invalid crash key");
    return 1;
  }

  fprintf(stderr, "crashlogger: crashed!\n");

  // The main thread got an exception.
  // Try to print a dump of it before we shutdown.

  // Disable subject exception handling ASAP: If we get another exception
  // we're hosed.
  auto unbind_status = unbind_subject_exception_port();

  // Also, before we do anything else, "resume" the original crashing thread.
  // Otherwise whomever is waiting on its process to terminate will hang.
  // And best do this ASAP in case we ourselves crash.
  // If this was a resumable exception we'll instead kill the process,
  // but we only get here if crashlogger itself crashed.
  if (crashed_thread != ZX_HANDLE_INVALID) {
    resume_thread_from_exception(crashed_thread, crashed_thread_excp_type,
                                 nullptr);
  }

  // Now we can check the return code of the unbinding. We don't want to
  // terminate until the original crashing thread is "resumed".
  // This could be an assert, but we don't want the check disabled in
  // release builds.
  if (unbind_status != ZX_OK) {
    print_zx_error("WARNING: unable to unbind subject exception port",
                   unbind_status);
    // This "shouldn't happen", safer to just terminate.
    exit(1);
  }

  // Pass false for use_libunwind on the assumption that if we crashed
  // because of libunwind then we might crash again (which is ok, we'll
  // handle it appropriately). In order to get a useful backtrace in this
  // situation crashlogger,libunwind,libbacktrace are compiled with frame
  // pointers. This decision needs to be revisited if/when we need/want
  // to compile any of these without frame pointers.
  process_report(packet.exception.pid, packet.exception.tid, packet.type,
                 false);

  exit(1);
}

void usage() {
  fprintf(stderr, "Usage: crashlogger [options]\n");
  fprintf(stderr, "Options:\n");
  fprintf(stderr, "  -v[n] = set verbosity level to N\n");
  fprintf(stderr, "  -f = force replacement of existing crashlogger\n");
  fprintf(stderr, "  -n = do not use libunwind\n");
  fprintf(stderr, "  -s[on|off] = enable s/w breakpoints to trigger\n");
  fprintf(stderr, "      a backtrace without terminating the process\n");
  fprintf(stderr, "\n");
  fprintf(stderr,
          "The task to monitor must be passed as PA_HND(PA_USER0, 0).\n");
  fprintf(stderr, "\n");
  fprintf(
      stderr,
      "The exception port may be passed in as an argument,\n"
      "as PA_HND(PA_USER0, 1). The port must be bound to the provided task's\n"
      "exception port. (Note that the port key value must match the one used\n"
      "by crashlogger.)\n");
}

int main(int argc, char** argv) {
  // devmgr routes stdout to a debuglog handle, which is not a tty. Keep
  // newline-terminated service logs visible even when this process is idle.
  setvbuf(stdout, nullptr, _IOLBF, 0);

  zx_status_t status;
  bool force = false;
  // Whether to use libunwind or not.
  // If not then we use a simple algorithm that assumes ABI-specific
  // frame pointers are present.
  bool use_libunwind = true;

  for (int i = 1; i < argc; ++i) {
    const char* arg = argv[i];
    if (strncmp(arg, "-v", 2) == 0) {
      if (arg[2] != '\0') {
        verbosity_level = atoi(arg + 2);
      } else {
        verbosity_level = 1;
      }
    } else if (strcmp(arg, "-f") == 0) {
      force = true;
    } else if (strcmp(arg, "-n") == 0) {
      use_libunwind = false;
    } else if (strncmp(arg, "-s", 2) == 0) {
      if (arg[2] == '\0') {
        swbreak_backtrace_enabled = true;
      } else if (strcmp(arg, "-son") == 0) {
        swbreak_backtrace_enabled = true;
      } else if (strcmp(arg, "-soff") == 0) {
        swbreak_backtrace_enabled = false;
      } else {
        usage();
        return 1;
      }
    } else {
      usage();
      return 1;
    }
  }

  inspector_set_verbosity(verbosity_level);

  // At debugging level 1 print our dso list (in case we crash in a way
  // that prevents printing it later).
  if (verbosity_level >= 1) {
    zx_handle_t self = zx_process_self();
    inspector_dsoinfo_t* dso_list = inspector_dso_fetch_list(self);
    printf("Crashlogger dso list:\n");
    inspector_dso_print_list(stdout, dso_list);
    inspector_dso_free_list(dso_list);
  }

  subject = zx_get_startup_handle(PA_HND(PA_USER0, 0));
  if (subject == ZX_HANDLE_INVALID) {
    fprintf(stderr, "error: unable to find a task to monitor in PA_USER0.\n");
    return 1;
  }

  // If asked, undo any previously installed exception port.
  // This is useful if the system gets in a state where we want to replace
  // an existing crashlogger with this one.
  if (force) {
    status = unbind_subject_exception_port();
    if (status != ZX_OK) {
      print_zx_error("unable to unbind subject exception port", status);
      return 1;
    }
  }

  zx_handle_t thread_self = thrd_get_zx_handle(thrd_current());
  if (thread_self == ZX_HANDLE_INVALID) {
    print_zx_error("unable to get thread self", thread_self);
    return 1;
  }

  zx_handle_t self_dump_port;
  if ((status = zx_port_create(0, &self_dump_port)) < 0) {
    print_zx_error("zx_port_create failed", status);
    return 1;
  }

  // A thread to wait for and process internal exceptions.
  // This is done so that we can recognize when we ourselves have
  // crashed: We still want a dump, and we need to still mark the original
  // crashing thread as resumed.
  thrd_t self_dump_thread;
  void* self_dump_arg =
      reinterpret_cast<void*>(static_cast<uintptr_t>(self_dump_port));
  int ret = thrd_create(&self_dump_thread, self_dump_func, self_dump_arg);
  if (ret != thrd_success) {
    print_error("thrd_create_with_name failed");
    return 1;
  }

  zx_handle_t thread_handle = thrd_get_zx_handle(self_dump_thread);
  if (thread_handle != ZX_HANDLE_INVALID) {
    zx_object_set_property(thread_handle, ZX_PROP_NAME, "self-dump-thread",
                           sizeof("self-dump-thread") - 1);
  }

  // Bind this exception handler to the main thread instead of the process
  // so that the crashlogger crash dumper doesn't get its own exceptions.
  status = zx_task_bind_exception_port(thread_self, self_dump_port,
                                       kSelfExceptionKey, 0);
  if (status < 0) {
    print_zx_error("unable to set self exception port", status);
    return 1;
  }

  // The exception port may be passed in from the parent process.  If it
  // wasn't, we bind the subject exception port.
  zx_handle_t ex_port = zx_get_startup_handle(PA_HND(PA_USER0, 1));
  if (ex_port == ZX_HANDLE_INVALID) {
    if ((status = zx_port_create(0, &ex_port)) < 0) {
      print_zx_error("zx_port_create failed", status);
      return 1;
    }

    status = bind_subject_exception_port(ex_port);
    if (status < 0) {
      print_zx_error("unable to bind subject exception port", status);
      return 1;
    }
  }

  zx_handle_t passed_root_resource = zx_get_startup_handle(PA_HND(PA_USER0, 2));
  if (passed_root_resource != ZX_HANDLE_INVALID) {
    g_root_resource.reset(passed_root_resource);
    printf("nbl_coredump: using passed root_resource_handle\n");
  } else {
    printf("nbl_coredump: no root_resource_handle passed\n");
  }

  dev_handle = zx_get_startup_handle(PA_HND(PA_USER0, 3));

  if (dev_handle != ZX_HANDLE_INVALID) {
    fdio_ns_t* ns = NULL;
    zx_status_t status = fdio_ns_create(&ns);
    if (status == ZX_OK) {
      status = fdio_ns_bind(ns, "/dev", dev_handle);
      if (status == ZX_OK) {
        status = fdio_ns_install(ns);
        if (status == ZX_OK) {
          printf("nbl_coredump: successfully mounted /dev directory\n");

          int dev_fd = open("/dev", O_RDONLY | O_DIRECTORY);
          if (dev_fd >= 0) {
            printf("nbl_coredump: /dev directory verified\n");
            close(dev_fd);
          } else {
            printf(
                "nbl_coredump: warning - cannot open /dev after mounting: %s\n",
                strerror(errno));
          }
        } else {
          printf("nbl_coredump: failed to install namespace: %d\n", status);
          fdio_ns_destroy(ns);
        }
      } else {
        printf("nbl_coredump: failed to bind /dev: %d\n", status);
        zx_handle_close(dev_handle);
        fdio_ns_destroy(ns);
      }
    } else {
      printf("nbl_coredump: failed to create namespace: %d\n", status);
      zx_handle_close(dev_handle);
    }
  } else {
    printf("nbl_coredump: no /dev handle passed\n");
  }

  if (StartCrashloggerService()) {
    printf("nbl_coredump: crashlogger service ready\n");
  } else {
    printf("nbl_coredump: crashlogger service unavailable\n");
  }

  while (true) {
    zx_port_packet_t packet;
    zx_port_wait(ex_port, ZX_TIME_INFINITE, &packet, 0);
    if (packet.key != kSysExceptionKey) {
      print_error("invalid crash key");
      return 1;
    }

    process_report(packet.exception.pid, packet.exception.tid, packet.type,
                   use_libunwind);
  }

  return 0;
}
