// SPDX-License-Identifier: BSD-3-Clause

#pragma once

#include <fs/vfs.h>
#include <fs/vnode.h>
#include <memory>
#include <string>
#ifdef LITTLEFS_FAST_READ
#include <vector>
#endif

#include "garnet/lib/littlefs/bcache.h"
#include "garnet/lib/littlefs/vnode.h"
#include "third_party/littlefs/lfs.h"

namespace littlefs {

typedef struct options {
  bool readonly;
  bool verbose;
  bool collect_metrics;
} options_t;

class LittleFs : public fs::Vfs {
 public:
  static zx_status_t Create(fbl::unique_ptr<Bcache> bc,
                            std::unique_ptr<LittleFs>* out);

  zx_status_t MountAndServe(const options_t* options,
                            async_t* async,
                            zx::channel mount_channel);

#ifdef LITTLEFS_FAST_READ
  // block_size 0 formats with the default (littlefs_venus_ci.cpp).
  zx_status_t Format(uint32_t block_size = 0);
#else
  zx_status_t Format();
#endif

  // hooks to lfs operations
  int read(lfs_block_t block, lfs_off_t off, void* buffer, lfs_size_t size);
  int write(lfs_block_t block,
            lfs_off_t off,
            const void* buffer,
            lfs_size_t size);
  int sync();

 private:
  lfs_t lfs_;
  lfs_config cfg_;
  fbl::unique_ptr<Bcache> bc_;
  fbl::RefPtr<VnodeDir> root_dir_;

  fbl::unique_ptr<MappedVmo> read_vmo_;
  fbl::unique_ptr<MappedVmo> write_vmo_;
#ifndef LITTLEFS_FAST_READ
  vmoid_t read_vmoid_;
#endif
  vmoid_t write_vmoid_;
#ifdef LITTLEFS_FAST_READ
  // The venus-ci server's block cache and block sizes (littlefs_venus_ci.cpp):
  // venus-hee's members above are kept as they were, and its read_vmo_ unused.
  static constexpr uint32_t kCacheBlocks = 2048;      // 8 MiB of 4 KiB blocks
  static constexpr uint32_t kReadaheadBlocks = 256;   // 1 MiB
  static constexpr lfs_block_t kNoBlock = UINT32_MAX;
  static constexpr uint32_t kMaxBlockSize = 1 << 20;
  static constexpr uint32_t kMaxCacheSize = 64 * 1024;
  static constexpr uint32_t kDefaultBlockSize = 64 * 1024;
  void Configure(uint32_t block_size, uint32_t block_count);
  uint8_t* CacheSlot(uint32_t slot) {
    return static_cast<uint8_t*>(cache_vmo_->GetData()) + slot * kBlockSize;
  }

  fbl::unique_ptr<MappedVmo> cache_vmo_;
  vmoid_t cache_vmoid_;
  std::vector<lfs_block_t> cache_tag_;  // device block held by each slot, or kNoBlock
#endif
};

}  // namespace littlefs