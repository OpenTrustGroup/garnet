// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Tests vmm shell's InputReader, which forwards the console's keys to the
// guest's serial socket and stops the shell on Ctrl-D. Stdin is a pipe the
// test writes to, so that keys arrive the way a script types them: several in
// one read.

#include "garnet/bin/guest_manager/tools/serial.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/zx/socket.h>
#include <unistd.h>

#include <memory>
#include <string>
#include <vector>

#include "gtest/gtest.h"

namespace {

constexpr char kCtrlD = 4;

class SerialInputTest : public ::testing::Test {
 protected:
  void SetUp() override {
    // -1 when the runner started the test with stdin closed.
    saved_stdin_ = dup(STDIN_FILENO);
    int fds[2];
    ASSERT_EQ(0, pipe(fds));
    ASSERT_EQ(STDIN_FILENO, dup2(fds[0], STDIN_FILENO));
    if (fds[0] != STDIN_FILENO) {
      close(fds[0]);
    }
    stdin_ = fds[1];
    ASSERT_EQ(ZX_OK, zx::socket::create(0, &socket_, &guest_));
    reader_ = std::make_unique<InputReader>([this] { stops_++; });
  }

  void TearDown() override {
    // The reader goes first: its destructor cancels its waits through the
    // loop, so the loop has to outlive it.
    reader_.reset();
    loop_.Shutdown();
    if (stdin_ >= 0) {
      close(stdin_);
    }
    if (saved_stdin_ >= 0) {
      dup2(saved_stdin_, STDIN_FILENO);
      close(saved_stdin_);
    } else {
      close(STDIN_FILENO);
    }
  }

  void Type(const std::string& keys) {
    ASSERT_EQ(static_cast<ssize_t>(keys.size()),
              write(stdin_, keys.data(), keys.size()));
  }

  void CloseStdin() {
    close(stdin_);
    stdin_ = -1;
  }

  void RunUntilIdle() { ASSERT_EQ(ZX_OK, loop_.RunUntilIdle()); }

  // Everything the guest end of |socket| has to read.
  static std::string Received(const zx::socket& guest) {
    std::string out;
    char buf[4096];
    size_t actual;
    while (guest.read(0, buf, sizeof(buf), &actual) == ZX_OK) {
      out.append(buf, actual);
    }
    return out;
  }

  // Fills |socket| until a write would wait; returns how many bytes it took.
  static size_t Fill(const zx::socket& socket) {
    std::vector<char> junk(4096, 'j');
    size_t total = 0;
    size_t actual;
    while (socket.write(0, junk.data(), junk.size(), &actual) == ZX_OK) {
      total += actual;
    }
    return total;
  }

