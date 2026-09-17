// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// A file-descriptor backed loader service for the spawned vmm.
//
// Fuchsia's dynamic linker resolves shared libraries by asking a loader service
// (over a channel), not by searching filesystem paths. launchpad otherwise
// hands a spawned process a clone of THIS component's loader, which is scoped to
// the shim's own package and cannot serve the vmm's C++ .so closure. This helper
// builds a loader service rooted at the vmm's package directory (which contains
// lib/), mirroring appmgr's DynamicLibraryLoader, so the vmm loads its libraries
// from its own package.

#include <fcntl.h>
#include <unistd.h>

#include <lib/async-loop/loop.h>
#include <loader-service/loader-service.h>
#include <zircon/types.h>

// A single background async loop hosts every loader created here; each loader
// self-destructs once the process it served closes its loader channel.
static async_loop_t* g_loader_loop = NULL;

// Creates a loader service rooted at |package_dir| (a directory containing lib/)
// and returns a client channel in |out|, to be handed to
// launchpad_use_loader_service. Returns a ZX_* status.
zx_status_t fuchsia_launch_package_loader(const char* package_dir,
                                          zx_handle_t* out) {
  if (g_loader_loop == NULL) {
    zx_status_t status = async_loop_create(NULL, &g_loader_loop);
    if (status != ZX_OK) {
      return status;
    }
    status = async_loop_start_thread(g_loader_loop, "vmm-loader", NULL);
    if (status != ZX_OK) {
      async_loop_destroy(g_loader_loop);
      g_loader_loop = NULL;
      return status;
    }
  }

  int fd = open(package_dir, O_RDONLY | O_DIRECTORY);
  if (fd < 0) {
    return ZX_ERR_NOT_FOUND;
  }

  loader_service_t* svc = NULL;
  // loader_service_create_fd consumes |fd| on success; close it on failure.
  zx_status_t status = loader_service_create_fd(
      async_loop_get_dispatcher(g_loader_loop), fd, -1, &svc);
  if (status != ZX_OK) {
    close(fd);
    return status;
  }
  status = loader_service_connect(svc, out);
  loader_service_release(svc);
  return status;
}
