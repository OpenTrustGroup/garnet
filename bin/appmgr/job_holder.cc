// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "garnet/bin/appmgr/job_holder.h"
#include <algorithm>
#include <errno.h>
#include <fcntl.h>
#include <fdio/namespace.h>
#include <fdio/util.h>
#include <launchpad/launchpad.h>
#include <lib/async/default.h>
#include <lib/zx/process.h>
#include <string.h>
#include <unistd.h>
#include <zircon/process.h>
#include <zircon/processargs.h>
#include <zircon/status.h>
#include <zircon/appmgr.h>
#include <zircon/device/dmctl.h>
#include <zircon/syscalls/port.h>

#include <atomic>
#include <mutex>
#include <string>
#include <threads.h>
#include <utility>
#include <vector>

#include "garnet/bin/appmgr/dynamic_library_loader.h"
#include "garnet/bin/appmgr/namespace_builder.h"
#include "garnet/bin/appmgr/runtime_metadata.h"
#include "garnet/bin/appmgr/url_resolver.h"
#if OTG_VENUS_CI
#include "garnet/bin/appmgr/cmx_metadata.h"
#endif
#include "garnet/lib/far/format.h"
#include "lib/app/cpp/connect.h"
#include "lib/fsl/handles/object_info.h"
#include "lib/fsl/io/fd.h"
#include "lib/fsl/vmo/file.h"
#include "lib/fxl/files/file.h"
#include "lib/fxl/functional/auto_call.h"
#include "lib/fxl/functional/make_copyable.h"
#include "lib/fxl/strings/string_printf.h"
#include "lib/svc/cpp/services.h"

#ifdef __Nebula__
#include "nbl/grt_trusty_helper.h"
#include "nbl/otrp_vfs_proxy.h"
#include <zircon/syscalls.h>
#include <zircon/syscalls/hypervisor.h>
#include <zircon/syscalls/policy.h>
#endif

namespace component {
namespace {

constexpr zx_rights_t kChildJobRights = ZX_RIGHTS_BASIC | ZX_RIGHTS_IO;

constexpr char kNumberedLabelFormat[] = "env-%d";
constexpr char kAppPath[] = "bin/app";
constexpr char kAppArv0[] = "/pkg/bin/app";
constexpr char kLegacyFlatExportedDirPath[] = "meta/legacy_flat_exported_dir";
constexpr char kRuntimePath[] = "meta/runtime";
constexpr char kSandboxPath[] = "meta/sandbox";

#ifdef __Nebula__
constexpr char kPowerWatcherDev[] = "/dev/misc/power-watcher";
constexpr char kPmServiceDev[] = "/dev/misc/pm-service";
constexpr uint32_t kPowerWatcherFanoutGraceMs =
    (DMCTL_POWER_NOTIFY_GRACE_MS > 500)
        ? (DMCTL_POWER_NOTIFY_GRACE_MS - 500)
        : DMCTL_POWER_NOTIFY_GRACE_MS;
constexpr uint32_t kFatalPowerWatcherFanoutGraceMs =
    (DMCTL_POWER_FATAL_REBOOT_GRACE_MS > 50)
        ? (DMCTL_POWER_FATAL_REBOOT_GRACE_MS - 50)
        : DMCTL_POWER_FATAL_REBOOT_GRACE_MS;
constexpr zx_duration_t kFatalRebootCompletionReserve = ZX_MSEC(50);

struct PowerWatcherClient {
  uint32_t id = 0;
  bool subscribed = false;
  bool fatal_reboot_subscribed = false;
  std::string name;
  zx::channel channel;
};

std::mutex g_power_watcher_lock;
// Serializes BroadcastPowerMessageAndWait so two notifies cannot interleave
// writes on the same client channels. The client-list mutex is not held
// across wait/sleep.
std::mutex g_power_watcher_fanout_lock;
std::atomic<bool> g_power_watcher_fanout_in_progress{false};
std::mutex g_power_watcher_init_lock;
std::atomic<bool> g_fatal_reboot_pending{false};
bool g_power_watcher_registered = false;
uint32_t g_power_watcher_next_client_id = 1;
std::atomic<uint32_t> g_fatal_reboot_power_watcher_seq{0};
std::vector<PowerWatcherClient> g_power_watcher_clients;
std::mutex g_pm_service_broker_lock;
zx_handle_t g_pm_service_broker = ZX_HANDLE_INVALID;

uint32_t NextFatalRebootPowerWatcherSeq() {
  uint32_t seq =
      g_fatal_reboot_power_watcher_seq.fetch_add(1, std::memory_order_relaxed) + 1;
  if (seq == 0) {
    seq = g_fatal_reboot_power_watcher_seq.fetch_add(1, std::memory_order_relaxed) + 1;
  }
  return seq;
}
#endif

enum class LaunchType {
  kProcess,
  kArchive,
};

std::vector<const char*> GetArgv(const std::string& argv0,
                                 const ApplicationLaunchInfo& launch_info) {
  std::vector<const char*> argv;
  argv.reserve(launch_info.arguments->size() + 1);
  argv.push_back(argv0.c_str());
  for (const auto& argument : *launch_info.arguments)
    argv.push_back(argument.get().c_str());
  return argv;
}

// The very first nested environment process we create gets the
// PA_DIRECTORY_REQUEST given to us by our parent. It's slightly awkward that we
// don't publish the root environment's services. We should consider
// reorganizing the boot process so that the root environment's services are
// the ones we want to publish.
void PublishServicesForFirstNestedEnvironment(ServiceProviderBridge* services) {
  static zx_handle_t request = zx_get_startup_handle(PA_DIRECTORY_REQUEST);
  if (request == ZX_HANDLE_INVALID)
    return;
  services->ServeDirectory(zx::channel(request));
  request = ZX_HANDLE_INVALID;
}

#ifdef __Nebula__
zx_status_t RegisterPowerWatcherAt(const char* path, zx_handle_t* out) {
  zx_handle_t local = ZX_HANDLE_INVALID;
  zx_handle_t remote = ZX_HANDLE_INVALID;
  zx_status_t status = zx_channel_create(0, &local, &remote);
  if (status != ZX_OK)
    return status;

  int fd = open(path, O_RDONLY);
  if (fd < 0) {
    zx_handle_close(local);
    zx_handle_close(remote);
    return ZX_ERR_NOT_FOUND;
  }

  status = ioctl_dmctl_add_power_watcher(fd, &remote);
  close(fd);
  // SET_HANDLE ioctls consume the handle argument even on failure.
  if (status != ZX_OK) {
    zx_handle_close(local);
    return status;
  }

  *out = local;
  return ZX_OK;
}

zx_status_t RegisterPmServiceAt(const char* path, zx_handle_t* out) {
  zx_handle_t local = ZX_HANDLE_INVALID;
  zx_handle_t remote = ZX_HANDLE_INVALID;
  zx_status_t status = zx_channel_create(0, &local, &remote);
  if (status != ZX_OK)
    return status;

  int fd = open(path, O_RDONLY);
  if (fd < 0) {
    FXL_LOG(ERROR) << "PM service bootstrap: open " << path << " failed errno="
                   << errno << " (" << strerror(errno) << ")";
    zx_handle_close(local);
    zx_handle_close(remote);
    return ZX_ERR_NOT_FOUND;
  }

  status = ioctl_dmctl_add_pm_service(fd, &remote);
  close(fd);
  // SET_HANDLE ioctls consume the handle argument even on failure.
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "PM service bootstrap: ioctl add service failed status="
                   << status << " (" << zx_status_get_string(status) << ")";
    zx_handle_close(local);
    return status;
  }

