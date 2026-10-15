// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// The fxfs server, mounted on a ramdisk the way fshost mounts /data, through
// the 2018 fdio a shell tool uses. A file written and closed must be on disk
// however soon the filesystem is unmounted after: on the MT8668 board a 33 MB
// file written with dd came back as exactly 16 MiB after umount and mount
// (OT-268).

#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

#include <fs-management/mount.h>
#include <fs-management/ramdisk.h>

#include <algorithm>
#include <string>
#include <vector>

#include "gtest/gtest.h"

namespace {

class FxfsMountTest : public ::testing::Test {
 protected:
  void SetUp() override {
    // 128 MiB of 512-byte blocks; fxfs works in 4 KiB blocks on top.
    ASSERT_EQ(create_ramdisk(512, 1 << 18, ramdisk_), 0);
    ASSERT_EQ(mkfs(ramdisk_, DISK_FORMAT_FXFS, launch_stdio_sync,
                   &default_mkfs_options),
              ZX_OK);
    snprintf(mount_, sizeof(mount_), "/tmp/fxfs-test-%d", getpid());
    ASSERT_EQ(mkdir(mount_, 0755), 0);
    ASSERT_NO_FATAL_FAILURE(Mount());
  }

  void TearDown() override {
    if (mounted_)
      umount(mount_);
    rmdir(mount_);
    destroy_ramdisk(ramdisk_);
  }

  void Mount() {
    // umount() can return before the old server has let go of the ramdisk's
    // block FIFO; until it has, a new server cannot attach.
    zx_status_t status = ZX_ERR_BAD_STATE;
    for (int i = 0; i < 50 && status == ZX_ERR_BAD_STATE; i++) {
      if (i > 0)
        usleep(100 * 1000);
      int fd = open(ramdisk_, O_RDWR);
      ASSERT_GE(fd, 0);
      status = mount(fd, mount_, DISK_FORMAT_FXFS, &default_mount_options,
                     launch_stdio_async);
    }
    ASSERT_EQ(status, ZX_OK);
    mounted_ = true;
  }

  // Unmounted the moment the writer is done, as `umount` after `dd` was.
  void Remount() {
    ASSERT_EQ(umount(mount_), ZX_OK);
    mounted_ = false;
    ASSERT_NO_FATAL_FAILURE(Mount());
  }

  std::string Path(const char* rel) const {
    return std::string(mount_) + "/" + rel;
  }

  // Every 4-byte word holds its own offset. Writes in 1 MiB calls, as dd did.
  void WriteFile(const char* rel, size_t size, bool fsync_first) {
    int fd = open(Path(rel).c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
    ASSERT_GE(fd, 0);
    std::vector<uint32_t> chunk((1 << 20) / sizeof(uint32_t));
    for (size_t off = 0; off < size;) {
      size_t n = std::min(size - off, chunk.size() * sizeof(uint32_t));
      for (size_t i = 0; i < n / 4; i++)
        chunk[i] = static_cast<uint32_t>(off / 4 + i);
      ASSERT_EQ(write(fd, chunk.data(), n), static_cast<ssize_t>(n));
      off += n;
    }
    if (fsync_first)
      ASSERT_EQ(fsync(fd), 0);
    ASSERT_EQ(close(fd), 0);
  }

  void ExpectFile(const char* rel, size_t size) {
    struct stat st;
    ASSERT_EQ(stat(Path(rel).c_str(), &st), 0);
    EXPECT_EQ(static_cast<size_t>(st.st_size), size) << rel;
    int fd = open(Path(rel).c_str(), O_RDONLY);
    ASSERT_GE(fd, 0);
    std::vector<uint32_t> buf((1 << 20) / sizeof(uint32_t));
    size_t total = 0, bad = 0;
    while (true) {
      ssize_t n = read(fd, buf.data(), buf.size() * sizeof(uint32_t));
      ASSERT_GE(n, 0);
      if (n == 0)
        break;
      for (ssize_t i = 0; i < n / 4; i++)
        if (buf[i] != total / 4 + i)
          bad++;
      total += n;
    }
    close(fd);
    EXPECT_EQ(total, size) << rel;
    EXPECT_EQ(bad, 0u) << rel;
  }

  char ramdisk_[PATH_MAX];
  char mount_[PATH_MAX];
  bool mounted_ = false;
};

TEST_F(FxfsMountTest, ALargeFileClosedThenUnmountedIsAllThere) {
  constexpr size_t kSize = 24 << 20;
  ASSERT_NO_FATAL_FAILURE(WriteFile("big", kSize, /*fsync_first=*/false));
  ASSERT_NO_FATAL_FAILURE(Remount());
  ExpectFile("big", kSize);
}

TEST_F(FxfsMountTest, ASmallFileClosedThenUnmountedIsAllThere) {
  constexpr size_t kSize = 100 * 1024;  // less than one 512 KiB flush batch
  ASSERT_NO_FATAL_FAILURE(WriteFile("small", kSize, /*fsync_first=*/false));
  ASSERT_NO_FATAL_FAILURE(Remount());
  ExpectFile("small", kSize);
}

// The control: an explicit fsync already flushes before the unmount.
TEST_F(FxfsMountTest, AFileSyncedBeforeCloseIsAllThere) {
  constexpr size_t kSize = 24 << 20;
  ASSERT_NO_FATAL_FAILURE(WriteFile("synced", kSize, /*fsync_first=*/true));
  ASSERT_NO_FATAL_FAILURE(Remount());
  ExpectFile("synced", kSize);
}

}  // namespace
