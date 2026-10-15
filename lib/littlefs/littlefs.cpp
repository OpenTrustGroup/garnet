// SPDX-License-Identifier: BSD-3-Clause

#include "garnet/lib/littlefs/littlefs.h"
#include "garnet/lib/littlefs/vnode.h"

#include "lib/fxl/logging.h"
#include "lib/fxl/log_settings.h"

#include <zircon/types.h>
#include <algorithm>
#include <threads.h>

extern thread_local uint64_t g_tls_lfs_write_blks;
extern bool enable_lfs_metrics;

namespace littlefs {

#define ROUNDUP(a, b) (((a) + ((b) - 1)) & ~((b) - 1))
#define MIN(a, b) (((a) < (b)) ? (a) : (b))

[[maybe_unused]] static void hexdump_ex(const void* ptr,
                                        size_t len,
                                        uint64_t disp_addr) {
  uintptr_t address = (uintptr_t)ptr;
  size_t count;

  for (count = 0; count < len; count += 16) {
    union {
      uint32_t buf[4];
      uint8_t cbuf[16];
    } u;
    size_t s = ROUNDUP(MIN(len - count, 16), 4);
    size_t i;

    printf(((disp_addr + len) > 0xFFFFFFFF) ? "0x%016" PRIx64 ": "
                                            : "0x%08" PRIx64 ": ",
           disp_addr + count);

    for (i = 0; i < s / 4; i++) {
      u.buf[i] = ((const uint32_t*)address)[i];
      printf("%08x ", u.buf[i]);
    }
    for (; i < 4; i++) {
      printf("         ");
    }
    printf("|");

    for (i = 0; i < 16; i++) {
      char c = u.cbuf[i];
      if (i < s && isprint(c)) {
        printf("%c", c);
      } else {
        printf(".");
      }
    }
    printf("|\n");
    address += 16;
  }
}

static int lfs_read(const struct lfs_config* c,
                    lfs_block_t block,
                    lfs_off_t off,
                    void* buffer,
                    lfs_size_t size) {
  auto* fs = static_cast<LittleFs*>(c->context);
  return fs->read(block, off, buffer, size);
}

static int lfs_write(const struct lfs_config* c,
                     lfs_block_t block,
                     lfs_off_t off,
                     const void* buffer,
                     lfs_size_t size) {
  g_tls_lfs_write_blks += (size / c->prog_size);
  auto* fs = static_cast<LittleFs*>(c->context);
  return fs->write(block, off, buffer, size);
}

static int lfs_erase(const struct lfs_config* c, lfs_block_t block) {
  return LFS_ERR_OK;
}

static int lfs_sync(const struct lfs_config* c) {
  auto* fs = static_cast<LittleFs*>(c->context);
  return fs->sync();
}

static mtx_t lfs_mutex_ = MTX_INIT;
static int lfs_lock(const struct lfs_config *c) __TA_ACQUIRE(&lfs_mutex_) {
  mtx_lock(&lfs_mutex_);
  return 0;
}

static int lfs_unlock(const struct lfs_config *c) __TA_RELEASE(&lfs_mutex_) {
  mtx_unlock(&lfs_mutex_);
  return 0;
}

#ifndef LITTLEFS_FAST_READ
// Without LITTLEFS_FAST_READ (the production line, venus-hee): littlefs as
// nebula ships it -- 4 KiB blocks, read and written one block per FIFO
// transaction.

zx_status_t LittleFs::MountAndServe(const options_t* options,
                                    async_t* async,
                                    zx::channel mount_channel) {

  if (options->verbose) {
    fxl::LogSettings log_settings = fxl::GetLogSettings();
    log_settings.min_log_level = static_cast<fxl::LogSeverity>(-1);
    fxl::SetLogSettings(log_settings);
  }

  enable_lfs_metrics = options->collect_metrics;

  int ret = lfs_mount(&lfs_, &cfg_);
  if (ret < 0) {
    FXL_LOG(ERROR) << "failed to mount filesystem: " << ret;
    return ZX_ERR_INTERNAL;
  }

  auto status = VnodeDir::Alloc(&root_dir_, &lfs_, fbl::String("."));
  if (status != ZX_OK) {
    return status;
  }

  SetReadonly(options->readonly);
  set_async(async);

  return ServeDirectory(root_dir_, fbl::move(mount_channel));
}

zx_status_t LittleFs::Format(uint32_t block_size) {
  if (block_size != 0 && block_size != kBlockSize) {
    FXL_LOG(ERROR) << "this littlefs formats only " << kBlockSize << "-byte blocks";
    return ZX_ERR_NOT_SUPPORTED;
  }
  int ret = lfs_format(&lfs_, &cfg_);
  if (ret < 0) {
    FXL_LOG(ERROR) << "failed to format filesystem: " << ret;
    return ZX_ERR_INTERNAL;
  }

  return ZX_OK;
}

zx_status_t LittleFs::Create(fbl::unique_ptr<Bcache> bc,
                             std::unique_ptr<LittleFs>* out) {
  auto fs = std::make_unique<LittleFs>();
  if (!fs) {
    return ZX_ERR_NO_MEMORY;
  }

  zx_status_t status;
  if ((status = MappedVmo::Create(kBlockSize, "read_buffer", &fs->read_vmo_)) !=
      ZX_OK) {
    FXL_LOG(ERROR) << "failed to create read VMO: " << status;
    return status;
  }

  if ((status = bc->AttachVmo(fs->read_vmo_->GetVmo(), &fs->read_vmoid_)) !=
      ZX_OK) {
    FXL_LOG(ERROR) << "failed to attach write VMO: " << status;
    return status;
  }

  if ((status = MappedVmo::Create(kBlockSize, "write_buffer",
                                  &fs->write_vmo_)) != ZX_OK) {
    FXL_LOG(ERROR) << "failed to create write VMO: " << status;
    return status;
  }

  if ((status = bc->AttachVmo(fs->write_vmo_->GetVmo(), &fs->write_vmoid_)) !=
      ZX_OK) {
    FXL_LOG(ERROR) << "failed to attach write VMO: " << status;
    return status;
  }

  fs->cfg_.context = fs.get();
  fs->cfg_.read = lfs_read;
  fs->cfg_.prog = lfs_write;
  fs->cfg_.erase = lfs_erase;
  fs->cfg_.sync = lfs_sync;
  fs->cfg_.lock = lfs_lock;
  fs->cfg_.unlock = lfs_unlock;
  fs->cfg_.read_size = kBlockSize;
  fs->cfg_.prog_size = kBlockSize;
  fs->cfg_.block_size = kBlockSize;
  fs->cfg_.block_count = bc->Maxblk();
  fs->cfg_.cache_size = kBlockSize;
  fs->cfg_.lookahead_size = 32 * 1024;
  fs->cfg_.block_cycles = -1;  // disable wear leveling
  fs->bc_ = fbl::move(bc);

  *out = fbl::move(fs);
  return ZX_OK;
}

int LittleFs::read(lfs_block_t block,
                   lfs_off_t off,
                   void* buffer,
                   lfs_size_t size) {
  zx_status_t status;
  fs::ReadTxn<kBlockSize, Bcache> txn(bc_.get());
  txn.Enqueue(read_vmoid_, /*vmo_offset=*/0, block, /*nblocks=*/1);
  if ((status = txn.Flush()) != ZX_OK) {
    FXL_LOG(ERROR) << "failed to read block " << block << ": " << status;
    return LFS_ERR_IO;
  }

  memcpy(buffer, static_cast<uint8_t*>(read_vmo_->GetData()) + off, size);
  return LFS_ERR_OK;
}

int LittleFs::write(lfs_block_t block,
                    lfs_off_t off,
                    const void* buffer,
                    lfs_size_t size) {
  memcpy(static_cast<uint8_t*>(write_vmo_->GetData()) + off, buffer, size);

  zx_status_t status;
  fs::WriteTxn<kBlockSize, Bcache> txn(bc_.get());
  txn.Enqueue(write_vmoid_, /*vmo_offset=*/0, block, /*nblocks=*/1);
  if ((status = txn.Flush()) != ZX_OK) {
    FXL_LOG(ERROR) << "failed to write block " << block << ": " << status;
    return LFS_ERR_IO;
  }

  return LFS_ERR_OK;
}

#else  // LITTLEFS_FAST_READ
// LITTLEFS_FAST_READ (set for the dev line, venus-ci), built for read speed
// (OT-268): a block cache with read-ahead below littlefs, and any
// power-of-two block size up to kMaxBlockSize, taken from the filesystem
// being mounted. littlefs walks a file's skip-list for every block a read
// enters (see LFS_OTG_CTZ_HINT in third_party/littlefs, which cuts most of
// those walks); bigger blocks make both the walks and the reads fewer. The
// production 4 KiB format still mounts.

// Out-of-class definitions: the members are bound to references (assign,
// std::min), which pre-C++17 makes them odr-used.
constexpr uint32_t LittleFs::kCacheBlocks;
constexpr uint32_t LittleFs::kReadaheadBlocks;
constexpr lfs_block_t LittleFs::kNoBlock;
constexpr uint32_t LittleFs::kMaxBlockSize;
constexpr uint32_t LittleFs::kMaxCacheSize;
constexpr uint32_t LittleFs::kDefaultBlockSize;

// Block sizes a mount tries, most likely first. A wrong size fails the mount
// cleanly: littlefs checks the superblock's block size against its config.
static constexpr uint32_t kMountBlockSizes[] = {
    65536, 4096, 262144, 1048576, 131072, 524288, 32768, 16384, 8192,
};

void LittleFs::Configure(uint32_t block_size, uint32_t block_count) {
  cfg_.read_size = kBlockSize;
  cfg_.prog_size = kBlockSize;
  cfg_.block_size = block_size;
  cfg_.block_count = block_count;  // 0: the superblock's, at mount
  cfg_.cache_size = std::min(block_size, kMaxCacheSize);
  cfg_.lookahead_size = 32 * 1024;
  cfg_.block_cycles = -1;  // disable wear leveling
}

zx_status_t LittleFs::MountAndServe(const options_t* options,
                                    async_t* async,
                                    zx::channel mount_channel) {

  if (options->verbose) {
    fxl::LogSettings log_settings = fxl::GetLogSettings();
    log_settings.min_log_level = static_cast<fxl::LogSeverity>(-1);
    fxl::SetLogSettings(log_settings);
  }

  enable_lfs_metrics = options->collect_metrics;

  int ret = LFS_ERR_INVAL;
  for (uint32_t block_size : kMountBlockSizes) {
    Configure(block_size, 0);
    if ((ret = lfs_mount(&lfs_, &cfg_)) == LFS_ERR_OK) {
      FXL_LOG(INFO) << "littlefs: mounted, " << block_size << "-byte blocks";
      break;
    }
  }
  if (ret < 0) {
    FXL_LOG(ERROR) << "failed to mount filesystem: " << ret;
    return ZX_ERR_INTERNAL;
  }

  auto status = VnodeDir::Alloc(&root_dir_, &lfs_, fbl::String("."));
  if (status != ZX_OK) {
    return status;
  }

  SetReadonly(options->readonly);
  set_async(async);

  return ServeDirectory(root_dir_, fbl::move(mount_channel));
}

zx_status_t LittleFs::Format(uint32_t block_size) {
  if (block_size == 0)
    block_size = kDefaultBlockSize;
  if (block_size < kBlockSize || block_size > kMaxBlockSize ||
      (block_size & (block_size - 1)) != 0) {
    FXL_LOG(ERROR) << "unsupported block size " << block_size;
    return ZX_ERR_INVALID_ARGS;
  }
  Configure(block_size,
            static_cast<uint32_t>(uint64_t{bc_->Maxblk()} * kBlockSize / block_size));
  int ret = lfs_format(&lfs_, &cfg_);
  if (ret < 0) {
    FXL_LOG(ERROR) << "failed to format filesystem: " << ret;
    return ZX_ERR_INTERNAL;
  }

  return ZX_OK;
}

zx_status_t LittleFs::Create(fbl::unique_ptr<Bcache> bc,
                             std::unique_ptr<LittleFs>* out) {
  auto fs = std::make_unique<LittleFs>();
  if (!fs) {
    return ZX_ERR_NO_MEMORY;
  }

  zx_status_t status;
  if ((status = MappedVmo::Create(kCacheBlocks * kBlockSize, "block_cache",
                                  &fs->cache_vmo_)) != ZX_OK) {
    FXL_LOG(ERROR) << "failed to create block cache VMO: " << status;
    return status;
  }

  if ((status = bc->AttachVmo(fs->cache_vmo_->GetVmo(), &fs->cache_vmoid_)) !=
      ZX_OK) {
    FXL_LOG(ERROR) << "failed to attach block cache VMO: " << status;
    return status;
  }
  fs->cache_tag_.assign(kCacheBlocks, kNoBlock);

  // littlefs programs at most one cache's worth at a time.
  if ((status = MappedVmo::Create(kMaxCacheSize, "write_buffer",
                                  &fs->write_vmo_)) != ZX_OK) {
    FXL_LOG(ERROR) << "failed to create write VMO: " << status;
    return status;
  }

  if ((status = bc->AttachVmo(fs->write_vmo_->GetVmo(), &fs->write_vmoid_)) !=
      ZX_OK) {
    FXL_LOG(ERROR) << "failed to attach write VMO: " << status;
    return status;
  }

  fs->cfg_.context = fs.get();
  fs->cfg_.read = lfs_read;
  fs->cfg_.prog = lfs_write;
  fs->cfg_.erase = lfs_erase;
  fs->cfg_.sync = lfs_sync;
  fs->cfg_.lock = lfs_lock;
  fs->cfg_.unlock = lfs_unlock;
  fs->Configure(kBlockSize, bc->Maxblk());
  fs->bc_ = fbl::move(bc);

  *out = fbl::move(fs);
  return ZX_OK;
}

// Reads go through a direct-mapped cache of 4 KiB device blocks, whatever the
// filesystem's block size. A miss reads the device blocks the request needs
// in one transaction -- kReadaheadBlocks of them if the block before is
// cached, which is what a sequential read looks like.
int LittleFs::read(lfs_block_t block,
                   lfs_off_t off,
                   void* buffer,
                   lfs_size_t size) {
  uint64_t byte = uint64_t{block} * cfg_.block_size + off;
  uint8_t* out = static_cast<uint8_t*>(buffer);
  const uint32_t devblocks = bc_->Maxblk();
  while (size > 0) {
    const uint32_t dev = static_cast<uint32_t>(byte / kBlockSize);
    const uint32_t in = static_cast<uint32_t>(byte % kBlockSize);
    const uint32_t n = std::min<uint32_t>(size, kBlockSize - in);
    const uint32_t slot = dev % kCacheBlocks;
    if (cache_tag_[slot] != dev) {
      uint32_t count = (in + size + kBlockSize - 1) / kBlockSize;
      if (dev > 0 && cache_tag_[(dev - 1) % kCacheBlocks] == dev - 1)
        count = std::max(count, kReadaheadBlocks);
      count = std::min(count, kCacheBlocks - slot);  // no wrap
      count = std::min(count, devblocks - dev);
      zx_status_t status;
      fs::ReadTxn<kBlockSize, Bcache> txn(bc_.get());
      txn.Enqueue(cache_vmoid_, /*vmo_offset=*/slot, dev, count);
      if ((status = txn.Flush()) != ZX_OK) {
        FXL_LOG(ERROR) << "failed to read blocks " << dev << "+" << count
                       << ": " << status;
        for (uint32_t i = 0; i < count; i++)
          cache_tag_[slot + i] = kNoBlock;  // contents unknown now
        return LFS_ERR_IO;
      }
      for (uint32_t i = 0; i < count; i++)
        cache_tag_[slot + i] = dev + i;
    }
    memcpy(out, CacheSlot(slot) + in, n);
    out += n;
    byte += n;
    size -= n;
  }
  return LFS_ERR_OK;
}

// Writes go straight to the device -- littlefs programs whole 4 KiB units, its
// prog_size -- and update any cached copy, so the cache never holds anything
// the device does not.
int LittleFs::write(lfs_block_t block,
                    lfs_off_t off,
                    const void* buffer,
                    lfs_size_t size) {
  const uint64_t byte = uint64_t{block} * cfg_.block_size + off;
  if (byte % kBlockSize != 0 || size % kBlockSize != 0 || size > kMaxCacheSize) {
    FXL_LOG(ERROR) << "unaligned program of " << size << " bytes at " << byte;
    return LFS_ERR_INVAL;
  }
  const uint32_t dev = static_cast<uint32_t>(byte / kBlockSize);
  const uint32_t count = size / kBlockSize;
  memcpy(write_vmo_->GetData(), buffer, size);

  zx_status_t status;
  fs::WriteTxn<kBlockSize, Bcache> txn(bc_.get());
  txn.Enqueue(write_vmoid_, /*vmo_offset=*/0, dev, count);
  status = txn.Flush();
  for (uint32_t i = 0; i < count; i++) {
    const uint32_t slot = (dev + i) % kCacheBlocks;
    if (cache_tag_[slot] != dev + i)
      continue;
    if (status == ZX_OK) {
      memcpy(CacheSlot(slot), static_cast<const uint8_t*>(buffer) + i * kBlockSize,
             kBlockSize);
    } else {
      cache_tag_[slot] = kNoBlock;  // what the device holds is unknown
    }
  }
  if (status != ZX_OK) {
    FXL_LOG(ERROR) << "failed to write blocks " << dev << "+" << count << ": "
                   << status;
    return LFS_ERR_IO;
  }
  return LFS_ERR_OK;
}

#endif  // LITTLEFS_FAST_READ

int LittleFs::sync() {
  int ret = bc_->Sync();
  if (ret < 0) {
    FXL_LOG(ERROR) << "failed to sync block device: " << ret;
    return LFS_ERR_IO;
  }

  return LFS_ERR_OK;
}

}  // namespace littlefs