  *out = local;
  return ZX_OK;
}

int PmServiceBootstrapThread(void* arg) {
  struct BootstrapEndpoint {
    zx_handle_t handle;
    uint64_t key;
  };

  zx_handle_t broker = (zx_handle_t)(uintptr_t)arg;
  zx_handle_t port = ZX_HANDLE_INVALID;
  zx_status_t status = zx_port_create(0, &port);
  if (status != ZX_OK) {
    zx_handle_close(broker);
    return 0;
  }

  constexpr uint64_t kBrokerKey = 1;
  status = zx_object_wait_async(broker, port, kBrokerKey,
                                ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                ZX_WAIT_ASYNC_REPEATING);
  if (status != ZX_OK) {
    zx_handle_close(port);
    zx_handle_close(broker);
    return 0;
  }

  std::vector<BootstrapEndpoint> endpoints;
  uint64_t next_key = kBrokerKey + 1;
  for (;;) {
    zx_port_packet_t packet = {};
    status = zx_port_wait(port, ZX_TIME_INFINITE, &packet, 0);
    if (status != ZX_OK)
      break;

    if (packet.key == kBrokerKey) {
      if (packet.signal.observed & ZX_CHANNEL_PEER_CLOSED)
        break;

      for (;;) {
        dmctl_pm_service_bootstrap_msg_t request = {};
        zx_handle_t server = ZX_HANDLE_INVALID;
        uint32_t actual = 0;
        uint32_t hcount = 0;
        status = zx_channel_read(broker, 0, &request, &server,
                                 sizeof(request), 1, &actual, &hcount);
        if (status == ZX_ERR_SHOULD_WAIT)
          break;
        if (status != ZX_OK)
          break;
        if (actual != sizeof(request) || hcount != 1 ||
            request.op != DMCTL_PM_SERVICE_BROKER_ENDPOINT) {
          if (hcount == 1)
            zx_handle_close(server);
          continue;
        }

        uint64_t key = next_key++;
        if (key == kBrokerKey)
          key = next_key++;
        status = zx_object_wait_async(
            server, port, key, ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
            ZX_WAIT_ASYNC_REPEATING);
        if (status != ZX_OK) {
          zx_handle_close(server);
          continue;
        }
        endpoints.push_back({server, key});
      }
      continue;
    }

    auto endpoint = std::find_if(
        endpoints.begin(), endpoints.end(),
        [&packet](const BootstrapEndpoint& candidate) { return candidate.key == packet.key; });
    if (endpoint == endpoints.end())
      continue;

    dmctl_pm_service_bootstrap_msg_t request = {};
    zx_handle_t reply_channel = ZX_HANDLE_INVALID;
    uint32_t actual = 0;
    uint32_t hcount = 0;
    status = zx_channel_read(endpoint->handle, 0, &request, &reply_channel,
                             sizeof(request), 1, &actual, &hcount);
    if (status == ZX_ERR_SHOULD_WAIT) {
      if (packet.signal.observed & ZX_CHANNEL_PEER_CLOSED) {
        zx_handle_close(endpoint->handle);
        endpoints.erase(endpoint);
      }
      continue;
    }
    if (status != ZX_OK || actual != sizeof(request) || hcount != 1 ||
        request.op != DMCTL_PM_SERVICE_BOOTSTRAP_REQUEST) {
      if (status != ZX_ERR_PEER_CLOSED) {
        FXL_LOG(ERROR) << "PM service bootstrap request read failed status=" << status
                       << " actual=" << actual << " handles=" << hcount;
      }
      if (status == ZX_OK && hcount == 1)
        zx_handle_close(reply_channel);
      zx_handle_close(endpoint->handle);
      endpoints.erase(endpoint);
      continue;
    }

    zx_handle_t service_endpoint = ZX_HANDLE_INVALID;
    status = RegisterPmServiceAt(kPmServiceDev, &service_endpoint);
    if (status != ZX_OK) {
      FXL_LOG(ERROR) << "PM service bootstrap request failed status=" << status
                     << " (" << zx_status_get_string(status) << ")";
    }
    dmctl_pm_service_bootstrap_msg_t reply = {
        .op = DMCTL_PM_SERVICE_BOOTSTRAP_RESPONSE,
        .status = status,
    };
    if (status == ZX_OK) {
      status = zx_channel_write(reply_channel, 0, &reply, sizeof(reply),
                                &service_endpoint, 1);
      if (status != ZX_OK) {
        FXL_LOG(ERROR) << "PM service bootstrap response write failed status=" << status
                       << " (" << zx_status_get_string(status) << ")";
        zx_handle_close(service_endpoint);
      }
    } else {
      zx_status_t reply_status =
          zx_channel_write(reply_channel, 0, &reply, sizeof(reply), nullptr, 0);
      if (reply_status != ZX_OK) {
        FXL_LOG(ERROR) << "PM service bootstrap error response write failed status="
                       << reply_status << " (" << zx_status_get_string(reply_status)
                       << ")";
      }
    }
    zx_handle_close(reply_channel);
    zx_handle_close(endpoint->handle);
    endpoints.erase(endpoint);
  }
  for (const auto& endpoint : endpoints)
    zx_handle_close(endpoint.handle);
  zx_handle_close(port);
  zx_handle_close(broker);
  return 0;
}

bool GraphSchedulerEnabled() {
  uint32_t profile = 0;
  return zx_system_get_pm_profile(&profile) == ZX_OK &&
         (profile & ZX_PM_PROFILE_GRAPH) != 0;
}

bool PowerWatcherEnabled() {
  uint32_t profile = 0;
  return zx_system_get_pm_profile(&profile) == ZX_OK &&
         (profile & ZX_PM_PROFILE_PW_WATCHER) != 0;
}

bool EnsurePmServiceBroker() {
  std::lock_guard<std::mutex> guard(g_pm_service_broker_lock);
  if (g_pm_service_broker != ZX_HANDLE_INVALID) {
    return true;
  }

  zx_handle_t thread_endpoint = ZX_HANDLE_INVALID;
  zx_handle_t broker = ZX_HANDLE_INVALID;
  zx_status_t status = zx_channel_create(0, &thread_endpoint, &broker);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "PM service broker channel creation failed status=" << status
                   << " (" << zx_status_get_string(status) << ")";
    return false;
  }

  thrd_t thread;
  if (thrd_create(&thread, PmServiceBootstrapThread,
                  (void*)(uintptr_t)thread_endpoint) != thrd_success) {
    FXL_LOG(ERROR) << "PM service broker thread creation failed";
    zx_handle_close(thread_endpoint);
    zx_handle_close(broker);
    return false;
  }
  // The bootstrap thread owns |thread_endpoint|.  |broker| is retained by
  // appmgr to queue one server endpoint for each application.
  thrd_detach(thread);
  g_pm_service_broker = broker;
  return true;
}

void PushPmServiceHandle(const std::string& name,
                         std::vector<uint32_t>* ids,
                         std::vector<zx_handle_t>* handles) {
  if (!GraphSchedulerEnabled()) {
    return;
  }
  if (!EnsurePmServiceBroker()) {
    FXL_LOG(ERROR) << "PM service handle injection skipped for " << name;
    return;
  }

  // Channel endpoints intentionally do not carry ZX_RIGHT_DUPLICATE in this
  // Zircon version.  Create one bootstrap endpoint per application instead of
  // duplicating a shared endpoint, then hand the server endpoint to the broker
  // thread for registration with devmgr.
  zx_handle_t app = ZX_HANDLE_INVALID;
  zx_handle_t server = ZX_HANDLE_INVALID;
  zx_status_t status = zx_channel_create(0, &app, &server);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "PM service bootstrap channel creation failed for " << name
                   << " status=" << status << " ("
                   << zx_status_get_string(status) << ")";
    return;
  }

  dmctl_pm_service_bootstrap_msg_t request = {
      .op = DMCTL_PM_SERVICE_BROKER_ENDPOINT,
  };
  {
    std::lock_guard<std::mutex> guard(g_pm_service_broker_lock);
    if (g_pm_service_broker == ZX_HANDLE_INVALID) {
      zx_handle_close(server);
      zx_handle_close(app);
      FXL_LOG(ERROR) << "PM service broker became unavailable for " << name;
      return;
    }
    status = zx_channel_write(g_pm_service_broker, 0, &request, sizeof(request), &server, 1);
  }
  if (status != ZX_OK) {
    zx_handle_close(server);
    zx_handle_close(app);
    FXL_LOG(ERROR) << "PM service bootstrap request failed for " << name
                   << " status=" << status << " ("
                   << zx_status_get_string(status) << ")";
    return;
  }
  ids->push_back(DMCTL_PM_SERVICE_STARTUP_HANDLE);
  handles->push_back(app);
  FXL_VLOG(1) << "PM service handle injected for " << name;
}

long PowerWatcherElapsedMs(zx_time_t start) {
  return static_cast<long>((zx_clock_get(ZX_CLOCK_MONOTONIC) - start) /
                           ZX_MSEC(1));
}

void RemoveInvalidPowerWatcherClientsLocked() {
  for (auto it = g_power_watcher_clients.begin();
       it != g_power_watcher_clients.end();) {
    if (!it->channel.is_valid())
      it = g_power_watcher_clients.erase(it);
    else
      ++it;
  }
}

bool PowerWatcherPeerClosed(const zx::channel& channel) {
  if (!channel.is_valid())
    return true;
  zx_signals_t observed = 0;
  zx_status_t status = zx_object_wait_one(
      channel.get(), ZX_CHANNEL_PEER_CLOSED, 0, &observed);
  return status == ZX_OK && (observed & ZX_CHANNEL_PEER_CLOSED);
}

void PruneClosedPowerWatcherClientsLocked() {
  for (auto& client : g_power_watcher_clients) {
    if (PowerWatcherPeerClosed(client.channel))
      client.channel.reset();
  }
  RemoveInvalidPowerWatcherClientsLocked();
}

void ResetPowerWatcherClientByIdLocked(uint32_t id) {
  for (auto& client : g_power_watcher_clients) {
    if (client.id == id) {
      client.channel.reset();
      return;
    }
  }
}

