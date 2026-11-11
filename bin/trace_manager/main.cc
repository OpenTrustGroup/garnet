// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "lib/fsl/tasks/message_loop.h"
#include "trace_manager_app.h"

int main(int argc, char** argv) {

  fsl::MessageLoop loop;
  std::unique_ptr<component::ApplicationContext> application_context =
      component::ApplicationContext::CreateFromStartupInfo();

  TraceManagerApp app(application_context.get());

  app.StartTraceServiceConnection();
  loop.Run();
  return 0;
}
