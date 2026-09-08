// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "garnet/bin/appmgr/cmx_metadata.h"

#include "garnet/bin/appmgr/sandbox_metadata.h"
#include "gtest/gtest.h"

#include "third_party/rapidjson/rapidjson/document.h"

namespace component {
namespace {

TEST(CmxMetadata, ParseSandboxMetadata) {
  CmxMetadata cmx;
  SandboxMetadata sandbox;
  EXPECT_TRUE(cmx.ParseSandboxMetadata(
      R"JSON({ "sandbox": { "dev": [ "class/input" ]}, "other": "stuff" })JSON",
      &sandbox));

  EXPECT_EQ(1u, sandbox.dev().size());
  EXPECT_EQ("class/input", sandbox.dev()[0]);
  EXPECT_TRUE(sandbox.features().empty());
}

TEST(CmxMetadata, ParseSandboxMetadataWithoutSandbox) {
  CmxMetadata cmx;
  SandboxMetadata sandbox;
  EXPECT_TRUE(cmx.ParseSandboxMetadata(R"JSON({ "other": "stuff" })JSON",
                                       &sandbox));

  EXPECT_TRUE(sandbox.dev().empty());
  EXPECT_TRUE(sandbox.features().empty());
}

TEST(CmxMetadata, ParseSandboxMetadataRejectsMalformedData) {
  CmxMetadata cmx;
  SandboxMetadata sandbox;

  // Not JSON at all.
  EXPECT_FALSE(cmx.ParseSandboxMetadata("not json", &sandbox));
  // Valid JSON, but not an object.
  EXPECT_FALSE(cmx.ParseSandboxMetadata(R"JSON([ "sandbox" ])JSON", &sandbox));
  // An object, but its "sandbox" value is not one.
  EXPECT_FALSE(
      cmx.ParseSandboxMetadata(R"JSON({ "sandbox": "dev" })JSON", &sandbox));
}

TEST(CmxMetadata, GetCmxPath) {
  EXPECT_EQ("meta/sysmgr.cmx",
            CmxMetadata::GetCmxPath("file:///pkgfs/packages/sysmgr/0"));
  EXPECT_EQ("", CmxMetadata::GetCmxPath("file:///pkgfs/nothing/sysmgr/0"));
}

}  // namespace
}  // namespace component
