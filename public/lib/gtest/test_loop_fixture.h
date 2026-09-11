// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_GTEST_TEST_LOOP_FIXTURE_H_
#define LIB_GTEST_TEST_LOOP_FIXTURE_H_

#include <lib/async-testutils/test_loop.h>

#include "gtest/gtest.h"
#include "lib/fxl/macros.h"

namespace gtest {

// An extension of gtest's testing::Test class which sets up a message loop for
// the test.
//
// Example:
//
//   TEST_F(FooTest, TestCase) {
//
//     // Initialize an object with the underlying loop's dispatcher.
//     Foo foo(dispatcher());
//
//     /* Call a method of |foo| that posts a task. */
//
//     RunLoopUntilIdle();
//
//     /* Make assertions about the state of the test case, say about |foo|. */
//   }
class TestLoopFixture : public ::testing::Test {
 protected:
  TestLoopFixture();
  ~TestLoopFixture();

  async_t* dispatcher() { return loop_.async(); }

  // Returns the current fake clock time.
  zx::time Now() { return loop_.Now(); }

  // Advances the fake clock time by |delta|.
  void AdvanceTimeBy(zx::duration delta) { loop_.AdvanceTimeBy(delta); }

  // Quits the message loop. Due and further tasks and waits will not be
  // dispatched until the quit state is reset.
  void QuitLoop() { loop_.Quit(); }

  // Resets the quit state of the message loop.
  void ResetLoopQuit() { loop_.ResetQuit(); }

  // Dispatches all waits and all tasks with deadlines up to the current fake
  // clock time.
  void RunLoopUntilIdle() { loop_.RunUntilIdle(); }

  // Advances the fake clock time by |delta| and then dispatches everything
  // that has come due.
  void RunLoopFor(zx::duration delta) {
    AdvanceTimeBy(delta);
    RunLoopUntilIdle();
  }

 private:
  // The test message loop for the test fixture.
  async::TestLoop loop_;

  FXL_DISALLOW_COPY_AND_ASSIGN(TestLoopFixture);
};

}  // namespace gtest

#endif  // LIB_GTEST_TEST_LOOP_FIXTURE_H_
