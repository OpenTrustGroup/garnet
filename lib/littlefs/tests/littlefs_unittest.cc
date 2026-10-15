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

#include <time.h>

#include <algorithm>
#include <string>
#include <vector>

#include "gtest/gtest.h"
#include "third_party/littlefs/lfs.h"

namespace {

class LittleFsTest : public ::testing::Test {
 protected:
  void SetUp() override {
    // 64 MiB of 512-byte blocks; littlefs works in 4 KiB blocks on top.
    ASSERT_EQ(create_ramdisk(512, 1 << 17, ramdisk_), 0);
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

// Every 4-byte word holds its own offset, so a byte from the wrong place --
// a stale cache slot, a read-ahead off by a block -- shows up.
TEST_F(LittleFsTest, ReadsBackALargeFileAfterRemount) {
  constexpr size_t kSize = 24 << 20;
  {
    int fd = open(Path("big").c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
    ASSERT_GE(fd, 0);
    std::vector<uint32_t> chunk((1 << 20) / sizeof(uint32_t));
    for (size_t off = 0; off < kSize; off += chunk.size() * sizeof(uint32_t)) {
      for (size_t i = 0; i < chunk.size(); i++)
        chunk[i] = static_cast<uint32_t>(off / sizeof(uint32_t) + i);
      ASSERT_EQ(write(fd, chunk.data(), chunk.size() * sizeof(uint32_t)),
                static_cast<ssize_t>(chunk.size() * sizeof(uint32_t)));
    }
    ASSERT_EQ(close(fd), 0);
  }
  ASSERT_NO_FATAL_FAILURE(Remount());

  int fd = open(Path("big").c_str(), O_RDONLY);
  ASSERT_GE(fd, 0);
  // An odd read size, so reads straddle 4 KiB blocks and read-ahead runs.
  constexpr size_t kRead = 100000;
  std::vector<uint8_t> data(kSize + kRead);
  size_t total = 0;
  struct timespec t0, t1;
  clock_gettime(CLOCK_MONOTONIC, &t0);
  while (true) {
    ssize_t n = read(fd, data.data() + total, kRead);
    ASSERT_GE(n, 0);
    if (n == 0)
      break;
    total += n;
  }
  clock_gettime(CLOCK_MONOTONIC, &t1);
  close(fd);
  ASSERT_EQ(total, kSize);
  const uint32_t* words = reinterpret_cast<const uint32_t*>(data.data());
  size_t bad = 0, first_bad = 0;
  for (size_t i = 0; i < kSize / 4; i++) {
    if (words[i] != i && bad++ == 0)
      first_bad = i * 4;
  }
  EXPECT_EQ(bad, 0u) << "first wrong word at offset " << first_bad;
  double secs = (t1.tv_sec - t0.tv_sec) + (t1.tv_nsec - t0.tv_nsec) / 1e9;
  printf("littlefs: read %zu bytes in %.3f s (%.1f MB/s)\n", total, secs,
         total / secs / 1e6);

  // Then words from anywhere in the file, in no order: every skip-list
  // lookup lands somewhere new.
  fd = open(Path("big").c_str(), O_RDONLY);
  ASSERT_GE(fd, 0);
  unsigned seed = 1;
  for (int k = 0; k < 2000; k++) {
    seed = seed * 1103515245 + 12345;
    uint32_t word = (seed >> 1) % (kSize / 4);
    uint32_t got = ~word;
    ASSERT_EQ(pread(fd, &got, 4, word * 4), 4);
    ASSERT_EQ(got, word) << "random read " << k;
  }
  close(fd);
}

// The directory's blocks are cached by the first listing; what the creates
// write must be what the second listing reads.
TEST_F(LittleFsTest, ListingSeesFilesCreatedInTheSameMount) {
  ASSERT_EQ(mkdir(Path("d").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(WriteFile("d/a", "1"));
  ASSERT_NO_FATAL_FAILURE(Remount());
  EXPECT_EQ(List("d"), (std::vector<std::string>{"a"}));

  for (int i = 0; i < 40; i++) {
    ASSERT_NO_FATAL_FAILURE(WriteFile("d/f" + std::to_string(i), "x"));
  }
  ASSERT_NO_FATAL_FAILURE(Remount());
  EXPECT_EQ(List("d").size(), 41u);
  struct stat st;
  EXPECT_EQ(stat(Path("d/f39").c_str(), &st), 0);
}

// More entries than one readdir reply holds: every one must be listed, and a
// directory emptied file by file must then be removable (rm -r does both).
TEST_F(LittleFsTest, ListsAndEmptiesALargeDirectory) {
  ASSERT_EQ(mkdir(Path("many").c_str(), 0755), 0);
  for (int i = 0; i < 200; i++) {
    ASSERT_NO_FATAL_FAILURE(WriteFile("many/file-number-" + std::to_string(i), "x"));
  }
  EXPECT_EQ(List("many").size(), 200u);
  ASSERT_NO_FATAL_FAILURE(Remount());
  EXPECT_EQ(List("many").size(), 200u);
  for (const auto& name : List("many")) {
    EXPECT_EQ(unlink(Path("many/" + name).c_str()), 0) << name;
  }
  EXPECT_EQ(List("many").size(), 0u);
  EXPECT_EQ(rmdir(Path("many").c_str()), 0);
}

// A filesystem in the production format -- 4 KiB blocks, as the BSP ships
// nbl_data -- made here with littlefs itself, then mounted by the server:
// the dev line's server takes its block size from the superblock, so it must
// still mount and read this.
TEST_F(LittleFsTest, MountsTheProductionFourKiBFormat) {
  ASSERT_EQ(umount(mount_), ZX_OK);
  mounted_ = false;

  int dev = open(ramdisk_, O_RDWR);
  ASSERT_GE(dev, 0);
  struct Bd {
    static int Read(const struct lfs_config* c, lfs_block_t b, lfs_off_t o, void* buf,
                    lfs_size_t n) {
      int fd = *static_cast<int*>(c->context);
      return pread(fd, buf, n, off_t{b} * c->block_size + o) == ssize_t(n) ? 0 : LFS_ERR_IO;
    }
    static int Prog(const struct lfs_config* c, lfs_block_t b, lfs_off_t o, const void* buf,
                    lfs_size_t n) {
      int fd = *static_cast<int*>(c->context);
      return pwrite(fd, buf, n, off_t{b} * c->block_size + o) == ssize_t(n) ? 0 : LFS_ERR_IO;
    }
    static int Erase(const struct lfs_config* c, lfs_block_t b) { return 0; }
    static int Sync(const struct lfs_config* c) { return 0; }
    static int Lock(const struct lfs_config* c) { return 0; }
  };
  struct lfs_config cfg = {};
  cfg.context = &dev;
  cfg.read = Bd::Read;
  cfg.prog = Bd::Prog;
  cfg.erase = Bd::Erase;
  cfg.sync = Bd::Sync;
  cfg.lock = Bd::Lock;
  cfg.unlock = Bd::Lock;
  cfg.read_size = cfg.prog_size = cfg.block_size = cfg.cache_size = 4096;
  cfg.block_count = (512u << 17) / 4096;  // the whole 64 MiB ramdisk
  cfg.lookahead_size = 32 * 1024;
  cfg.block_cycles = -1;
  lfs_t lfs;
  ASSERT_EQ(lfs_format(&lfs, &cfg), 0);
  ASSERT_EQ(lfs_mount(&lfs, &cfg), 0);
  ASSERT_EQ(lfs_mkdir(&lfs, "guest"), 0);
  lfs_file_t f;
  ASSERT_EQ(lfs_file_open(&lfs, &f, "guest/Image", LFS_O_WRONLY | LFS_O_CREAT), 0);
  std::vector<uint32_t> words(300000);  // ~1.2 MB: many 4 KiB blocks
  for (size_t i = 0; i < words.size(); i++)
    words[i] = static_cast<uint32_t>(i);
  ASSERT_EQ(lfs_file_write(&lfs, &f, words.data(), words.size() * 4),
            static_cast<lfs_ssize_t>(words.size() * 4));
  ASSERT_EQ(lfs_file_close(&lfs, &f), 0);
  ASSERT_EQ(lfs_unmount(&lfs), 0);
  close(dev);

  ASSERT_NO_FATAL_FAILURE(Mount());
  int fd = open(Path("guest/Image").c_str(), O_RDONLY);
  ASSERT_GE(fd, 0);
  std::vector<uint32_t> back(words.size() + 1);
  ssize_t total = 0, n;
  while ((n = read(fd, reinterpret_cast<uint8_t*>(back.data()) + total,
                   back.size() * 4 - total)) > 0)
    total += n;
  close(fd);
  ASSERT_EQ(total, static_cast<ssize_t>(words.size() * 4));
  back.resize(words.size());
  EXPECT_TRUE(back == words);
}

}  // namespace
