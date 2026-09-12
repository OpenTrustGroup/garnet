// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_GUEST_VIRTIO_COMPONENT_DEVICE_H_
#define GARNET_BIN_GUEST_VIRTIO_COMPONENT_DEVICE_H_

#include <string>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <lib/async/cpp/wait.h>
#include <lib/zx/event.h>
#include <lib/zx/vmo.h>

#include "garnet/lib/machina/virtio_device.h"
#include "garnet/lib/machina/virtio_device_client.h"
#include "lib/app/cpp/application_context.h"
#include "lib/fxl/logging.h"
#include "lib/svc/cpp/services.h"

// Common base for out-of-process virtio "proxy" devices. It presents an ordinary
// virtio PCI device to the guest but, instead of servicing the queues in-process,
// forwards the virtio transport events to a separate device component over the
// hand-written v2 FIDL client (machina::VirtioDeviceClient); the component does
// the work over the shared guest-memory VMO. Mirrors the upstream
// VirtioComponentDevice: device-specific subclasses supply only Start() (the
// per-device FIDL Start call) and register their client.
template <uint16_t VIRTIO_ID, int NUM_QUEUES, typename ConfigType>
class VirtioComponentDevice
    : public machina::VirtioDeviceBase<VIRTIO_ID, NUM_QUEUES, ConfigType> {
 public:
  // Forwards the negotiated queue configuration to the device once the driver is
  // ready.
  void OnDeviceReady() override {
    // The device must not see a queue notification (NotifyQueue) until after the
    // ConfigureQueue/Ready handshake: the modern device rejects an out-of-phase
    // message and closes the channel. But a guest driver kicks its queues (e.g.
    // to publish RX buffers) as part of virtqueue setup, before DRIVER_OK; those
    // notify writes are bell traps serviced on the device async loop and so race
    // OnDeviceReady, which runs on the vcpu thread. Serialize both on
    // |client_mutex_|, run the full handshake here, then replay any notification
    // that arrived early so no guest kick is lost.
    fbl::AutoLock lock(&client_mutex_);
    for (uint16_t i = 0; i < this->num_queues(); ++i) {
      machina::VirtioQueue* queue = this->queue(i);
      zx_status_t status =
          device_client_->ConfigureQueue(i, queue->size(), queue->desc_addr(),
                                         queue->avail_addr(), queue->used_addr());
      if (status != ZX_OK) {
        FXL_LOG(ERROR) << "Failed to configure queue " << i << ": " << status;
        return;
      }
    }
    zx_status_t status = device_client_->Ready(this->negotiated_features());
    if (status != ZX_OK) {
      FXL_LOG(ERROR) << "Failed to ready device: " << status;
      return;
    }
    device_ready_ = true;
    for (uint16_t i = 0; i < this->num_queues(); ++i) {
      if (deferred_kick_mask_ & (1u << i)) {
        device_client_->NotifyQueue(i);
      }
    }
    deferred_kick_mask_ = 0;
  }

  // Forwards a guest queue notification to the device. This is the hook the
  // transport calls for a queue the device itself has to service; the base
  // class leaves it empty, because an in-process device is driven by its own
  // queue handlers instead.
  zx_status_t HandleQueueNotify(uint16_t queue) override {
    if (queue >= this->num_queues()) {
      return ZX_ERR_OUT_OF_RANGE;
    }
    // Serialized against OnDeviceReady() on |client_mutex_|. A notification that
    // arrives before the device is ready is deferred (recorded per queue) and
    // replayed by OnDeviceReady once the handshake completes.
    fbl::AutoLock lock(&client_mutex_);
    if (!device_ready_) {
      deferred_kick_mask_ |= (1u << queue);
      return ZX_OK;
    }
    return device_client_->NotifyQueue(queue);
  }

 protected:
  VirtioComponentDevice(const machina::PhysMem& phys_mem, async_t* async,
                        component::ApplicationLauncher* launcher)
      : machina::VirtioDeviceBase<VIRTIO_ID, NUM_QUEUES, ConfigType>(phys_mem),
        async_(async),
        launcher_(launcher) {
    // The bus offers VIRTIO_F_RING_EVENT_IDX for every device, but a device
    // component cannot honour it: the virtio-device crate never publishes an
    // avail event index (see |needs_notification| in
    // //garnet/lib/rust/crates/virtio-device/src/ring.rs). A driver that
    // negotiated the feature would read that index as zero and, by
    // vring_need_event, suppress every kick after the first, so the device would
    // see one notification and then stop being told about new descriptors.
    this->remove_device_features(1u << VIRTIO_F_RING_EVENT_IDX);
  }

  // Launches |url| and connects to |service_path| in its outgoing directory,
  // returning the service channel. Also creates the interrupt event and
  // duplicates it and the guest-memory VMO for the device's Start call. The
  // guest handle is intentionally omitted: the VMM owns the notify path
  // (HandleQueueNotify -> NotifyQueue), so the device does not set up a bell
  // trap.
  zx_status_t Connect(const std::string& url, const std::string& service_path,
                      zx::channel* out_channel, zx::event* out_event,
                      zx::vmo* out_vmo) {
    zx_status_t status = zx::event::create(0, &event_);
    if (status != ZX_OK) {
      return status;
    }

    component::ApplicationLaunchInfo launch_info;
    launch_info.url = url;
    launch_info.directory_request = services_.NewRequest();
    launcher_->CreateApplication(std::move(launch_info),
                                 controller_.NewRequest());

    zx::channel client_channel, server_channel;
    status = zx::channel::create(0, &client_channel, &server_channel);
    if (status != ZX_OK) {
      return status;
    }
    services_.ConnectToService(std::move(server_channel), service_path);

    status = event_.duplicate(ZX_RIGHT_SAME_RIGHTS, out_event);
    if (status != ZX_OK) {
      return status;
    }
    status = this->phys_mem().vmo().duplicate(ZX_RIGHT_SAME_RIGHTS, out_vmo);
    if (status != ZX_OK) {
      return status;
    }
    *out_channel = std::move(client_channel);
    return ZX_OK;
  }

  // Connects to an additional service in the already-launched device's outgoing
  // directory, returning the client channel. Valid only after Connect() has
  // launched the component; used to reach device services beyond the primary
  // control channel (e.g. the vsock HostVsockEndpoint).
  zx_status_t ConnectToDeviceService(const std::string& service_path,
                                     zx::channel* out_channel) {
    zx::channel client_channel, server_channel;
    zx_status_t status =
        zx::channel::create(0, &client_channel, &server_channel);
    if (status != ZX_OK) {
      return status;
    }
    services_.ConnectToService(std::move(server_channel), service_path);
    *out_channel = std::move(client_channel);
    return ZX_OK;
  }

  // Forwards |request| (a server channel handed in by a client) to
  // |service_path| in the device's outgoing directory, so the vmm can
  // re-publish a device service on its own outgoing directory.
  zx_status_t ForwardToDeviceService(const std::string& service_path,
                                     zx::channel request) {
    services_.ConnectToService(std::move(request), service_path);
    return ZX_OK;
  }

  // Registers the base VirtioDevice client used to forward transport events.
  // |client| must outlive this device.
  void set_device_client(machina::VirtioDeviceClient* client) {
    device_client_ = client;
  }

  // Begins waiting for the device to request interrupts. Call from Start() after
  // the device has been given the interrupt event.
  zx_status_t BeginInterruptWait() {
    interrupt_wait_.set_object(event_.get());
    interrupt_wait_.set_trigger(ZX_USER_SIGNAL_ALL);
    return interrupt_wait_.Begin(async_);
  }

 private:
  // Fired when the device signals its interrupt event; injects a PCI interrupt
  // into the guest. The wait is restarted by returning ASYNC_WAIT_AGAIN rather
  // than by beginning it again, which is what this async library expects.
  async_wait_result_t OnInterrupt(async_t* async, zx_status_t status,
                                  const zx_packet_signal_t* signal) {
    if (status != ZX_OK) {
      return ASYNC_WAIT_FINISHED;
    }
    event_.signal(ZX_USER_SIGNAL_ALL, 0);
    this->add_isr_flags(machina::VirtioDevice::VIRTIO_ISR_QUEUE);
    if (this->msix_enabled()) {
      // The interrupt event says only that some queue advanced, not which one,
      // while a driver that has enabled MSI-X waits on a per-queue vector. So
      // interrupt every queue; virtio drivers tolerate a spurious queue
      // interrupt, which is also what a shared MSI-X vector would deliver.
      for (uint16_t i = 0; i < this->num_queues(); ++i) {
        this->NotifyGuest(i);
      }
    } else {
      this->NotifyGuest();
    }
    return ASYNC_WAIT_AGAIN;
  }

  async_t* const async_;
  component::ApplicationLauncher* const launcher_;
  zx::event event_;
  component::Services services_;
  component::ApplicationControllerPtr controller_;
  machina::VirtioDeviceClient* device_client_ = nullptr;
  // Serializes access to |device_client_|'s channel between the configure/ready
  // handshake (vcpu thread) and queue notifications (device async loop), and
  // gates notifications until the device is ready. |deferred_kick_mask_| records,
  // one bit per queue, notifications that arrived before Ready so they can be
  // replayed. Both are guarded by |client_mutex_|.
  fbl::Mutex client_mutex_;
  bool device_ready_ = false;
  uint32_t deferred_kick_mask_ = 0;
  async::WaitMethod<VirtioComponentDevice, &VirtioComponentDevice::OnInterrupt>
      interrupt_wait_{this};
};

#endif  // GARNET_BIN_GUEST_VIRTIO_COMPONENT_DEVICE_H_