void DrainPowerWatcherClientMessagesLocked() {
  for (auto& client : g_power_watcher_clients) {
    if (!client.channel.is_valid())
      continue;

    for (;;) {
      dmctl_power_msg_t msg = {};
      uint32_t actual = 0;
      zx_status_t status = zx_channel_read(client.channel.get(), 0, &msg,
                                           nullptr, sizeof(msg), 0, &actual,
                                           nullptr);
      if (status == ZX_ERR_SHOULD_WAIT)
        break;
      if (status == ZX_ERR_PEER_CLOSED) {
        FXL_LOG(INFO) << "power-watcher: client id=" << client.id
                      << " name='" << client.name << "'"
                      << " peer closed before subscribe";
        client.channel.reset();
        break;
      }
      if (status != ZX_OK) {
        FXL_LOG(INFO) << "power-watcher: client id=" << client.id
                      << " name='" << client.name << "'"
                      << " pre-read failed status=" << status;
        break;
      }
      if (actual != sizeof(msg)) {
        FXL_LOG(INFO) << "power-watcher: client id=" << client.id
                      << " name='" << client.name << "'"
                      << " bad pre-message size=" << actual;
        continue;
      }
      if (msg.reason == DMCTL_POWER_REASON_SUBSCRIBE) {
        if (!client.subscribed) {
          FXL_LOG(INFO) << "power-watcher: client id=" << client.id
                        << " name='" << client.name << "'"
                        << " subscribed";
        }
        client.subscribed = true;
        continue;
      }
      if (msg.reason == DMCTL_POWER_REASON_SUBSCRIBE_FATAL_REBOOT) {
        if (!client.fatal_reboot_subscribed) {
          FXL_LOG(INFO) << "power-watcher: client id=" << client.id
                        << " name='" << client.name << "'"
                        << " subscribed to fatal reboot";
        }
        client.fatal_reboot_subscribed = true;
        continue;
      }

      FXL_LOG(INFO) << "power-watcher: client id=" << client.id
                    << " name='" << client.name << "'"
                    << " unexpected pre-message reason=" << msg.reason
                    << " seq=" << msg.seq;
    }
  }
  RemoveInvalidPowerWatcherClientsLocked();
}

zx_status_t BroadcastPowerMessageAndWait(const dmctl_power_msg_t& msg) {
  const bool fatal_reboot = msg.reason == DMCTL_POWER_REASON_FATAL_REBOOT;
  std::unique_lock<std::mutex> fanout_guard(g_power_watcher_fanout_lock,
                                            std::defer_lock);
  if (fatal_reboot) {
    // Do not wait the full normal-notify grace on this lock: the kernel
    // fatal budget is ~1s. try_lock until the caller-supplied deadline.
    zx_time_t lock_deadline = msg.deadline;
    for (;;) {
      if (fanout_guard.try_lock()) {
        break;
      }
      zx_time_t now = zx_clock_get(ZX_CLOCK_MONOTONIC);
      if (lock_deadline != 0 && now >= lock_deadline) {
        return ZX_ERR_TIMED_OUT;
      }
      zx_nanosleep(zx_deadline_after(ZX_MSEC(1)));
    }
  } else {
    fanout_guard.lock();
  }
  g_power_watcher_fanout_in_progress.store(true, std::memory_order_release);
  auto clear_in_progress = fxl::MakeAutoCall([] {
    g_power_watcher_fanout_in_progress.store(false, std::memory_order_release);
  });

  struct FanoutTarget {
    uint32_t id = 0;
    std::string name;
    zx_handle_t wait_handle = ZX_HANDLE_INVALID;
    bool done = false;
    bool peer_closed = false;
  };

  std::vector<FanoutTarget> targets;
  size_t pending = 0;
  zx_status_t completion_status = ZX_OK;
  bool yielded_to_fatal = false;
  zx_time_t start = 0;
  zx_time_t deadline = 0;

  {
    std::lock_guard<std::mutex> guard(g_power_watcher_lock);
    DrainPowerWatcherClientMessagesLocked();
    PruneClosedPowerWatcherClientsLocked();

    start = zx_clock_get(ZX_CLOCK_MONOTONIC);
    deadline = msg.deadline;
    if (deadline == 0) {
      deadline = start + ZX_MSEC(fatal_reboot ? kFatalPowerWatcherFanoutGraceMs
                                               : kPowerWatcherFanoutGraceMs);
    }

    for (auto& client : g_power_watcher_clients) {
      if (fatal_reboot ? !client.fatal_reboot_subscribed : !client.subscribed)
        continue;
      if (!client.channel.is_valid())
        continue;

      zx_status_t status =
          client.channel.write(0, &msg, sizeof(msg), nullptr, 0);
      if (status != ZX_OK) {
        FXL_LOG(INFO) << "power-watcher: drop client id=" << client.id
                      << " name='" << client.name << "'"
                      << " write failed status=" << status;
        client.channel.reset();
        continue;
      }

      FanoutTarget target;
      target.id = client.id;
      target.name = client.name;
      // Channels are not duplicatable. Keep the original handle open until
      // this fanout finishes so wait_many does not see a recycled id.
      target.wait_handle = client.channel.get();
      targets.push_back(std::move(target));
      pending++;
    }
    RemoveInvalidPowerWatcherClientsLocked();
  }

  auto mark_peer_closed = [&](FanoutTarget& target) {
    target.peer_closed = true;
    if (!target.done) {
      target.done = true;
      pending--;
    }
  };

  bool block_next = false;
  while (pending > 0) {
    if (!fatal_reboot &&
        g_fatal_reboot_pending.load(std::memory_order_acquire)) {
      FXL_LOG(INFO) << "power-watcher: normal fanout yielding to fatal reboot";
      yielded_to_fatal = true;
      completion_status = ZX_ERR_CANCELED;
      break;
    }
    zx_time_t now = zx_clock_get(ZX_CLOCK_MONOTONIC);
    if (now >= deadline)
      break;

    // Poll first so every batch is scanned. If nothing is ready, the next
    // pass blocks up to 10ms (capped by the fanout deadline) so an ack in
    // the last slice is observed instead of being lost in nanosleep.
    zx_time_t wait_until = 0;
    if (block_next) {
      wait_until = now + ZX_MSEC(10);
      if (wait_until > deadline)
        wait_until = deadline;
      block_next = false;
    }

    bool progressed = false;
    for (size_t scan = 0; scan < targets.size();) {
      zx_wait_item_t items[ZX_WAIT_MANY_MAX_ITEMS];
      size_t item_to_target[ZX_WAIT_MANY_MAX_ITEMS];
      uint32_t wait_count = 0;

      for (; scan < targets.size() && wait_count < ZX_WAIT_MANY_MAX_ITEMS;
           scan++) {
        if (targets[scan].done ||
            targets[scan].wait_handle == ZX_HANDLE_INVALID)
          continue;
        items[wait_count].handle = targets[scan].wait_handle;
        items[wait_count].waitfor =
            ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED;
        items[wait_count].pending = 0;
        item_to_target[wait_count] = scan;
        wait_count++;
      }
      if (wait_count == 0)
        continue;

      zx_status_t status = zx_object_wait_many(items, wait_count, wait_until);
      wait_until = 0;
      if (status == ZX_ERR_TIMED_OUT)
        continue;
      if (status != ZX_OK) {
        FXL_LOG(WARNING) << "power-watcher: wait clients failed status="
                         << status;
        break;
      }

      for (uint32_t item = 0; item < wait_count; item++) {
        if (items[item].pending == 0)
          continue;
        FanoutTarget& target = targets[item_to_target[item]];
        if (target.done)
          continue;

        const bool readable = items[item].pending & ZX_CHANNEL_READABLE;
        const bool peer_closed = items[item].pending & ZX_CHANNEL_PEER_CLOSED;

        if (readable) {
          for (;;) {
            dmctl_power_msg_t ack = {};
            uint32_t actual = 0;
            status = zx_channel_read(target.wait_handle, 0, &ack, nullptr,
                                     sizeof(ack), 0, &actual, nullptr);
            if (status == ZX_ERR_SHOULD_WAIT)
              break;
            if (status == ZX_ERR_PEER_CLOSED) {
              FXL_LOG(INFO) << "power-watcher: client id=" << target.id
                            << " name='" << target.name << "'"
                            << " closed while reading ack elapsed="
                            << PowerWatcherElapsedMs(start) << " ms";
              mark_peer_closed(target);
              progressed = true;
              break;
            }
            if (status != ZX_OK) {
              FXL_LOG(INFO) << "power-watcher: client id=" << target.id
                            << " name='" << target.name << "'"
                            << " ack read failed status=" << status;
              break;
            }
            if (actual != sizeof(ack)) {
              FXL_LOG(INFO) << "power-watcher: client id=" << target.id
                            << " name='" << target.name << "'"
                            << " bad ack size=" << actual;
              continue;
            }
            if (ack.reason == DMCTL_POWER_REASON_SUBSCRIBE ||
                ack.reason == DMCTL_POWER_REASON_SUBSCRIBE_FATAL_REBOOT) {
              std::lock_guard<std::mutex> guard(g_power_watcher_lock);
              for (auto& client : g_power_watcher_clients) {
                if (client.id != target.id)
                  continue;
                if (ack.reason == DMCTL_POWER_REASON_SUBSCRIBE)
                  client.subscribed = true;
                else
                  client.fatal_reboot_subscribed = true;
                break;
              }
              continue;
            }
            if (ack.reason != msg.reason || ack.seq != msg.seq) {
              FXL_LOG(INFO) << "power-watcher: client id=" << target.id
                            << " name='" << target.name << "'"
                            << " stale ack reason=" << ack.reason
                            << " seq=" << ack.seq
                            << " expected reason=" << msg.reason
                            << " seq=" << msg.seq;
              continue;
            }

            FXL_LOG(INFO) << "power-watcher: client id=" << target.id
                          << " name='" << target.name << "'"
                          << " ack elapsed=" << PowerWatcherElapsedMs(start)
                          << " ms";
            if (ack.status != ZX_OK && completion_status == ZX_OK)
              completion_status = ack.status;
            target.done = true;
            pending--;
            progressed = true;
            break;
          }
        }

        if (target.done) {
          if (peer_closed)
            mark_peer_closed(target);
          continue;
        }
        if (peer_closed) {
          FXL_LOG(INFO) << "power-watcher: client id=" << target.id
                        << " name='" << target.name << "'"
                        << " closed before ack elapsed="
                        << PowerWatcherElapsedMs(start) << " ms";
          mark_peer_closed(target);
          progressed = true;
        }
      }
    }

    if (!progressed)
      block_next = true;
  }

  if (!yielded_to_fatal) {
    for (auto& target : targets) {
      if (target.done)
        continue;
      FXL_LOG(WARNING) << "power-watcher: client id=" << target.id
                       << " name='" << target.name << "'"
                       << " timeout reason=" << msg.reason
                       << " seq=" << msg.seq
                       << " elapsed=" << PowerWatcherElapsedMs(start)
                       << " ms";
      if (completion_status == ZX_OK)
        completion_status = ZX_ERR_TIMED_OUT;
    }
  }

  {
    std::lock_guard<std::mutex> guard(g_power_watcher_lock);
    for (auto& target : targets) {
      if (target.peer_closed)
        ResetPowerWatcherClientByIdLocked(target.id);
    }
    RemoveInvalidPowerWatcherClientsLocked();
  }
  return completion_status;
}