  async::Loop loop_{&kAsyncLoopConfigMakeDefault};
  int saved_stdin_ = -1;
  int stdin_ = -1;
  zx::socket socket_;
  zx::socket guest_;
  std::unique_ptr<InputReader> reader_;
  int stops_ = 0;
};

TEST_F(SerialInputTest, ForwardsKeysInOrder) {
  reader_->Start(socket_.get());
  Type("ls /boot\r");
  RunUntilIdle();
  Type("\b");
  RunUntilIdle();

  // Backspace goes to the guest as DEL.
  EXPECT_EQ(std::string("ls /boot\r\x7f"), Received(guest_));
  EXPECT_EQ(0, stops_);
}

// The bug: Ctrl-D typed right after Enter arrived in the same read and was held
// back until another key came.
TEST_F(SerialInputTest, CtrlDReadWithTheKeysBeforeItStops) {
  reader_->Start(socket_.get());
  Type(std::string("exit\r") + kCtrlD);
  RunUntilIdle();

  EXPECT_EQ("exit\r", Received(guest_));
  EXPECT_EQ(1, stops_);
}

TEST_F(SerialInputTest, KeysAfterCtrlDAreDropped) {
  reader_->Start(socket_.get());
  Type(std::string("a") + kCtrlD + "b");
  RunUntilIdle();

  EXPECT_EQ("a", Received(guest_));
  EXPECT_EQ(1, stops_);
}

// A Ctrl-D waits for the keys before it while the socket is full, and stops
// the shell once they are written.
TEST_F(SerialInputTest, CtrlDWaitsForAFullSocket) {
  reader_->Start(socket_.get());
  size_t filled = Fill(socket_);
  ASSERT_GT(filled, 0u);
  Type(std::string("ok\r") + kCtrlD);
  RunUntilIdle();
  EXPECT_EQ(0, stops_);

  std::string received = Received(guest_);
  ASSERT_EQ(filled, received.size());
  RunUntilIdle();

  EXPECT_EQ("ok\r", Received(guest_));
  EXPECT_EQ(1, stops_);
}

// The socket takes some of the keys: the rest follow once it drains, in
// order, and the Ctrl-D after them waits for all of them.
TEST_F(SerialInputTest, PartialWriteSendsTheRestInOrder) {
  reader_->Start(socket_.get());
  size_t filled = Fill(socket_);
  char room[3];
  size_t actual;
  ASSERT_EQ(ZX_OK, guest_.read(0, room, sizeof(room), &actual));
  ASSERT_EQ(sizeof(room), actual);
  Type(std::string("abcdef") + kCtrlD);
  RunUntilIdle();
  EXPECT_EQ(0, stops_);

  std::string received = Received(guest_);
  RunUntilIdle();
  received += Received(guest_);
  EXPECT_EQ(std::string(filled - sizeof(room), 'j') + "abcdef", received);
  EXPECT_EQ(1, stops_);
}

// The guest stops reading while a Ctrl-D waits for the socket to drain: the
// keys are dropped and the shell stops.
TEST_F(SerialInputTest, WriteDisabledWhileWaitingStops) {
  reader_->Start(socket_.get());
  Fill(socket_);
  Type(std::string("k") + kCtrlD);
  RunUntilIdle();
  EXPECT_EQ(0, stops_);

  ASSERT_EQ(ZX_OK, guest_.write(ZX_SOCKET_SHUTDOWN_READ, nullptr, 0, nullptr));
  RunUntilIdle();
  EXPECT_EQ(1, stops_);
}

// More keys than one read takes: the Ctrl-D in the last read still waits for
// all the keys before it.
TEST_F(SerialInputTest, LongBurstThenCtrlD) {
  reader_->Start(socket_.get());
  std::string keys;
  for (int i = 0; i < 200; i++) {
    keys.push_back(static_cast<char>('a' + i % 26));
  }
  Type(keys + kCtrlD);
  RunUntilIdle();

  EXPECT_EQ(keys, Received(guest_));
  EXPECT_EQ(1, stops_);
}

// Keys a failed socket cannot take are dropped, and stdin is still read, so a
// later Ctrl-D stops the shell.
TEST_F(SerialInputTest, SocketFailureKeepsReadingStdin) {
  reader_->Start(socket_.get());
  guest_.reset();
  Type("lost");
  RunUntilIdle();
  EXPECT_EQ(0, stops_);

  Type(std::string(1, kCtrlD));
  RunUntilIdle();
  EXPECT_EQ(1, stops_);
}

// The socket fails while a Ctrl-D is waiting for it to drain: the shell stops.
TEST_F(SerialInputTest, SocketFailureWhileWaitingStops) {
  reader_->Start(socket_.get());
  Fill(socket_);
  Type(std::string("k") + kCtrlD);
  RunUntilIdle();
  EXPECT_EQ(0, stops_);

  guest_.reset();
  RunUntilIdle();
  EXPECT_EQ(1, stops_);
}

// A listening console starts the reader again for each connection. The keys
// the earlier socket did not take are dropped, and the reader goes on with the
// new socket.
TEST_F(SerialInputTest, RestartDropsKeysForTheEarlierSocket) {
  reader_->Start(socket_.get());
  size_t filled = Fill(socket_);
  Type("old");
  RunUntilIdle();

  zx::socket socket2, guest2;
  ASSERT_EQ(ZX_OK, zx::socket::create(0, &socket2, &guest2));
  reader_->Start(socket2.get());
  RunUntilIdle();
  // Draining the earlier socket must not wake the cancelled wait. A stale wake
  // would begin a second wait for stdin, which aborts on FDWaiter's check in a
  // debug build and, in a release build, reads the next key twice or loses it.
  ASSERT_EQ(filled, Received(guest_).size());
  RunUntilIdle();
  EXPECT_EQ("", Received(guest_));
  Type("n");
  RunUntilIdle();
  EXPECT_EQ("n", Received(guest2));

  Type(std::string("ew") + kCtrlD);
  RunUntilIdle();
  EXPECT_EQ("ew", Received(guest2));
  EXPECT_EQ(1, stops_);
}

// A Ctrl-D still waiting for the earlier socket stops the shell when the
// reader is started again.
TEST_F(SerialInputTest, RestartWithCtrlDWaitingStops) {
  reader_->Start(socket_.get());
  Fill(socket_);
  Type(std::string("k") + kCtrlD);
  RunUntilIdle();
  EXPECT_EQ(0, stops_);

  zx::socket socket2, guest2;
  ASSERT_EQ(ZX_OK, zx::socket::create(0, &socket2, &guest2));
  reader_->Start(socket2.get());
  RunUntilIdle();
  EXPECT_EQ(1, stops_);
  EXPECT_EQ("", Received(guest2));
}

TEST_F(SerialInputTest, StdinClosedStopsReading) {
  reader_->Start(socket_.get());
  Type("x");
  CloseStdin();
  RunUntilIdle();

  EXPECT_EQ("x", Received(guest_));
  EXPECT_EQ(0, stops_);
}

}  // namespace
