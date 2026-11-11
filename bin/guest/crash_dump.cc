#include "crash_dump.h"
#include <dirent.h>
#include <errno.h>
#include <fbl/unique_ptr.h>
#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>
#include <zircon/device/ktrace.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

static zx_handle_t get_crashlogger_service(void) {
  FXL_LOG(INFO) << "nbl_coredump: Opening ktrace device to get service...";

  int ktrace_fd = open("/dev/misc/ktrace", O_RDWR);
  if (ktrace_fd < 0) {
    FXL_LOG(INFO) << "nbl_coredump: Failed to open ktrace device: "
                  << strerror(errno);
    return ZX_HANDLE_INVALID;
  }

  zx_handle_t service_handle = ZX_HANDLE_INVALID;
  ssize_t result =
      ioctl_ktrace_get_crashlogger_service(ktrace_fd, &service_handle);

  if (result < 0) {
    FXL_LOG(INFO) << "nbl_coredump: ioctl failed: " << result
                  << " (errno=" << errno << ", " << strerror(errno) << ")";
    close(ktrace_fd);
    return ZX_HANDLE_INVALID;
  }

  close(ktrace_fd);

  if (service_handle == ZX_HANDLE_INVALID) {
    FXL_LOG(INFO) << "nbl_coredump: ioctl succeeded but returned invalid handle";
    return ZX_HANDLE_INVALID;
  }

  FXL_LOG(INFO) << "nbl_coredump: Got service handle from ioctl: "
                << service_handle;
  return service_handle;
}

static zx_handle_t get_crashlogger_service_event(void) {
  int ktrace_fd = open("/dev/misc/ktrace", O_RDWR);
  if (ktrace_fd < 0) {
    FXL_LOG(ERROR) << "nbl_coredump: failed to open ktrace device for service "
                   << "event: " << strerror(errno);
    return ZX_HANDLE_INVALID;
  }

  zx_handle_t service_event = ZX_HANDLE_INVALID;
  ssize_t result =
      ioctl_ktrace_get_nbl_coredump_service_event(ktrace_fd, &service_event);
  close(ktrace_fd);

  if (result < 0 || service_event == ZX_HANDLE_INVALID) {
    FXL_LOG(ERROR) << "nbl_coredump: failed to get service event: " << result
                   << " (errno=" << errno << ", " << strerror(errno) << ")";
    return ZX_HANDLE_INVALID;
  }
  return service_event;
}

int nbl_crash_dump_process(void* args) {
  fbl::unique_ptr<nbl_crash_dump_task_args_t> task_args(
      static_cast<nbl_crash_dump_task_args_t*>(args));
  if (!task_args || !task_args->guest ||
      task_args->stop_event == ZX_HANDLE_INVALID) {
    FXL_LOG(ERROR) << "nbl_coredump: invalid task arguments";
    return ZX_ERR_INVALID_ARGS;
  }

  machina::Guest* guest = task_args->guest;
  zx_handle_t service_handle = ZX_HANDLE_INVALID;
  zx_handle_t service_event = get_crashlogger_service_event();
  if (service_event == ZX_HANDLE_INVALID) {
    return ZX_ERR_NOT_FOUND;
  }

  FXL_LOG(INFO) << "nbl_coredump: nebula_core_dump thread started";

  for (;;) {
    if (service_handle == ZX_HANDLE_INVALID) {
      service_handle = get_crashlogger_service();
      if (service_handle == ZX_HANDLE_INVALID) {
        zx_wait_item_t wait_items[] = {
            {service_event, ZX_USER_SIGNAL_0, 0},
            {task_args->stop_event, ZX_USER_SIGNAL_0, 0},
        };
        zx_status_t status = zx_object_wait_many(
            wait_items, sizeof(wait_items) / sizeof(wait_items[0]),
            ZX_TIME_INFINITE);
        if (status != ZX_OK) {
          FXL_LOG(ERROR) << "nbl_coredump: service availability wait failed: "
                         << status;
          break;
        }
        if (wait_items[1].pending & ZX_USER_SIGNAL_0) {
          FXL_LOG(INFO) << "nbl_coredump: thread stopped";
          break;
        }
        continue;
      }

      FXL_LOG(INFO) << "nbl_coredump: got crashlogger service handle";
    }

    zx_wait_item_t wait_items[] = {
        {service_handle, ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED, 0},
        {task_args->stop_event, ZX_USER_SIGNAL_0, 0},
    };
    zx_status_t status = zx_object_wait_many(
        wait_items, sizeof(wait_items) / sizeof(wait_items[0]), ZX_TIME_INFINITE);
    if (status != ZX_OK) {
      FXL_LOG(ERROR) << "nbl_coredump: service wait failed: " << status;
      break;
    }
    if (wait_items[1].pending & ZX_USER_SIGNAL_0) {
      FXL_LOG(INFO) << "nbl_coredump: thread stopped";
      break;
    }
    const bool peer_closed = wait_items[0].pending & ZX_CHANNEL_PEER_CLOSED;
    if (wait_items[0].pending & ZX_CHANNEL_READABLE) {
      char reply[256];
      zx_handle_t handles[ZX_CHANNEL_MAX_MSG_HANDLES];
      uint32_t actual_bytes = 0;
      uint32_t actual_handles = 0;
      status = zx_channel_read(service_handle, 0, reply, handles,
                               sizeof(reply) - 1,
                               sizeof(handles) / sizeof(handles[0]),
                               &actual_bytes, &actual_handles);
      if (status != ZX_OK) {
        if (status == ZX_ERR_PEER_CLOSED) {
          FXL_LOG(INFO) << "nbl_coredump: crashlogger service peer closed";
          zx_handle_close(service_handle);
          service_handle = ZX_HANDLE_INVALID;
          continue;
        }
        FXL_LOG(ERROR) << "nbl_coredump: service read failed: " << status;
        break;
      }

      for (uint32_t i = 0; i < actual_handles; ++i) {
        zx_handle_close(handles[i]);
      }

      if (actual_bytes > 0) {
        reply[actual_bytes] = '\0';
        FXL_LOG(INFO) << "nbl_coredump: received coredump: " << reply;
        status = guest->SignalInterrupt(/*mask=*/0x1, guest->nbl_coredump_irq());
        if (status == ZX_OK) {
          FXL_LOG(INFO)
              << "nbl_coredump: nebula_coredump send interrupt success";
        } else {
          FXL_LOG(ERROR) << "nbl_coredump: failed to send interrupt: "
                         << status;
        }
      }
    }
    if (peer_closed) {
      FXL_LOG(INFO) << "nbl_coredump: crashlogger service peer closed";
      zx_handle_close(service_handle);
      service_handle = ZX_HANDLE_INVALID;
    }
  }

  if (service_handle != ZX_HANDLE_INVALID) {
    zx_handle_close(service_handle);
  }
  zx_handle_close(service_event);
  return 0;
}