int PowerWatcherThread(void* arg) {
  zx_handle_t chan = (zx_handle_t)(uintptr_t)arg;
  for (;;) {
    zx_signals_t observed = 0;
    zx_status_t status = zx_object_wait_one(
        chan, ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED, ZX_TIME_INFINITE,
        &observed);
    if (status != ZX_OK)
      break;

    bool drained_closed = false;
    for (;;) {
      dmctl_power_msg_t msg = {};
      uint32_t actual = 0;
      status = zx_channel_read(chan, 0, &msg, nullptr, sizeof(msg), 0, &actual,
                               nullptr);
      if (status == ZX_ERR_SHOULD_WAIT)
        break;
      if (status == ZX_ERR_PEER_CLOSED) {
        drained_closed = true;
        break;
      }
      if (status != ZX_OK) {
        FXL_LOG(WARNING) << "power-watcher: dmctl read failed status="
                         << status;
        break;
      }
      if (actual != sizeof(msg)) {
        FXL_LOG(WARNING) << "power-watcher: dmctl bad message size=" << actual;
        continue;
      }
      msg.status = BroadcastPowerMessageAndWait(msg);
      zx_status_t write_status =
          zx_channel_write(chan, 0, &msg, sizeof(msg), nullptr, 0);
      if (write_status != ZX_OK) {
        FXL_LOG(WARNING) << "power-watcher: failed to ack dmctl status="
                         << write_status;
        if (write_status == ZX_ERR_PEER_CLOSED) {
          drained_closed = true;
          break;
        }
      }
    }

    if (drained_closed || (observed & ZX_CHANNEL_PEER_CLOSED))
      break;
  }
  zx_handle_close(chan);
  return 0;
}

int AppmgrDispatcherThread(void* arg) {
  zx_handle_t handle = (zx_handle_t)(uintptr_t)arg;
  for (;;) {
    zx_signals_t observed = 0;
    zx_status_t status = zx_object_wait_one(handle, ZX_APPMGR_EVENT_SIGNAL,
                                             ZX_TIME_INFINITE, &observed);
    if (status != ZX_OK)
      break;

    zx_appmgr_event_t event = 0;
    uint64_t seq = 0;
    zx_time_t deadline = 0;
    status = zx_appmgr_dispatcher_get_event(handle, &event, &seq, &deadline);
    if (status == ZX_ERR_BAD_STATE) {
      // Kernel already retired this generation (timeout path).
      continue;
    }
    if (status != ZX_OK) {
      FXL_LOG(WARNING) << "appmgr dispatcher: get event failed: " << status;
      zx_nanosleep(zx_deadline_after(ZX_MSEC(10)));
      continue;
    }

    zx_status_t completion_status = ZX_ERR_NOT_SUPPORTED;
    if (event == ZX_APPMGR_EVENT_FATAL_REBOOT) {
      static constexpr char kFatalEventMarker[] = "appmgr: fatal reboot event\n";
      zx_debug_write(kFatalEventMarker, sizeof(kFatalEventMarker) - 1);
      g_fatal_reboot_pending.store(true, std::memory_order_release);
      dmctl_power_msg_t msg = {};
      msg.reason = DMCTL_POWER_REASON_FATAL_REBOOT;
      msg.seq = NextFatalRebootPowerWatcherSeq();
      zx_time_t now = zx_clock_get(ZX_CLOCK_MONOTONIC);
      if (deadline <= now || deadline - now <= kFatalRebootCompletionReserve) {
        completion_status = ZX_ERR_TIMED_OUT;
      } else {
        // Leave time for the appmgr-to-kernel completion syscall after all
        // watcher callbacks have returned.
        msg.deadline = deadline - kFatalRebootCompletionReserve;
        completion_status = BroadcastPowerMessageAndWait(msg);
      }
      g_fatal_reboot_pending.store(false, std::memory_order_release);
      static constexpr char kFatalCompleteMarker[] = "appmgr: fatal reboot complete\n";
      zx_debug_write(kFatalCompleteMarker, sizeof(kFatalCompleteMarker) - 1);
    }

    status = zx_appmgr_dispatcher_complete(handle, seq, completion_status);
    if (status != ZX_OK) {
      FXL_LOG(WARNING) << "appmgr dispatcher: complete failed: " << status;
    }
  }
  zx_handle_close(handle);
  return 0;
}

void InitAppmgrDispatcherInternal() {
  zx_handle_t handle = zx_get_startup_handle(ZX_APPMGR_DISPATCHER_STARTUP_HANDLE);
  if (handle == ZX_HANDLE_INVALID)
    return;

  thrd_t thread;
  if (thrd_create(&thread, AppmgrDispatcherThread, (void*)(uintptr_t)handle) != thrd_success) {
    FXL_LOG(WARNING) << "appmgr dispatcher: failed to start event thread";
    zx_handle_close(handle);
    return;
  }
  thrd_detach(thread);

  zx_status_t status = zx_appmgr_dispatcher_set_ready(handle);
  if (status != ZX_OK) {
    FXL_LOG(WARNING) << "appmgr dispatcher: failed to set ready: " << status;
  }
}

void InitPowerWatcherFanout() {
  zx_handle_t chan = ZX_HANDLE_INVALID;
  zx_status_t status = RegisterPowerWatcherAt(kPowerWatcherDev, &chan);
  if (status != ZX_OK) {
    FXL_LOG(WARNING) << "power-watcher: appmgr registration failed: "
                     << status;
    return;
  }

  dmctl_power_msg_t subscribe = {};
  subscribe.reason = DMCTL_POWER_REASON_SUBSCRIBE;
  status = zx_channel_write(chan, 0, &subscribe, sizeof(subscribe), nullptr, 0);
  if (status != ZX_OK) {
    zx_handle_close(chan);
    FXL_LOG(WARNING) << "power-watcher: appmgr normal-power subscription failed: "
                     << status;
    return;
  }

  thrd_t thread;
  if (thrd_create(&thread, PowerWatcherThread,
                  (void*)(uintptr_t)chan) != thrd_success) {
    zx_handle_close(chan);
    FXL_LOG(WARNING) << "power-watcher: failed to start appmgr fanout";
    return;
  }
  thrd_detach(thread);
  g_power_watcher_registered = true;
}

bool EnsurePowerWatcherFanout() {
  std::lock_guard<std::mutex> guard(g_power_watcher_init_lock);
  if (!g_power_watcher_registered)
    InitPowerWatcherFanout();
  return g_power_watcher_registered;
}

int PowerWatcherFanoutRetryThread(void*) {
  constexpr zx_duration_t kDelay = ZX_MSEC(200);
  int attempts = 0;
  while (!EnsurePowerWatcherFanout()) {
    attempts++;
    if (attempts == 1 || (attempts % 25) == 0) {
      FXL_LOG(WARNING) << "power-watcher: waiting for " << kPowerWatcherDev
                       << " (attempt " << attempts << ")";
    }
    zx_nanosleep(zx_deadline_after(kDelay));
  }
  FXL_LOG(INFO) << "power-watcher: appmgr fanout registered after "
                << attempts + 1 << " attempt(s)";
  return 0;
}

