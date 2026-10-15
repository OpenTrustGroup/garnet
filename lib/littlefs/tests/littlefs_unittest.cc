// SPDX-License-Identifier: BSD-3-Clause

// The littlefs server, mounted on a ramdisk the way fshost mounts /data.
//
// The cases that matter are the ones after a remount: a fresh server knows a
// directory's entries only once it has read them from disk, and it must do
// that whenever a name in the directory is needed -- not only when the
// directory itself is opened. A path walk opens only its last component, so
// on the MT8668 board `stat("/data/guest/Image")` failed in every client until
// something ran `ls /data/guest` (OT-268).

#include <dirent.h>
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

class LittleFsTest : public ::testing::Test {
 protected:
  void SetUp() override {
    // 8 MiB of 512-byte blocks; littlefs works in 4 KiB blocks on top.
    ASSERT_EQ(create_ramdisk(512, 1 << 14, ramdisk_), 0);
    ASSERT_EQ(mkfs(ramdisk_, DISK_FORMAT_LITTLEFS, launch_stdio_sync,
                   &default_mkfs_options),
              ZX_OK);
    snprintf(mount_, sizeof(mount_), "/tmp/littlefs-test-%d", getpid());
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
    // umount() returns once the old server has stopped serving, which can be
    // before it has let go of the ramdisk's block FIFO; until it has, a new
    // server cannot attach and mount fails with ZX_ERR_BAD_STATE.
    zx_status_t status = ZX_ERR_BAD_STATE;
    for (int i = 0; i < 50 && status == ZX_ERR_BAD_STATE; i++) {
      if (i > 0)
        usleep(100 * 1000);
      int fd = open(ramdisk_, O_RDWR);
      ASSERT_GE(fd, 0);
      status = mount(fd, mount_, DISK_FORMAT_LITTLEFS, &default_mount_options,
                     launch_stdio_async);
    }
    ASSERT_EQ(status, ZX_OK);
    mounted_ = true;
  }

  // A new server process: everything it knows comes from the disk.
  void Remount() {
    ASSERT_EQ(umount(mount_), ZX_OK);
    mounted_ = false;
    ASSERT_NO_FATAL_FAILURE(Mount());
  }

  std::string Path(const std::string& rel) const {
    return std::string(mount_) + "/" + rel;
  }

  void WriteFile(const std::string& rel, const std::string& content) {
    int fd = open(Path(rel).c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
    ASSERT_GE(fd, 0) << rel;
    ASSERT_EQ(write(fd, content.data(), content.size()),
              static_cast<ssize_t>(content.size()));
    ASSERT_EQ(close(fd), 0);
  }

  std::vector<std::string> List(const std::string& rel) {
    std::vector<std::string> names;
    DIR* dir = opendir(Path(rel).c_str());
    EXPECT_NE(dir, nullptr) << rel;
    if (dir == nullptr)
      return names;
    while (struct dirent* de = readdir(dir)) {
      std::string name = de->d_name;
      if (name != "." && name != "..")
        names.push_back(name);
    }
    closedir(dir);
    std::sort(names.begin(), names.end());
    return names;
  }

  char ramdisk_[PATH_MAX];
  char mount_[PATH_MAX];
  bool mounted_ = false;
};

TEST_F(LittleFsTest, StatThroughAnUnopenedDirectoryAfterRemount) {
  ASSERT_EQ(mkdir(Path("guest").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(WriteFile("guest/Image", "kernel"));
  ASSERT_NO_FATAL_FAILURE(Remount());

  // Nothing has opened "guest" in this mount.
  struct stat st;
  ASSERT_EQ(stat(Path("guest/Image").c_str(), &st), 0);
  EXPECT_EQ(st.st_size, 6);
}

TEST_F(LittleFsTest, OpenThroughAnUnopenedDirectoryAfterRemount) {
  ASSERT_EQ(mkdir(Path("a").c_str(), 0755), 0);
  ASSERT_EQ(mkdir(Path("a/b").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(WriteFile("a/b/file", "payload"));
  ASSERT_NO_FATAL_FAILURE(Remount());

  int fd = open(Path("a/b/file").c_str(), O_RDONLY);
  ASSERT_GE(fd, 0);
  char buf[16] = {};
  EXPECT_EQ(read(fd, buf, sizeof(buf)), 7);
  EXPECT_STREQ(buf, "payload");
  close(fd);
}

TEST_F(LittleFsTest, CreateInAnUnopenedDirectoryKeepsTheFilesOnDisk) {
  ASSERT_EQ(mkdir(Path("guest").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(WriteFile("guest/Image", "kernel"));
  ASSERT_NO_FATAL_FAILURE(Remount());

  // The first thing this mount does in "guest" is create a file there; the
  // file already on disk must still be found and listed.
  ASSERT_NO_FATAL_FAILURE(WriteFile("guest/new", "x"));
  struct stat st;
  EXPECT_EQ(stat(Path("guest/Image").c_str(), &st), 0);
  EXPECT_EQ(List("guest"), (std::vector<std::string>{"Image", "new"}));
}

TEST_F(LittleFsTest, AnUnopenedNonEmptyDirectoryIsNotRemoved) {
  ASSERT_EQ(mkdir(Path("guest").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(WriteFile("guest/Image", "kernel"));
  ASSERT_NO_FATAL_FAILURE(Remount());

  EXPECT_NE(rmdir(Path("guest").c_str()), 0);
  struct stat st;
  EXPECT_EQ(stat(Path("guest/Image").c_str(), &st), 0);
}

TEST_F(LittleFsTest, ListingAfterRemountShowsEverything) {
  ASSERT_EQ(mkdir(Path("d").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(WriteFile("d/one", "1"));
  ASSERT_NO_FATAL_FAILURE(WriteFile("d/two", "2"));
  ASSERT_NO_FATAL_FAILURE(Remount());

  EXPECT_EQ(List("d"), (std::vector<std::string>{"one", "two"}));
}

}  // namespace
