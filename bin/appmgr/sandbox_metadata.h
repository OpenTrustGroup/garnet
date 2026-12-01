// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef GARNET_BIN_APPMGR_SANDBOX_METADATA_H_
#define GARNET_BIN_APPMGR_SANDBOX_METADATA_H_

#include <string>
#include <vector>

#if OTG_VENUS_CI
#include "third_party/rapidjson/rapidjson/document.h"

#endif
namespace component {

class SandboxMetadata {
 public:
  SandboxMetadata();
  ~SandboxMetadata();

  bool Parse(const std::string& data);
#if OTG_VENUS_CI
  // Upstream's: parses a sandbox already in a JSON value (a .cmx file's
  // "sandbox").
  bool Parse(const rapidjson::Value& sandbox_value);
#endif
  bool HasFeature(const std::string& feature);

  const std::vector<std::string>& dev() const { return dev_; }
  const std::vector<std::string>& system() const { return system_; }
  const std::vector<std::string>& pkgfs() const { return pkgfs_; }
  const std::vector<std::string>& features() const { return features_; }
#ifdef __Nebula__
  const std::vector<std::string>& otrp() const { return otrp_; }
#endif

 private:
  std::vector<std::string> dev_;
  std::vector<std::string> system_;
  std::vector<std::string> pkgfs_;
  std::vector<std::string> features_;
#ifdef __Nebula__
  std::vector<std::string> otrp_;
#endif
};

}  // namespace component

#endif  // GARNET_BIN_APPMGR_SANDBOX_METADATA_H_