void StartPowerWatcherFanoutRetry() {
  if (!PowerWatcherEnabled())
    return;
  if (EnsurePowerWatcherFanout())
    return;
  thrd_t thread;
  if (thrd_create(&thread, PowerWatcherFanoutRetryThread, nullptr) !=
      thrd_success) {
    FXL_LOG(WARNING) << "power-watcher: failed to start registration retry";
    return;
  }
  thrd_detach(thread);
}

// Injected only for CreateProcess(). Runner StartApplication() does not call
// this; those components must open /dev/misc/power-watcher from the sandbox.
void PushPowerWatcherHandle(const std::string& name,
                            std::vector<uint32_t>* ids,
                            std::vector<zx_handle_t>* handles) {
  if (!PowerWatcherEnabled())
    return;

  zx::channel appmgr_end;
  zx::channel app_end;
  if (zx::channel::create(0, &appmgr_end, &app_end) != ZX_OK) {
    EnsurePowerWatcherFanout();
    return;
  }

  {
    std::lock_guard<std::mutex> guard(g_power_watcher_lock);
    if (!g_power_watcher_fanout_in_progress.load(std::memory_order_acquire))
      PruneClosedPowerWatcherClientsLocked();
    PowerWatcherClient client;
    client.id = g_power_watcher_next_client_id++;
    if (g_power_watcher_next_client_id == 0)
      g_power_watcher_next_client_id = 1;
    client.name = name;
    client.channel = std::move(appmgr_end);
    g_power_watcher_clients.push_back(std::move(client));
  }

  ids->push_back(DMCTL_POWER_WATCHER_STARTUP_HANDLE);
  handles->push_back(app_end.release());
  EnsurePowerWatcherFanout();
}
#endif

std::string GetLabelFromURL(const std::string& url) {
  size_t last_slash = url.rfind('/');
  if (last_slash == std::string::npos || last_slash + 1 == url.length())
    return url;
  return url.substr(last_slash + 1);
}

void PushFileDescriptor(component::FileDescriptorPtr fd,
                        int new_fd,
                        std::vector<uint32_t>* ids,
                        std::vector<zx_handle_t>* handles) {
  if (!fd)
    return;
  if (fd->type0) {
    ids->push_back(PA_HND(PA_HND_TYPE(fd->type0), new_fd));
    handles->push_back(fd->handle0.release());
  }
  if (fd->type1) {
    ids->push_back(PA_HND(PA_HND_TYPE(fd->type1), new_fd));
    handles->push_back(fd->handle1.release());
  }
  if (fd->type2) {
    ids->push_back(PA_HND(PA_HND_TYPE(fd->type2), new_fd));
    handles->push_back(fd->handle2.release());
  }
}

#ifdef __Nebula__

static OtrpVfsProxy otrp_vfs_proxy;
static zx_handle_t otrp_root_channel = ZX_HANDLE_INVALID;
static bool otrp_vfs_proxy_init = false;

bool need_svc(const char* url) {

  if (is_trusty_app(url)) {
    // trusty app can see "svc" folder, but use "white list services".
    return true;
  }

  if (is_loader(url) || is_gnapp_loader(url) ||
      strcmp(url, "file://sysmgr") == 0 ||
      strcmp(url, "file://uos") == 0 ||
      strcmp(url, "file://sos") == 0 ||
      strcmp(url, "file://netstack") == 0 ||
      strcmp(url, "file://trace_manager") == 0 ||
      strcmp(url, "file://ktrace_provider") == 0 ||
      strcmp(url, "file://features") == 0 ||
      strcmp(url, "file:///system/bin/lvgl_v9") == 0 ||
      strcmp(url, "file://guest_manager") == 0 ||
      strcmp(url, "file://nbl_activity_lifecycle_srv") == 0)
    return true;

#if OTG_VENUS_CI
  // The SDT Key Manager, which sysmgr starts in the venus-ci image only, so
  // that it reaches HostVsockEndpoint.
  if (strcmp(url, "file://key_manager") == 0)
    return true;
#endif
  return false;
}

static bool is_secmgr(const char* url) {
  return strcmp(url, "heeta://system/bin/nbl_secmgr_srv") == 0;
}
#endif

#ifdef __Nebula__
zx::process CreateProcess(JobHolder *holder,
                          fsl::SizedVmo data,
                          const std::string& argv0,
                          ApplicationLaunchInfo launch_info,
                          zx::channel loader_service,
                          fdio_flat_namespace_t* flat,
                          ApplicationPackage* package,
                          int *rc) {
#else
zx::process CreateProcess(const zx::job& job,
                          fsl::SizedVmo data,
                          const std::string& argv0,
                          ApplicationLaunchInfo launch_info,
                          zx::channel loader_service,
                          fdio_flat_namespace_t* flat) {
#endif
  if (!data)
    return zx::process();

  std::string label = GetLabelFromURL(launch_info.url);
  std::vector<const char*> argv = GetArgv(argv0, launch_info);

  std::vector<uint32_t> ids;
  std::vector<zx_handle_t> handles;

  zx::channel directory_request = std::move(launch_info.directory_request);
  if (directory_request) {
    ids.push_back(PA_DIRECTORY_REQUEST);
    handles.push_back(directory_request.release());
  }

  if (launch_info.ta_session_request.is_valid()) {
    ids.push_back(PA_HND(PA_USER0, 0));
    handles.push_back(launch_info.ta_session_request.release());
  }

  PushFileDescriptor(std::move(launch_info.out), STDOUT_FILENO, &ids,
                     &handles);
  PushFileDescriptor(std::move(launch_info.err), STDERR_FILENO, &ids,
                     &handles);

  for (size_t i = 0; i < flat->count; ++i) {
    ids.push_back(flat->type[i]);
    handles.push_back(flat->handle[i]);
  }

  data.vmo().set_property(ZX_PROP_NAME, label.data(), label.size());

#ifdef __Nebula__
  uint32_t heap_size = NBL_APP_DEFAULT_HEAP_SIZE;
  uuid_t uuid;
  bool flg_restart  = package->trusty_flags & NEBULA_APP_FLAGS_RESTART_ON_EXIT;
  bool flg_create_process = package->trusty_flags & NEBULA_APP_FLAGS_NEW_PROCESS;
  bool flg_call_trusty_api = package->trusty_flags & NEBULA_APP_FLAGS_CALL_TRUSTY_API;
  zx::job *child_job = nullptr;
  uint32_t *mmios = nullptr;

  if (is_trusty_app(launch_info.url->c_str())) {
    memset(&uuid, 0, sizeof(uuid_t));
    get_trusty_app_uuid(package, &uuid);
  }
#endif

  // TODO(abarth): We probably shouldn't pass environ, but currently this
  // is very useful as a way to tell the loader in the child process to
  // print out load addresses so we can understand crashes.
  launchpad_t* lp = nullptr;
#ifdef __Nebula__
  if (is_trusty_app(launch_info.url->c_str())) {
    if (flg_restart || is_secmgr(launch_info.url->c_str())) {
      child_job = holder->create_job_service(flg_create_process, flg_call_trusty_api);
    } else {
      child_job = holder->create_job_one_shot(flg_create_process, flg_call_trusty_api);
    }
    launchpad_create(child_job->get(), label.c_str(), &lp);
  } else {
    launchpad_create(holder->job().get(), label.c_str(), &lp);
  }

  if (is_secmgr(launch_info.url->c_str())) {
    zx_status_t status = ZX_OK;
    zx_handle_t secmgr_chans[2];
    if (otrp_root_channel == ZX_HANDLE_INVALID) {
      otrp_root_channel = zx_get_startup_handle(PA_HND(PA_USER0, 0));
    }
    zx_channel_create(0, &secmgr_chans[0], &secmgr_chans[1]);
    if (!otrp_vfs_proxy_init) {
      status = otrp_vfs_proxy.Init(otrp_root_channel, secmgr_chans[0]);
      if (status == ZX_OK) {
        otrp_vfs_proxy_init = true;
      }
    } else {
      otrp_vfs_proxy.ResetSecmgrRequestChannel(secmgr_chans[0]);
    }
    if (status == ZX_OK) {
      ids.push_back(PA_HND(PA_USER1, 0));
      handles.push_back(secmgr_chans[1]);
    }
  }
#else
  launchpad_create(job.get(), label.c_str(), &lp);
#endif


  launchpad_clone(lp, LP_CLONE_ENVIRON);
  launchpad_clone_fd(lp, STDIN_FILENO, STDIN_FILENO);
  if (!launch_info.out)
    launchpad_clone_fd(lp, STDOUT_FILENO, STDOUT_FILENO);
  if (!launch_info.err)
    launchpad_clone_fd(lp, STDERR_FILENO, STDERR_FILENO);
  if (loader_service)
    launchpad_use_loader_service(lp, loader_service.release());
  launchpad_set_args(lp, argv.size(), argv.data());
  launchpad_set_nametable(lp, flat->count, flat->path);
#ifdef __Nebula__
  PushPowerWatcherHandle(label, &ids, &handles);
  PushPmServiceHandle(label, &ids, &handles);
#endif
  launchpad_add_handles(lp, handles.size(), handles.data(), ids.data());
  launchpad_load_from_vmo(lp, data.vmo().release());

#ifdef __Nebula__
  if (is_trusty_app(launch_info.url->c_str())) {
    auto cleanup = fxl::MakeAutoCall([&]() {
      launchpad_destroy(lp);
      delete child_job;
      delete[] mmios;
    });

    uint32_t mmio_size = 0;
    if (package->mmio_infos) {
      const std::vector<uint32_t>& mmio_infos = package->mmio_infos;
      mmio_size = mmio_infos.size();
      if (mmio_size) {
        mmios = new uint32_t[mmio_size];
        for (uint32_t i = 0; (i + 2) < mmio_size; i += 3) {
          mmios[i] = mmio_infos[i];
          mmios[i + 1] = mmio_infos[i + 1];
          mmios[i + 2] = mmio_infos[i + 2];
          if (!trusty_mem_map_check(&uuid, mmio_infos[i + 1],
                                    mmio_infos[i + 2])) {
            *rc = ZX_ERR_INVALID_ARGS;
            return zx::process();
          }
        }
      }
    }

    zx_handle_t heap_vmo = ZX_HANDLE_INVALID;
    if (!launch_info.ion_heap_args.is_null()) {
      heap_vmo =
          create_ion_heap_vmo(launch_info.url, launch_info.ion_heap_args.get());
    } else {
      if (package->heap_size > 0) {
        heap_size = package->heap_size;
      }
      heap_vmo = create_heap_vmo(heap_size);
    }
    if (heap_vmo == ZX_HANDLE_INVALID) {
      FXL_LOG(ERROR) << "Cannot create application's heap vmo.";
      *rc = ZX_ERR_NO_RESOURCES;
      return zx::process();
    }
    launchpad_add_handle(lp, heap_vmo, PA_HND(PA_USER2, 0));

    zx_handle_t process = launchpad_get_process_handle(lp);
    zx_status_t trusty_status = zx_trusty_set_config(
        process, &uuid, sizeof(uuid_t), mmios, mmio_size, package->irq);
    if (trusty_status != ZX_OK) {
      FXL_LOG(ERROR) << "Cannot set application's trusty config.";
      *rc = ZX_ERR_INVALID_ARGS;
      return zx::process();
    }

    cleanup.cancel();
    enable_trusty_irq(process);

    // Job object should be deleted, because the job is duplicated and
    // transferred into child process. If not, kill job or sub process of job,
    // the job will not be deleted, because ref count > 0.
    delete child_job;
    delete[] mmios;
  }
#endif

  zx_handle_t proc;
  const char* errmsg;
  zx_handle_t status = launchpad_go(lp, &proc, &errmsg);
  if (status != ZX_OK) {
#ifdef __Nebula__
    *rc = ZX_ERR_WRONG_TYPE;
#endif
    FXL_LOG(ERROR) << "Cannot run executable " << label << " due to error "
                   << status << " (" << zx_status_get_string(status)
                   << "): " << errmsg;
    return zx::process();
  }
  return zx::process(proc);
}

LaunchType Classify(const zx::vmo& data, std::string* runner) {
  if (!data)
    return LaunchType::kProcess;
  std::string magic(archive::kMagicLength, '\0');
  zx_status_t status = data.read(&magic[0], 0, magic.length());
  if (status != ZX_OK)
    return LaunchType::kProcess;
  if (memcmp(magic.data(), &archive::kMagic, sizeof(archive::kMagic)) == 0)
    return LaunchType::kArchive;
  return LaunchType::kProcess;
}

struct ExportedDirChannels {
  // The client side of the channel serving connected application's exported
  // dir.
  zx::channel exported_dir;

  // The server side of our client's |ApplicationLaunchInfo.directory_request|.
  zx::channel client_request;
};

ExportedDirChannels BindDirectory(ApplicationLaunchInfo* launch_info) {
  zx::channel exported_dir_server, exported_dir_client;
  zx_status_t status =
      zx::channel::create(0u, &exported_dir_server, &exported_dir_client);
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "Failed to create channel for service directory: status="
                   << status;
    return {zx::channel(), zx::channel()};
  }

  auto client_request = std::move(launch_info->directory_request);
  launch_info->directory_request = std::move(exported_dir_server);
  return {std::move(exported_dir_client), std::move(client_request)};
}

}  // namespace

