// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/bin/appmgr/sandbox_metadata.h"

#include <algorithm>

#include "third_party/rapidjson/rapidjson/document.h"

namespace component {
namespace {

template <typename Value>
bool CopyArrayToVector(const Value& value, std::vector<std::string>* vector) {
  if (!value.IsArray())
    return false;
  for (const auto& entry : value.GetArray()) {
    if (!entry.IsString())
      return false;
    vector->push_back(entry.GetString());
  }
  return true;
}

}  // namespace

constexpr char kDev[] = "dev";
constexpr char kSystem[] = "system";
constexpr char kPkgfs[] = "pkgfs";
constexpr char kFeatures[] = "features";
#ifdef __Nebula__
constexpr char kOtrp[] = "otrp";
#endif

SandboxMetadata::SandboxMetadata() = default;

SandboxMetadata::~SandboxMetadata() = default;

bool SandboxMetadata::Parse(const std::string& data) {
  dev_.clear();
  features_.clear();

  rapidjson::Document document;
  document.Parse(data);
  if (!document.IsObject())
    return false;

  auto dev = document.FindMember(kDev);
  if (dev != document.MemberEnd()) {
    if (!CopyArrayToVector(dev->value, &dev_))
      return false;
  }

  auto system = document.FindMember(kSystem);
  if (system != document.MemberEnd()) {
    if (!CopyArrayToVector(system->value, &system_))
      return false;
  }

  auto pkgfs = document.FindMember(kPkgfs);
  if (pkgfs != document.MemberEnd()) {
    if (!CopyArrayToVector(pkgfs->value, &pkgfs_))
      return false;
  }

  auto features = document.FindMember(kFeatures);
  if (features != document.MemberEnd()) {
    if (!CopyArrayToVector(features->value, &features_))
      return false;
  }

#ifdef __Nebula__
  auto otrp = document.FindMember(kOtrp);
  if (otrp != document.MemberEnd()) {
    if (!CopyArrayToVector(otrp->value, &otrp_))
      return false;
  }
#endif

  return true;
}

bool SandboxMetadata::HasFeature(const std::string& feature) {
  return std::find(features_.begin(), features_.end(), feature) !=
         features_.end();
}

#if OTG_VENUS_CI
bool SandboxMetadata::Parse(const rapidjson::Value& sandbox_value) {
  dev_.clear();
  features_.clear();

  // FindMember() asserts that the value is an object, so callers that hold a
  // value parsed elsewhere must not be able to trip that assert.
  if (!sandbox_value.IsObject())
    return false;

  auto dev = sandbox_value.FindMember(kDev);
  if (dev != sandbox_value.MemberEnd()) {
    if (!CopyArrayToVector(dev->value, &dev_))
      return false;
  }

  auto system = sandbox_value.FindMember(kSystem);
  if (system != sandbox_value.MemberEnd()) {
    if (!CopyArrayToVector(system->value, &system_))
      return false;
  }

  auto pkgfs = sandbox_value.FindMember(kPkgfs);
  if (pkgfs != sandbox_value.MemberEnd()) {
    if (!CopyArrayToVector(pkgfs->value, &pkgfs_))
      return false;
  }

  auto features = sandbox_value.FindMember(kFeatures);
  if (features != sandbox_value.MemberEnd()) {
    if (!CopyArrayToVector(features->value, &features_))
      return false;
  }

#ifdef __Nebula__
  auto otrp = sandbox_value.FindMember(kOtrp);
  if (otrp != sandbox_value.MemberEnd()) {
    if (!CopyArrayToVector(otrp->value, &otrp_))
      return false;
  }
#endif

  return true;
}
#endif
}  // namespace component
