// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#pragma once

#include "garnet/bin/guest/tool/serial.h"

#include <errno.h>
#include <lib/async/cpp/wait.h>
#include <poll.h>
#include <unistd.h>
#include <functional>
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
  InputReader(std::function<void()> callback)
      : async_(async_get_default()), stop_callback_(callback) {}

  // A listening console starts the reader again for each connection. The
  // earlier socket is treated as failed: the keys it did not take are dropped,
  // and a Ctrl-D that was waiting for them stops the shell now. Its wait has to
  // be cancelled while its handle is still open, so SerialConsole::Start starts
  // the reader before the output writer, which closes the earlier socket.
  void Start(zx_handle_t socket) {
    fd_waiter_.Cancel();
    wait_.Cancel(async_);
    socket_ = socket;
    Done();
  }

  void SetStopCallback(std::function<void()> callback) {
    stop_callback_ = callback;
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
  // arrives, so a second key that came with the first -- Ctrl-D right after
  // Enter -- would wait for the next keystroke.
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
      if (buf[i] == kKeyCtrlD) {
        // stop once the keys before it are with the guest
        stopping_ = true;
        break;
      }
      // Treat backspace as DEL to play nicely with terminal emulation.
      pending_.push_back(buf[i] == '\b' ? 0x7f : buf[i]);
    }
    SendKeysToGuest();
  }

  // Writes what the socket takes; on a full socket waits for it to drain and
  // comes back. The wait is begun anew each time rather than kept by returning
  // ASYNC_WAIT_AGAIN, because GRT's async::Wait stops tracking a wait that its
  // handler keeps that way, and then cannot cancel it.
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
        if (wait_.Begin(async_) != ZX_OK) {
          Done();
        }
        return;
      }
      if (status != ZX_OK) {
        FXL_LOG(ERROR) << "Error " << status << " writing to socket";
        break;
      }
      pending_.erase(0, actual);
    }
    Done();
  }

  async_wait_result_t OnSocketReady(async_t* async,
                                    zx_status_t status,
                                    const zx_packet_signal_t* signal) {
    if (status != ZX_OK) {
      Done();
    } else {
      SendKeysToGuest();
    }
    return ASYNC_WAIT_FINISHED;
  }

  // Ends a round of sending keys, when they are all written, or when the socket
  // failed or was replaced: what was not sent is dropped. After a Ctrl-D the
  // shell stops; otherwise stdin is read again, so that a later Ctrl-D does.
  void Done() {
    pending_.clear();
    if (stopping_) {
      FXL_CHECK(stop_callback_);
      stop_callback_();
    } else {
      WaitForKeystroke();
    }
  }

  zx_handle_t socket_ = ZX_HANDLE_INVALID;
  fsl::FDWaiter fd_waiter_;
  std::string pending_;
  bool stdin_closed_ = false;
  bool stopping_ = false;
  async_t* async_;
  async::Wait wait_;
  std::function<void()> stop_callback_;
  const char kKeyCtrlD = 4;
};

// Reads output from a socket provided by the guest and writes the data to
// stdout. This data generally comes from emulated serial devices (ex:
// virtio-console).
class OutputWriter : public fsl::SocketDrainer::Client {
 public:
  OutputWriter() : loop_(nullptr), socket_drainer_(this) {}
  OutputWriter(async::Loop* loop) : loop_(loop), socket_drainer_(this) {}

  void Start(zx::socket socket) { socket_drainer_.Start(std::move(socket)); }

  // |fsl::SocketDrainer::Client|
  void OnDataAvailable(const void* data, size_t num_bytes) override {
    std::cout.write(static_cast<const char*>(data), num_bytes);
    std::cout.flush();
  }

  void OnDataComplete() override {
    if (loop_) {
      loop_->Shutdown();
    }
  }

 private:
  async::Loop* loop_;
  fsl::SocketDrainer socket_drainer_;
};

class SerialConsole {
 public:
  SerialConsole(async::Loop* loop)
      : loop_(loop),
        input_reader_(std::make_unique<InputReader>(nullptr)),
        output_writer_(std::make_unique<OutputWriter>()) {}

  SerialConsole(SerialConsole&& o)
      : loop_(o.loop_),
        input_reader_(std::move(o.input_reader_)),
        output_writer_(std::move(o.output_writer_)) {}

  ~SerialConsole() = default;

  void Start(zx::socket socket) {
    auto stop_cb = [this] { loop_->Quit(); };
    input_reader_->SetStopCallback(stop_cb);
    // The reader first, while the earlier socket is open (InputReader::Start).
    input_reader_->Start(socket.get());
    output_writer_->Start(std::move(socket));
  }

 private:
  async::Loop* loop_;
  std::unique_ptr<InputReader> input_reader_;
  std::unique_ptr<OutputWriter> output_writer_;
};