#ifdef __Nebula__
void InitAppmgrDispatcher() {
  InitAppmgrDispatcherInternal();
  StartPowerWatcherFanoutRetry();
}
#endif

uint32_t JobHolder::next_numbered_label_ = 1u;

zx::job* JobHolder::create_job_one_shot(bool flg_create_process,
                                        bool flg_call_trusty_api) {
  zx::job sub_job;  // freed in end of function.
  zx::job* limited_sub_job = new zx::job();
  FXL_CHECK(zx::job::create(job_child_one_shot_.get(), 0u, &sub_job) == ZX_OK);
  FXL_CHECK(sub_job.duplicate(kChildJobRights, limited_sub_job) == ZX_OK);

  set_job_policy(&sub_job, flg_create_process,
                        flg_call_trusty_api);
  return limited_sub_job;
}

zx::job* JobHolder::create_job_service(bool flg_create_process,
                                       bool flg_call_trusty_api) {
  zx::job sub_job;  // freed in end of function.
  zx::job* limited_sub_job = new zx::job();
  FXL_CHECK(zx::job::create(job_child_service_.get(), 0u, &sub_job) == ZX_OK);
  FXL_CHECK(sub_job.duplicate(kChildJobRights, limited_sub_job) == ZX_OK);

  set_job_policy(&sub_job, flg_create_process,
                        flg_call_trusty_api);
  return limited_sub_job;
}

zx::job* JobHolder::set_job_policy(zx::job* job,
                                   bool flg_create_process,
                                   bool flg_call_trusty_api) {
  if (!flg_create_process) {
    zx_policy_basic_t policy[] = {
        {ZX_POL_NEW_PROCESS, ZX_POL_ACTION_DENY},
    };
    zx_job_set_policy(job->get(), ZX_JOB_POL_ABSOLUTE, ZX_JOB_POL_BASIC,
                      policy, countof(policy));
  }

  if (!flg_call_trusty_api) {
    zx_policy_basic_t policy[] = {
        {ZX_POL_CALL_TRUSTY_API, ZX_POL_ACTION_DENY},
    };
    zx_job_set_policy(job->get(), ZX_JOB_POL_ABSOLUTE, ZX_JOB_POL_BASIC,
                      policy, countof(policy));
  }

  return job;
}

JobHolder::JobHolder(JobHolder* parent,
                     zx::channel host_directory,
                     fidl::StringPtr label)
    : parent_(parent),
      default_namespace_(
          fxl::MakeRefCounted<ApplicationNamespace>(nullptr, this, false, ::std::vector<::std::string>(), nullptr)),
      info_dir_(fbl::AdoptRef(new fs::PseudoDir())),
      info_vfs_(async_get_default()) {
  // parent_ is null if this is the root application environment. if so, we
  // derive from the application manager's job.
  zx_handle_t parent_job =
      parent_ != nullptr ? parent_->job_.get() : zx_job_default();
  FXL_CHECK(zx::job::create(parent_job, 0u, &job_) == ZX_OK);

#ifdef __Nebula__
  if (label == "sys") {
    zx_policy_basic_t policy[] = {
        {ZX_POL_TRUSTY, ZX_POL_ACTION_DENY},
    };
    zx_policy_basic_t policy2[] = {
        {ZX_POL_NEW_PROCESS, ZX_POL_ACTION_DENY},
    };
    zx_job_set_policy(job_.get(), ZX_JOB_POL_ABSOLUTE, ZX_JOB_POL_BASIC, policy,
                      countof(policy));

    FXL_CHECK(zx::job::create(job_.get(), 0u, &job_for_child_normal_) == ZX_OK);
    FXL_CHECK(job_for_child_normal_.duplicate(kChildJobRights,
                                              &job_for_child_) == ZX_OK);

    fsl::SetObjectName(job_for_child_normal_.get(), "nbl-inner");
    zx_job_set_policy(job_for_child_normal_.get(), ZX_JOB_POL_ABSOLUTE,
                      ZX_JOB_POL_BASIC, policy2, countof(policy2));
  } else {
    FXL_CHECK(job_.duplicate(kChildJobRights, &job_for_child_) == ZX_OK);
  }
#else
  FXL_CHECK(job_.duplicate(kChildJobRights, &job_for_child_) == ZX_OK);
#endif

  if (label->size() == 0)
    label_ = fxl::StringPrintf(kNumberedLabelFormat, next_numbered_label_++);
  else
    label_ = label.get().substr(0, component::kLabelMaxLength);

  fsl::SetObjectName(job_.get(), label_);

#ifdef __Nebula__
  if (label == "sys") {
    // Use parent job to create service and one-shot job.
    FXL_CHECK(zx::job::create(job_.get(), 0u, &job_service_) == ZX_OK);
    FXL_CHECK(job_service_.duplicate(kChildJobRights, &job_child_service_) ==
              ZX_OK);
    FXL_CHECK(zx::job::create(job_.get(), 0u, &job_one_shot_) == ZX_OK);
    FXL_CHECK(job_one_shot_.duplicate(kChildJobRights, &job_child_one_shot_) ==
              ZX_OK);

    fsl::SetObjectName(job_one_shot_.get(), "nbl-one-shot");
    fsl::SetObjectName(job_service_.get(), "nbl-service");

    trusty_add_mmio_check();
  }
#endif


  default_namespace_->services().set_backing_dir(std::move(host_directory));

  ServiceProviderPtr service_provider;
  default_namespace_->services().AddBinding(service_provider.NewRequest());
  loader_ = ConnectToService<ApplicationLoader>(service_provider.get());
}

