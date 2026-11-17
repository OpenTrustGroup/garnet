// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/bin/guest/tool/serial.h"

#include <errno.h>
#include <lib/async/cpp/wait.h>
#include <poll.h>
#include <unistd.h>
#include <iostream>
#include <string>

#include "garnet/bin/guest/tool/service.h"
#include "lib/fsl/socket/socket_drainer.h"
#include "lib/fsl/tasks/fd_waiter.h"
#include "lib/fsl/tasks/message_loop.h"

// Reads bytes from stdin and writes them to a socket provided by the guest.
// These bytes are generally delivered to emulated serial devices (ex:
// virtio-console).
class InputReader {
 public:
  InputReader() : async_(async_get_default()) {}

  void Start(zx_handle_t socket) {
    socket_ = socket;
    WaitForKeystroke();
  }

 private:
  void WaitForKeystroke() {
    if (!stdin_closed_) {
      fd_waiter_.Wait(fbl::BindMember(this, &InputReader::HandleKeystroke),
                      STDIN_FILENO, POLLIN);
    }
  }

  // Takes every byte stdin has, not one: a buffered read (std::cin) pulls in
  // all that is there, and the fd then shows nothing more until another byte
  // arrives, so a second key that came with the first would wait for the
  // next keystroke.
  void HandleKeystroke(zx_status_t status, uint32_t events) {
    if (status != ZX_OK) {
      return;
    }
    char buf[64];
    ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));
    if (n < 0 && (errno == EAGAIN || errno == EINTR)) {
      WaitForKeystroke();
      return;
    }
    if (n <= 0) {
      stdin_closed_ = true;
      return;
    }
    for (ssize_t i = 0; i < n; i++) {
      // Treat backspace as DEL to play nicely with terminal emulation.
      pending_.push_back(buf[i] == '\b' ? 0x7f : buf[i]);
    }
    SendKeysToGuest();
  }

  // Writes what the socket takes; on a full socket waits for it to drain and
  // comes back. The wait is begun anew each time rather than kept by returning
  // ASYNC_WAIT_AGAIN, because GRT's async::Wait stops tracking a wait that its
  // handler keeps that way.
  void SendKeysToGuest() {
    while (!pending_.empty()) {
      size_t actual = 0;
      zx_status_t status = zx_socket_write(socket_, 0, pending_.data(),
                                           pending_.size(), &actual);
      if (status == ZX_ERR_SHOULD_WAIT) {
        wait_.set_object(socket_);
        wait_.set_trigger(ZX_SOCKET_WRITABLE | ZX_SOCKET_WRITE_DISABLED |
                          ZX_SOCKET_PEER_CLOSED);
        wait_.set_handler(fbl::BindMember(this, &InputReader::OnSocketReady));
        status = wait_.Begin(async_);
        if (status != ZX_OK) {
          FXL_LOG(ERROR) << "Error " << status << " waiting on socket";
        }
        return;
      }
      if (status != ZX_OK) {
        FXL_LOG(ERROR) << "Error " << status << " writing to socket";
        return;
      }
      pending_.erase(0, actual);
    }
    WaitForKeystroke();
  }

  async_wait_result_t OnSocketReady(async_t* async,
                                    zx_status_t status,
                                    const zx_packet_signal_t* signal) {
    if (status == ZX_OK) {
      SendKeysToGuest();
    }
    return ASYNC_WAIT_FINISHED;
  }

  zx_handle_t socket_ = ZX_HANDLE_INVALID;
  fsl::FDWaiter fd_waiter_;
  std::string pending_;
  bool stdin_closed_ = false;
  async_t* async_;
  async::Wait wait_;
};

// Reads output from a socket provided by the guest and writes the data to
// stdout. This data generally comes from emulated serial devices (ex:
// virtio-console).
class OutputWriter : public fsl::SocketDrainer::Client {
 public:
  OutputWriter() : socket_drainer_(this) {}

  void Start(zx::socket socket) { socket_drainer_.Start(std::move(socket)); }

  // |fsl::SocketDrainer::Client|
  void OnDataAvailable(const void* data, size_t num_bytes) override {
    std::cout.write(static_cast<const char*>(data), num_bytes);
    std::cout.flush();
  }

  void OnDataComplete() override {}

 private:
  fsl::SocketDrainer socket_drainer_;
};

// Watch stdin for new input.
static fbl::unique_ptr<InputReader> input_reader;
// Write socket output to stdout.
static fbl::unique_ptr<OutputWriter> output_writer;

void handle_serial(ConnectFunc func) {
  input_reader.reset(new InputReader);
  output_writer.reset(new OutputWriter);
  zx_status_t status = func(inspect_svc.NewRequest());
  if (status != ZX_OK) {
    return;
  }
  inspect_svc.set_error_handler([] {
    std::cerr << "Package is not running\n";
    fsl::MessageLoop::GetCurrent()->PostQuitTask();
  });
  inspect_svc->FetchGuestSerial([](zx::socket socket) {
    input_reader->Start(socket.get());
    output_writer->Start(std::move(socket));
  });
}
