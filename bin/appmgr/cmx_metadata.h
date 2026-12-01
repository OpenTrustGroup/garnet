// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_APPMGR_CMX_METADATA_H_
#define GARNET_BIN_APPMGR_CMX_METADATA_H_

#include <string>
#include <vector>

#include "garnet/bin/appmgr/sandbox_metadata.h"
#include "third_party/rapidjson/rapidjson/document.h"

namespace component {

class CmxMetadata {
 public:
  CmxMetadata();
  ~CmxMetadata();

  // Takes a raw JSON string and parses its "sandbox" value into |sandbox|.
  // Returns false if the data is not a JSON object, or if it has a "sandbox"
  // value that is not an object. A document with no "sandbox" value at all is
  // valid and leaves |sandbox| empty.
  //
  // This used to return a reference to the "sandbox" value of a document that
  // was local to the call, so every caller read freed memory. The parsed
  // document must not outlive this function, so the result is written into a
  // caller-owned SandboxMetadata instead.
  bool ParseSandboxMetadata(const std::string& data, SandboxMetadata* sandbox);

  // Takes a package's resolved_url, e.g. file:///pkgfs/packages/<FOO>/0, and
  // returns the default component's .cmx path, e.g. meta/<FOO>.cmx
  static std::string GetCmxPath(std::string resolved_url);
};

// The sandbox from the .cmx file if there is one, else from meta/sandbox
// (job_holder.cc).
bool VenusCiParseSandbox(SandboxMetadata* sandbox,
                         const std::string& sandbox_data,
                         const std::string& cmx_data);

}  // namespace component

#endif  // GARNET_BIN_APPMGR_CMX_METADATA_H_