JobHolder::~JobHolder() {
  job_.kill();
#ifdef __Nebula__
  job_for_child_normal_.kill();
  job_one_shot_.kill();
  job_service_.kill();
#endif
}

zx::channel JobHolder::OpenRootInfoDir() {
  JobHolder* root_job_holder = this;
  while (root_job_holder->parent() != nullptr) {
    root_job_holder = root_job_holder->parent();
  }

  zx::channel h1, h2;
  if (zx::channel::create(0, &h1, &h2) < 0) {
    return zx::channel();
  }

  if (info_vfs_.ServeDirectory(root_job_holder->info_dir(), std::move(h1)) !=
      ZX_OK) {
    return zx::channel();
  }
  return h2;
}

void JobHolder::CreateNestedJob(
    zx::channel host_directory,
    fidl::InterfaceRequest<ApplicationEnvironment> environment,
    fidl::InterfaceRequest<ApplicationEnvironmentController> controller_request,
    fidl::StringPtr label) {
  auto controller = std::make_unique<ApplicationEnvironmentControllerImpl>(
      std::move(controller_request),
      std::make_unique<JobHolder>(this, std::move(host_directory), label));
  JobHolder* child = controller->job_holder();
  child->AddBinding(std::move(environment));
  info_dir_->AddEntry(child->label(), child->info_dir());
  children_.emplace(child, std::move(controller));

  PublishServicesForFirstNestedEnvironment(
      &child->default_namespace_->services());
}

void JobHolder::CreateApplication(
    ApplicationLaunchInfo launch_info,
    fidl::InterfaceRequest<ApplicationController> controller) {
  if (launch_info.url.get().empty()) {
    FXL_LOG(ERROR) << "Cannot create application because launch_info contains"
                      " an empty url";
    return;
  }
  std::string canon_url = CanonicalizeURL(launch_info.url);
  if (canon_url.empty()) {
    FXL_LOG(ERROR) << "Cannot run " << launch_info.url
                   << " because the url could not be canonicalized";
    return;
  }
  launch_info.url = canon_url;

  // launch_info is moved before LoadApplication() gets at its first argument.
  fidl::StringPtr url = launch_info.url;
  loader_->LoadApplication(
      url, fxl::MakeCopyable([this, launch_info = std::move(launch_info),
                              controller = std::move(controller)](
                                 ApplicationPackagePtr package) mutable {
        if (package) {
#ifdef __Nebula__
           // all trusty app can see "svc" folder, but use "white list services".
           const char* url = launch_info.url->c_str();
           bool has_whitelist_service = is_trusty_app(url);

           ::std::vector<::std::string> whitelist_services;
           if (has_whitelist_service) {
             bool need_tui = package->trusty_flags & NEBULA_APP_FLAGS_TUI;
             // If not find, it's false.
             if (need_tui) {
               whitelist_services.push_back(
                   ::std::string("droid.ActivityConnection"));
             }

             whitelist_services.push_back(std::string("nbl_services.rpc"));
             whitelist_services.push_back(
              ::std::string("utrace_link.TraceService"));


#ifdef ENABLE_TRACER
          whitelist_services.push_back(
              ::std::string("trace_link.Registry"));
#endif
           }

           fxl::RefPtr<ApplicationNamespace> application_namespace =
               fxl::MakeRefCounted<ApplicationNamespace>(
                   default_namespace_, this, has_whitelist_service,
                   whitelist_services, std::move(launch_info.additional_services));
#else
           fxl::RefPtr<ApplicationNamespace> application_namespace =
               default_namespace_;
           if (launch_info.additional_services) {
             application_namespace = fxl::MakeRefCounted<ApplicationNamespace>(
                 default_namespace_, this,
                 std::move(launch_info.additional_services));
           }
#endif // __Nebula__
#ifdef __Nebula__
          if (package->err < 0) {
            GenNblAppToSendLaunchResponse(std::move(controller), package->err);
            return;
          }
#endif
          if (package->data) {
            std::string runner;
            LaunchType type = Classify(package->data->vmo, &runner);
            switch (type) {
              case LaunchType::kProcess:
                CreateApplicationWithProcess(
                    std::move(package), std::move(launch_info),
                    std::move(controller), std::move(application_namespace));
                break;
              case LaunchType::kArchive:
                CreateApplicationFromPackage(
                    std::move(package), std::move(launch_info),
                    std::move(controller), std::move(application_namespace));
                break;
            }
          } else if (package->directory) {
            CreateApplicationFromPackage(
                std::move(package), std::move(launch_info),
                std::move(controller), std::move(application_namespace));
          }
        }
#ifdef __Nebula__
        else {
          GenNblAppToSendLaunchResponse(std::move(controller), ZX_ERR_IO);
        }
#endif
      }));
}

std::unique_ptr<ApplicationEnvironmentControllerImpl> JobHolder::ExtractChild(
    JobHolder* child) {
  auto it = children_.find(child);
  if (it == children_.end()) {
    return nullptr;
  }
  auto controller = std::move(it->second);
  info_dir_->RemoveEntry(child->label());
  children_.erase(it);
  return controller;
}

std::unique_ptr<ApplicationControllerImpl> JobHolder::ExtractApplication(
    ApplicationControllerImpl* controller) {
  auto it = applications_.find(controller);
  if (it == applications_.end()) {
    return nullptr;
  }
  auto application = std::move(it->second);
  info_dir_->RemoveEntry(application->label());
  applications_.erase(it);
  return application;
}

#ifdef __Nebula__
std::unique_ptr<NblApplicationControllerImpl>
JobHolder::RemoveNblApplication(NblApplicationControllerImpl* controller) {
  auto it = nbl_applications_.find(controller);
  if (it == nbl_applications_.end()) {
    return nullptr;
  }
  auto application = std::move(it->second);
  nbl_applications_.erase(it);
  return application;
}

void JobHolder::GenNblAppToSendLaunchResponse(
    fidl::InterfaceRequest<ApplicationController> controller,
    int launch_res) {
  auto application = std::make_unique<NblApplicationControllerImpl>(
      std::move(controller), this, launch_res);
  NblApplicationControllerImpl* key = application.get();
  nbl_applications_.emplace(key, std::move(application));
}
#endif

void JobHolder::AddBinding(
    fidl::InterfaceRequest<ApplicationEnvironment> environment) {
  default_namespace_->AddBinding(std::move(environment));
}

void JobHolder::CreateApplicationWithProcess(
    ApplicationPackagePtr package,
    ApplicationLaunchInfo launch_info,
    fidl::InterfaceRequest<ApplicationController> controller,
    fxl::RefPtr<ApplicationNamespace> application_namespace) {
  NamespaceBuilder builder;
#if __Nebula__
  if (need_svc(launch_info.url->c_str())) {
    zx::channel svc = application_namespace->services().OpenAsDirectory();
    if (!svc)
      return;
    builder.AddServices(std::move(svc));
  }
#endif

  // Add the custom namespace.
  // Note that this must be the last |builder| step adding entries to the
  // namespace so that we can filter out entries already added in previous
  // steps.
  // HACK(alhaad): We add deprecated default directories after this.
  builder.AddFlatNamespace(std::move(launch_info.flat_namespace));
  // TODO(abarth): Remove this call to AddDeprecatedDefaultDirectories once
  // every application has a proper sandbox configuration.
  builder.AddDeprecatedDefaultDirectories();

#ifdef __Nebula__
  if (is_gnapp_loader(launch_info.url->c_str())) {
    builder.AddBootDirectory();
  }
  if (is_secmgr(launch_info.url->c_str())) {
    // For secmgr to notify devmgr via dmctl when new drivers installed in vfs.
    const std::string kMiscDev = "/dev/misc";
    fxl::UniqueFD dir(open(kMiscDev.c_str(), O_DIRECTORY | O_RDWR));
    FXL_CHECK(dir.is_valid());
    zx::channel handle = fsl::CloneChannelFromFileDescriptor(dir.get());
    FXL_CHECK(handle.is_valid());
    builder.AddDirectoryIfNotPresent(kMiscDev, std::move(handle));
  }
#endif

  fsl::SizedVmo executable;
  if (!fsl::SizedVmo::FromTransport(std::move(*package->data), &executable))
    return;

  const std::string url = launch_info.url;  // Keep a copy before moving it.
  auto channels = BindDirectory(&launch_info);

#ifdef __Nebula__
  int rc = ZX_OK;
  zx::process process =
      CreateProcess(this, std::move(executable), url, std::move(launch_info),
                    zx::channel(), builder.Build(), package.get(), &rc);
#else
  zx::process process = CreateProcess(job_for_child_, std::move(executable), url,
                            std::move(launch_info), zx::channel(),
                            builder.Build());
#endif

  if (process) {
    auto application = std::make_unique<ApplicationControllerImpl>(
        std::move(controller), this, nullptr, std::move(process), url,
        GetLabelFromURL(url), std::move(application_namespace),
        ExportedDirType::kPublicDebugCtrlLayout,
        std::move(channels.exported_dir), std::move(channels.client_request));
    ApplicationControllerImpl* key = application.get();
    info_dir_->AddEntry(application->label(), application->info_dir());
    applications_.emplace(key, std::move(application));
  }
#ifdef __Nebula__
  if (rc != ZX_OK) {
    GenNblAppToSendLaunchResponse(std::move(controller), rc);
  }
#endif
}

void JobHolder::CreateApplicationFromPackage(
    ApplicationPackagePtr package,
    ApplicationLaunchInfo launch_info,
    fidl::InterfaceRequest<ApplicationController> controller,
    fxl::RefPtr<ApplicationNamespace> application_namespace) {
  zx::channel pkg;
  std::unique_ptr<archive::FileSystem> pkg_fs;
#if OTG_VENUS_CI
  std::string cmx_data;
  std::string cmx_path = CmxMetadata::GetCmxPath(package->resolved_url.get());
#endif
  std::string sandbox_data;
  std::string runtime_data;
  ExportedDirType exported_dir_layout(ExportedDirType::kPublicDebugCtrlLayout);
  fsl::SizedVmo app_data;
  zx::channel loader_service;

  if (package->data) {
    pkg_fs =
        std::make_unique<archive::FileSystem>(std::move(package->data->vmo));
    pkg = pkg_fs->OpenAsDirectory();
#if OTG_VENUS_CI
    pkg_fs->GetFileAsString(cmx_path, &cmx_data);
#endif
    pkg_fs->GetFileAsString(kSandboxPath, &sandbox_data);
    if (!pkg_fs->GetFileAsString(kRuntimePath, &runtime_data))
      app_data = pkg_fs->GetFileAsVMO(kAppPath);
    exported_dir_layout = pkg_fs->IsFile(kLegacyFlatExportedDirPath)
                              ? ExportedDirType::kLegacyFlatLayout
                              : ExportedDirType::kPublicDebugCtrlLayout;
  } else if (package->directory) {
    fxl::UniqueFD fd =
        fsl::OpenChannelAsFileDescriptor(std::move(package->directory));
#if OTG_VENUS_CI
    if (!cmx_path.empty())
      files::ReadFileToStringAt(fd.get(), cmx_path, &cmx_data);
#endif
    files::ReadFileToStringAt(fd.get(), kSandboxPath, &sandbox_data);
    if (!files::ReadFileToStringAt(fd.get(), kRuntimePath, &runtime_data))
      VmoFromFilenameAt(fd.get(), kAppPath, &app_data);
    exported_dir_layout = files::IsFileAt(fd.get(), kLegacyFlatExportedDirPath)
                              ? ExportedDirType::kLegacyFlatLayout
                              : ExportedDirType::kPublicDebugCtrlLayout;
    // TODO(abarth): We shouldn't need to clone the channel here. Instead, we
    // should be able to tear down the file descriptor in a way that gives us
    // the channel back.
    pkg = fsl::CloneChannelFromFileDescriptor(fd.get());
    if (DynamicLibraryLoader::Start(std::move(fd), &loader_service) != ZX_OK)
      return;
  }
  if (!pkg)
    return;

  // Note that |builder| is only used in the else block below. It is left here
  // because we would like to use it everywhere once US-313 is fixed.
  NamespaceBuilder builder;
  builder.AddPackage(std::move(pkg));

#ifdef __Nebula__
  if (need_svc(launch_info.url->c_str())) {
    zx::channel svc = application_namespace->services().OpenAsDirectory();
    if (!svc)
      return;
    builder.AddServices(std::move(svc));
  }
#endif

#if OTG_VENUS_CI
  if (!sandbox_data.empty() || !cmx_data.empty()) {
    SandboxMetadata sandbox;
    if (!VenusCiParseSandbox(&sandbox, sandbox_data, cmx_data)) {
#else
  if (!sandbox_data.empty()) {
    SandboxMetadata sandbox;
    if (!sandbox.Parse(sandbox_data)) {
#endif
      FXL_LOG(ERROR) << "Failed to parse sandbox metadata for "
                     << launch_info.url;
      return;
    }

    // If an app has the "shell" feature, then we use the libraries from the
    // system rather than from the package because programs spawned from the
    // shell will need the system-provided libraries to run.
    if (sandbox.HasFeature("shell"))
      loader_service.reset();

    builder.AddSandbox(sandbox, [this] { return OpenRootInfoDir(); });
  }

  // Add the custom namespace.
  // Note that this must be the last |builder| step adding entries to the
  // namespace so that we can filter out entries already added in previous
  // steps.
  builder.AddFlatNamespace(std::move(launch_info.flat_namespace));

  const std::string url = launch_info.url;  // Keep a copy before moving it.
  if (app_data) {
    auto channels = BindDirectory(&launch_info);

#ifdef __Nebula__
    int rc = ZX_OK;
    zx::process process = CreateProcess(
        this, std::move(app_data), kAppArv0, std::move(launch_info),
        std::move(loader_service), builder.Build(), package.get(), &rc);
#else
    zx::process process = CreateProcess(
        job_for_child_, std::move(app_data), kAppArv0, std::move(launch_info),
        std::move(loader_service), builder.Build());
#endif
    if (process) {
      auto application = std::make_unique<ApplicationControllerImpl>(
          std::move(controller), this, std::move(pkg_fs), std::move(process),
          url, GetLabelFromURL(url), std::move(application_namespace),
          exported_dir_layout, std::move(channels.exported_dir),
          std::move(channels.client_request));
      ApplicationControllerImpl* key = application.get();
      info_dir_->AddEntry(application->label(), application->info_dir());
      applications_.emplace(key, std::move(application));
    }
#ifdef __Nebula__
    GenNblAppToSendLaunchResponse(std::move(controller), rc);
#endif
  } else {
    RuntimeMetadata runtime;
    if (!runtime.Parse(runtime_data)) {
      FXL_LOG(ERROR) << "Failed to parse runtime metadata for "
                     << launch_info.url;
      return;
    }

    ApplicationPackage inner_package;
    inner_package.resolved_url = package->resolved_url;

    ApplicationStartupInfo startup_info;
    startup_info.launch_info = std::move(launch_info);
    startup_info.flat_namespace = builder.BuildForRunner();

    auto* runner = GetOrCreateRunner(runtime.runner());
    if (runner == nullptr) {
      FXL_LOG(ERROR) << "Cannot create " << runner << " to run "
                     << launch_info.url;
      return;
    }
    // No PushPowerWatcherHandle here: StartApplication has no PA_USER1
    // handle table. Watcher clients on this path need
    // /dev/misc/power-watcher in the sandbox.
    runner->StartApplication(
        std::move(inner_package), std::move(startup_info), std::move(pkg_fs),
        std::move(application_namespace), std::move(controller));
  }
}

ApplicationRunnerHolder* JobHolder::GetOrCreateRunner(
    const std::string& runner) {
  // We create the entry in |runners_| before calling ourselves
  // recursively to detect cycles.
  auto result = runners_.emplace(runner, nullptr);
  if (result.second) {
    Services runner_services;
    ApplicationControllerPtr runner_controller;
    ApplicationLaunchInfo runner_launch_info;
    runner_launch_info.url = runner;
    runner_launch_info.directory_request = runner_services.NewRequest();
    CreateApplication(std::move(runner_launch_info),
                      runner_controller.NewRequest());

    runner_controller.set_error_handler(
        [this, runner] { runners_.erase(runner); });

    result.first->second = std::make_unique<ApplicationRunnerHolder>(
        std::move(runner_services), std::move(runner_controller));
  } else if (!result.first->second) {
    // There was a cycle in the runner graph.
    FXL_LOG(ERROR) << "Detected a cycle in the runner graph for " << runner
                   << ".";
    return nullptr;
  }

  return result.first->second.get();
}

#if OTG_VENUS_CI
// If meta/*.cmx exists, read sandbox data from it, instead of meta/sandbox.
// TODO(CP-37): Remove meta/sandbox once completely migrated.
bool VenusCiParseSandbox(SandboxMetadata* sandbox,
                         const std::string& sandbox_data,
                         const std::string& cmx_data) {
  if (cmx_data.empty())
    return sandbox->Parse(sandbox_data);
  CmxMetadata cmx;
  if (!cmx.ParseSandboxMetadata(cmx_data, sandbox)) {
    FXL_LOG(ERROR) << "Failed to parse the .cmx sandbox metadata";
    return false;
  }
  return true;
}
#endif
}  // namespace component
