---
type: "Reference"
title: "C FFI & C++ Header-Only API"
description: "Documents the public C FFI (oifs.h) and modern C++17/20 header-only API (oifs.hpp): opaque handles, error codes, sync/async operations, PinnableSlice zero-copy views, co_await integration, WriteBatch, auto-grow, Zstd dictionaries, and version handshake."
tags: ["ffi", "c-api", "cpp-api", "async", "zero-copy", "pinnable-slice", "write-batch", "auto-grow"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-b74bd574146fa2bcf5a3aea3
    resource: repo://include/oifs.hpp
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# C FFI & C++17/20 API Surface

The OIFS storage engine exports a **public C FFI** ([`include/oifs.h`](repo://include/oifs.h), [`src/ffi.rs`](repo://src/ffi.rs), [`src/ffi_shared.rs`](repo://src/ffi_shared.rs)) and a **header-only C++17/20 RAII wrapper** ([`include/oifs.hpp`](repo://include/oifs.hpp)). Together they expose the engine to C, C++, Python, Go, Rust, and any language that can call C ABI functions.

This page documents:
- Opaque handle types and ownership model
- Synchronous and asynchronous I/O operations
- `PinnableSlice` zero-copy memory-mapped reads
- `co_await` integration for C++20 coroutines
- C++ RAII wrappers with move semantics
- Error code conventions
- Write batching, auto-grow, Zstd dictionaries, and online maintenance
- Daemonless shared-disk multi-process API

---

## Opaque Handle Model

All public C API functions operate on opaque pointers. The Rust-side definitions live in [`src/ffi.rs#L11-L25`](repo://src/ffi.rs#L11-L25):

```rust
pub struct OIFSHandle {
    pub dm: DiskManager,
    pub fuse_state: std::sync::OnceLock<crate::fuse::OifsFuseState>,
}
```

In C ([`include/oifs.h#L52`](repo://include/oifs.h#L52)):
```c
typedef struct OIFSHandle OIFSHandle;
```

Additional opaque handles:
| Handle | Purpose |
|--------|---------|
| `OIFSHandle` | Filesystem instance (wraps `DiskManager` + lazily-initialized FUSE dispatcher) |
| `OIFSReadSession` | Amortized read lock + inode cache for batch reads (`Arc`-protected lifetime) |
| `OIFSFileHandle` | Pinned file within a read session (zero `RwLock` overhead, `Arc`-kept session) |
| `OIFSAsyncFuture` | In-flight async operation (inline fast-path or background pool) |
| `OIFSPinnedBlock` | Block-pin token for `FileIo` cached page pins (release with `oifs_pinned_block_free`) |
| `OIFSFilterConfig` | SIMD pre-compression filter pipeline config |
| `OIFSWriteBatch` | Explicit multi-operation atomic write batch builder |
| `OIFSSharedVolume` | Daemonless shared-disk multi-process volume |
| `OIFSSharedFileReader` | Thread-safe shared reader lease on a shared volume |
| `OIFSSharedFileWriter` | Single-thread exclusive writer lease on a shared volume |
| `OIFSSharedImagePool` | 64-shard bounded-FD handle pool for shared volumes |

### Handle-Isolated Error State

Each `OIFSHandle` maintains its own thread-local `last_error` via a `RefCell` slot (`FFI_LAST_ERROR`) and an atomic counter (`FFI_ACTIVE_ERROR_THREADS`). Successful calls clear it; failures populate it. Retrieve with `oifs_last_error`. This avoids global `errno` races in multithreaded hosts ([`src/ffi.rs#L25-L55`](repo://src/ffi.rs#L25-L55)).

---

## C FFI: Complete API Surface

### Version & Compatibility Handshake
```c
uint32_t oifs_version_major(void);
uint32_t oifs_version_minor(void);
uint32_t oifs_version_patch(void);
uint64_t oifs_version_code(void);
const char* oifs_version_string(void);

#define OIFS_VERSION_COMPAT_OK       0
#define OIFS_VERSION_COMPAT_WARN     1
#define OIFS_VERSION_COMPAT_ERR     -1
int32_t oifs_check_version(uint32_t req_major, uint32_t req_minor, uint32_t req_patch);
int32_t oifs_loaded_path(char* buf, size_t buf_size);
```
Policy: **block older versions, permit newer versions** ([`include/oifs.h#L600-L645`](repo://include/oifs.h#L600-L645)). Returns `0` (exact match), `1` (newer library loaded, warn but allowed), `-1` (older incompatible library, blocked). `OIFS_CHECK_VERSION()` macro evaluates against compile-time header constants.

### Lifecycle & Open Modes
```c
/* Standalone direct access */
OIFSHandle* oifs_open(const char* path, uint64_t size);
OIFSHandle* oifs_open_with_password(const char* path, uint64_t size, const char* password);
OIFSHandle* oifs_open_with_options(const char* path, uint64_t size, const char* password,
                                   uint8_t storage_mode, uint8_t journaled);
OIFSHandle* oifs_open_with_cipher(const char* path, uint64_t size, const char* password,
                                  uint8_t storage_mode, uint8_t journaled, uint8_t cipher);
OIFSHandle* oifs_open_read_only(const char* path, const char* password, uint8_t storage_mode);

/* Session registry reuse (IPC / local / network) */
OIFSHandle* oifs_get_or_open(const char* path, uint64_t size);
OIFSHandle* oifs_get_or_open_with_password(const char* path, uint64_t size, const char* password);

/* Registry management */
int32_t oifs_session_unregister(const char* path);
void oifs_session_clear_registry(void);

void oifs_close(OIFSHandle* handle);
int32_t oifs_is_read_only(const OIFSHandle* handle);
int32_t oifs_encryption_cipher(const OIFSHandle* handle);  // returns 0=unencrypted, 1/2=XChaCha20, 3=AES256-GCM v3
```

Storage modes: `OIFS_STORAGE_MODE_MMAP (0)` or `OIFS_STORAGE_MODE_FILE_IO (1)`.  
Durability modes: `OIFS_DURABILITY_LAZY (0)`, `OIFS_DURABILITY_RANGE_ASYNC (1)`, `OIFS_DURABILITY_STRICT (2)`.  
Ciphers: `OIFS_CIPHER_DEFAULT (0)`, `OIFS_CIPHER_XCHACHA20_POLY1305 (2)`, `OIFS_CIPHER_AES256_GCM (3)`.

### Directory Operations
```c
int32_t oifs_ls(OIFSHandle* handle, ListCallback cb, void* user_data);
int32_t oifs_ls_dir(OIFSHandle* handle, const char* path, ListCallback cb, void* user_data);
int32_t oifs_mkdir(OIFSHandle* handle, const char* path);
```
`ListCallback` signature: `void (*)(const char* name, uint64_t size, uint64_t mtime, void* user_data)`.

### File Operations & Metadata
```c
int32_t oifs_create_file(OIFSHandle* handle, const char* path);
int32_t oifs_create_or_open_file(OIFSHandle* handle, const char* path);
int32_t oifs_delete_file(OIFSHandle* handle, const char* path);
int32_t oifs_rename(OIFSHandle* handle, const char* old_path, const char* new_path);

typedef struct {
    uint64_t inode_id;
    uint64_t size;
    uint64_t compressed_size;
    uint64_t created_at;
    uint64_t modified_at;
    uint8_t is_dir;
    uint8_t encrypted;
    uint8_t seekable_64k;
    uint8_t filter_typesize;
    uint8_t filter_delta;
    uint8_t filter_shuffle;
    uint8_t filter_bitshuffle;
    uint8_t _pad;
} OIFSFileStat;

int32_t oifs_stat(OIFSHandle* handle, const char* path, OIFSFileStat* out_stat);
int32_t oifs_exists(OIFSHandle* handle, const char* path);  // 1=exists, 0=not, -1=error
```

### Synchronous I/O
```c
int64_t oifs_read_at(OIFSHandle* handle, const char* filename, uint64_t offset,
                     uint8_t* buf, uint64_t buf_size);
int64_t oifs_read_file(OIFSHandle* handle, const char* filename, uint8_t* buf, uint64_t buf_size);
int32_t oifs_write_file(OIFSHandle* handle, const char* filename, const uint8_t* buf, uint64_t buf_size);
int32_t oifs_truncate_file(OIFSHandle* handle, const char* filename, uint64_t new_size);
```

### Write Policies & Extended Write
```c
#define OIFS_WRITE_POLICY_DEFAULT       0x00
#define OIFS_WRITE_POLICY_RAW           0x01
#define OIFS_WRITE_POLICY_STREAM        0x02
#define OIFS_WRITE_POLICY_SEEKABLE_64K  0x08

int32_t oifs_write_file_with_policy(OIFSHandle* handle, const char* filename, uint64_t offset,
                                    const uint8_t* buf, uint64_t buf_size,
                                    uint32_t policy_flags, int32_t zstd_level);

int32_t oifs_write_file_with_filters(OIFSHandle* handle, const char* path, uint64_t offset,
                                     const uint8_t* buf, uint64_t buf_size,
                                     uint32_t policy_flags, int32_t zstd_level,
                                     const OIFSFilterConfig* filter_cfg);
```

### Direct Inode & Scatter-Gather Batch Read
```c
int64_t oifs_resolve_path(OIFSHandle* handle, const char* path);
int64_t oifs_create_file_with_data(OIFSHandle* handle, const char* path,
                                   const uint8_t* buf, uint64_t buf_size,
                                   uint32_t policy_flags, int32_t zstd_level);
int64_t oifs_read_at_inode(OIFSHandle* handle, uint64_t inode_id, uint64_t offset,
                           uint8_t* buf, uint64_t buf_size);

typedef struct {
    uint64_t inode_id;
    uint64_t offset;
    uint8_t* buf;
    uint64_t buf_size;
    int64_t result;
} OIFSReadBatchItem;

int32_t oifs_read_at_batch(OIFSHandle* handle, OIFSReadBatchItem* items, size_t count);
```

### Shared Read Session, Pinned File Handle & True Zero-Copy Mmap View
```c
OIFSReadSession* oifs_begin_read(OIFSHandle* handle);
void oifs_end_read(OIFSReadSession* session);

OIFSFileHandle* oifs_session_open_file(const OIFSReadSession* session, const char* path);
OIFSFileHandle* oifs_session_open_inode(const OIFSReadSession* session, uint64_t inode_id);
void oifs_file_close(OIFSFileHandle* file);

uint64_t oifs_file_size(const OIFSFileHandle* file);
uint64_t oifs_file_inode_id(const OIFSFileHandle* file);
int64_t oifs_file_read_at(const OIFSFileHandle* file, uint64_t offset,
                          uint8_t* buf, uint64_t buf_size);

/* True Zero-Copy (Mmap-only) */
int32_t oifs_file_mmap_slice(const OIFSFileHandle* file, uint64_t offset, uint64_t max_len,
                             const uint8_t** out_ptr, uint64_t* out_len);
/* Returns 0: zero-copy succeeded, *out_ptr valid while file/session open.
 *         1: zero-copy unavailable (FileIo, compressed, encrypted, sparse, non-contiguous).
 *        -1: error.
 */

/* Unified Zero-Copy: Mmap direct slice OR FileIo single-block Arc pin */
int32_t oifs_file_pin_slice(const OIFSFileHandle* file, uint64_t offset, uint64_t max_len,
                            const uint8_t** out_ptr, uint64_t* out_len,
                            OIFSPinnedBlock** out_pin);
/* Returns 0: zero-copy succeeded. If *out_pin != NULL (FileIo cached page),
 * caller MUST release with oifs_pinned_block_free(). If *out_pin == NULL (Mmap),
 * valid while file/session open.
 *         1: zero-copy unavailable; fall back to oifs_file_read_at.
 *        -1: error.
 */
void oifs_pinned_block_free(OIFSPinnedBlock* pin);  // no-op if NULL
```

### Asynchronous I/O & Group-Commit Write Engine
```c
OIFSAsyncFuture* oifs_read_at_async(OIFSHandle* handle, uint64_t inode_id, uint64_t offset,
                                    uint8_t* buf, uint64_t buf_size);
OIFSAsyncFuture* oifs_create_file_with_data_async(OIFSHandle* handle, const char* path,
                                                  const uint8_t* buf, uint64_t buf_size,
                                                  uint32_t policy_flags, int32_t zstd_level);
OIFSAsyncFuture* oifs_write_file_async(OIFSHandle* handle, const char* path, uint64_t offset,
                                       const uint8_t* buf, uint64_t buf_size,
                                       uint32_t policy_flags, int32_t zstd_level);
OIFSAsyncFuture* oifs_flush_async(OIFSHandle* handle);

int32_t oifs_async_poll(const OIFSAsyncFuture* fut);    // 1=ready, 0=pending, -1=invalid
int64_t oifs_async_wait(OIFSAsyncFuture* fut);          // blocks until complete, returns result
int32_t oifs_async_last_error(const OIFSAsyncFuture* fut, char* buf, uint32_t buf_size);
void oifs_async_free(OIFSAsyncFuture* fut);             // drop barrier: waits for in-flight write to finish

/* Callback variants */
int32_t oifs_read_at_async_cb(OIFSHandle* handle, uint64_t inode_id, uint64_t offset,
                              uint64_t len, OifsAsyncReadCallback cb, void* user_data);
int32_t oifs_create_file_with_data_async_cb(OIFSHandle* handle, const char* path,
                                            const uint8_t* buf, uint64_t buf_size,
                                            uint32_t policy_flags, int32_t zstd_level,
                                            OifsAsyncStatusCallback cb, void* user_data);
```
**Inline Fast-Path**: Hot cache/mmap hits complete immediately on the calling thread (`oifs_async_poll == 1`, zero thread switch). Cold reads and compressed/encrypted decodes execute on the persistent background pool.  
**Group Commit**: Concurrent async writes under `OIFS_DURABILITY_STRICT` share a single physical sync barrier per batch.  
**Use-After-Free Safe**: `oifs_async_free` waits for any in-flight write to the caller's buffer to finish before returning.

### FUSE Kernel Protocol Dispatcher
```c
int64_t oifs_fuse_dispatch_frame(OIFSHandle* handle, const uint8_t* req_buf, size_t req_len,
                                 uint8_t* resp_buf, size_t resp_cap);
```
Dispatches raw FUSE Kernel ABI v7.28 request frames. Open FUSE file/directory handles (`fh`) persist across calls. Read-only handles reject mutating opcodes with `-EROFS`.

### SIMD Numeric Pre-Compression Filters
```c
typedef struct {
    uint8_t typesize;   /* 1, 2, 4, or 8; 0 = disabled */
    uint8_t delta;      /* non-zero to enable first-order delta encoding */
    uint8_t shuffle;    /* non-zero to enable byte shuffle */
    uint8_t bitshuffle; /* non-zero to enable bit shuffle */
} OIFSFilterConfig;

int64_t oifs_create_file_with_data_filtered(OIFSHandle* handle, const char* path,
                                            const uint8_t* buf, uint64_t buf_size,
                                            uint32_t policy_flags, int32_t zstd_level,
                                            const OIFSFilterConfig* filter_cfg);
int32_t oifs_write_file_with_filters(...);  // same as above, for writes
```

### Cross-Image CoW Clone, 3-Tier Fast Transfer & Sub-Range Splice
```c
#define OIFS_CLONE_METHOD_APFS_CLONEFILE    0
#define OIFS_CLONE_METHOD_LINUX_FICLONE     1
#define OIFS_CLONE_METHOD_STANDARD_COPY     2

#define OIFS_TRANSFER_METHOD_REFLINK        0
#define OIFS_TRANSFER_METHOD_COPY_FILE_RANGE 1
#define OIFS_TRANSFER_METHOD_RAW_BLOCK_COPY  2
#define OIFS_TRANSFER_METHOD_LOGICAL_REENCODE 3

#define OIFS_TRANSFER_FLAG_MOVE             0x01
#define OIFS_TRANSFER_FLAG_OVERWRITE        0x02

#define OIFS_SPLICE_TRIM_KEEP               0
#define OIFS_SPLICE_TRIM_PUNCH_HOLE         1
#define OIFS_SPLICE_TRIM_COLLAPSE           2

typedef struct { ... } OIFSTransferStats;   // src_inode, dst_inode, logical/physical bytes, extents, method
typedef struct { ... } OIFSSpliceStats;     // src/dst inodes, bytes_spliced, logical_rmw_bytes, body_fast_path, physical, extents, src_blocks_freed, method

int32_t oifs_clone_image(const char* src_path, const char* dst_path, uint8_t* out_method);
int32_t oifs_transfer_file_to(OIFSHandle* src_handle, const char* src_path,
                              OIFSHandle* dst_handle, const char* dst_path,
                              uint32_t flags, OIFSTransferStats* out_stats);
int32_t oifs_splice_range_to(OIFSHandle* src_handle, uint64_t src_inode, uint64_t src_off,
                             OIFSHandle* dst_handle, uint64_t dst_inode, uint64_t dst_off,
                             uint64_t len, uint8_t trim_mode, OIFSSpliceStats* out_stats);
```

### Online Maintenance & Diagnostics
```c
typedef struct { ... } OIFSFsckReport;          // is_clean, orphan_inodes, leaked_blocks, missing_blocks, cross_linked_blocks
typedef struct { ... } OIFSFragmentationStats;  // total/used/free blocks, free_runs, largest_free_run, avg_gap, frag_ratio
typedef struct { ... } OIFSDefragStats;         // files_processed, bytes_moved, blocks_freed, frag_before/after

int32_t oifs_verify_integrity(OIFSHandle* handle, OIFSFsckReport* out_report);
int32_t oifs_analyze_fragmentation(OIFSHandle* handle, OIFSFragmentationStats* out_stats);
int32_t oifs_defragment(OIFSHandle* handle, OIFSDefragStats* out_stats);
```

### Dynamic Auto-Grow, Online Resize & Vacuum
```c
#define OIFS_RESIZE_METHOD_NO_OP           0
#define OIFS_RESIZE_METHOD_IN_PLACE        1
#define OIFS_RESIZE_METHOD_ATOMIC_RELAYOUT 2

typedef struct {
    uint8_t enabled;
    uint8_t allow_relayout;
    uint8_t _pad[6];
    double growth_factor;
    uint64_t min_increment_bytes;
    uint64_t max_size_bytes;
} OIFSAutoGrowConfig;

typedef struct { ... } OIFSResizeStats;   // bytes_before/after, blocks_before/after, inodes_before/after, method
typedef struct { ... } OIFSVacuumOptions; // min_headroom_bytes, min_image_bytes, headroom_percent, allow_relayout
typedef struct { ... } OIFSVacuumStats;   // bytes_before/after/reclaimed, blocks_before/after/relocated, method

int64_t oifs_image_size_bytes(const OIFSHandle* handle);
int32_t oifs_set_auto_grow(OIFSHandle* handle, const OIFSAutoGrowConfig* config);
int32_t oifs_get_auto_grow(const OIFSHandle* handle, OIFSAutoGrowConfig* out_config);
int32_t oifs_grow(OIFSHandle* handle, uint64_t new_size_bytes, OIFSResizeStats* out_stats);
int32_t oifs_resize(OIFSHandle* handle, uint64_t new_size_bytes, OIFSResizeStats* out_stats);
int32_t oifs_vacuum(OIFSHandle* handle, const OIFSVacuumOptions* options, OIFSVacuumStats* out_stats);
```

### Explicit Multi-Op Write Batch
```c
typedef struct OIFSWriteBatch OIFSWriteBatch;

typedef struct {
    uint64_t ops_executed;
    uint64_t wal_transactions;
    uint64_t created_count;
} OIFSBatchCommitResult;

OIFSWriteBatch* oifs_batch_begin(OIFSHandle* handle);
void oifs_batch_free(OIFSWriteBatch* batch);
size_t oifs_batch_len(const OIFSWriteBatch* batch);
int32_t oifs_batch_create_file_with_data(OIFSWriteBatch* batch, const char* path,
                                         const uint8_t* buf, uint64_t buf_size,
                                         uint32_t policy_flags, int32_t zstd_level,
                                         const OIFSFilterConfig* filter_cfg);
int32_t oifs_batch_mkdir(OIFSWriteBatch* batch, const char* path);
int32_t oifs_batch_delete(OIFSWriteBatch* batch, const char* path);
int32_t oifs_batch_rename(OIFSWriteBatch* batch, const char* old_path, const char* new_path);
int32_t oifs_batch_commit(OIFSWriteBatch* batch, OIFSBatchCommitResult* out_result,
                          uint64_t* out_created_inodes, size_t out_created_cap);
```

### Custom Zstd Dictionary Management & Training
```c
typedef struct { const uint8_t* data; size_t len; } OIFSByteSlice;

int64_t oifs_register_zstd_dict(OIFSHandle* handle, const uint8_t* dict_buf, size_t dict_len,
                                uint8_t set_as_default);
int32_t oifs_set_default_zstd_dict(OIFSHandle* handle, uint32_t dict_id);
int64_t oifs_default_zstd_dict_id(const OIFSHandle* handle);
int32_t oifs_unregister_zstd_dict(OIFSHandle* handle, uint32_t dict_id);
int32_t oifs_clear_zstd_dicts(OIFSHandle* handle);
int64_t oifs_registered_zstd_dict_ids(const OIFSHandle* handle, uint32_t* out_ids, size_t cap);
int64_t oifs_train_zstd_dict(const OIFSByteSlice* samples, size_t sample_count,
                             size_t max_dict_bytes, uint8_t* out_buf, size_t out_cap);
int64_t oifs_train_zstd_dict_from_dir(OIFSHandle* handle, const char* dir_path,
                                      size_t max_dict_bytes, size_t max_samples,
                                      uint8_t* out_buf, size_t out_cap);
```

### Diagnostics and Error Handling
```c
int32_t oifs_last_error(OIFSHandle* handle, char* buf, uint32_t buf_size);
/* handle may be NULL to query handleless or failed-open errors on the current thread.
 * Returns 0 on success, -1 if buf is NULL or buf_size == 0. NUL-terminated, truncates cleanly.
 */

#define OIFS_IO_BACKEND_MMAP     0
#define OIFS_IO_BACKEND_PREAD    1
#define OIFS_IO_BACKEND_IO_URING 2
int32_t oifs_set_io_backend(OIFSHandle* handle, uint8_t backend);
int32_t oifs_get_io_backend(OIFSHandle* handle);
```

### Runtime Observability Metrics, Sparse Seeking & POSIX xattrs
```c
#define OIFS_XATTR_CREATE     1
#define OIFS_XATTR_REPLACE    2
#define OIFS_XATTR_NOT_FOUND  (-2)

typedef struct { ... } OIFSLatencyStats;    // count, sum_ns, mean_ns, p50_ns, p95_ns, p99_ns, max_ns
typedef struct { ... } OIFSCacheMetrics;    // hits, misses, evictions
typedef struct { ... } OIFSMetricsSnapshot; // all latency stats + throughput + cache counters

int32_t oifs_get_metrics(const OIFSHandle* handle, OIFSMetricsSnapshot* out_metrics);
int32_t oifs_reset_metrics(OIFSHandle* handle);
int32_t oifs_set_metrics_enabled(OIFSHandle* handle, uint8_t enabled);

/* Sparse seeking (SEEK_DATA / SEEK_HOLE) */
int32_t oifs_seek_data(const OIFSHandle* handle, uint64_t inode_id, uint64_t offset, uint64_t* out_offset);
int32_t oifs_seek_hole(const OIFSHandle* handle, uint64_t inode_id, uint64_t offset, uint64_t* out_offset);
/* Returns 1 (writing *out_offset) if found, 0 if no data/hole remains before/at EOF, -1 on error. */

/* POSIX extended attributes */
int32_t oifs_set_xattr(OIFSHandle* handle, const char* path, const char* name,
                       const uint8_t* value, size_t value_len, uint32_t flags);
int64_t oifs_get_xattr(const OIFSHandle* handle, const char* path, const char* name,
                       uint8_t* out_buf, size_t out_cap);  // returns len, OIFS_XATTR_NOT_FOUND, or -1
int64_t oifs_list_xattrs(const OIFSHandle* handle, const char* path, uint8_t* out_buf, size_t out_cap);
int32_t oifs_remove_xattr(OIFSHandle* handle, const char* path, const char* name);
```

---

## Daemonless Shared-Disk Multi-Process API

Uses narrow byte-range `fcntl` locks (256-byte inode slots + bitmap/WAL region) for Local FS, NFSv3/v4, and Lustre with zero sidecar files.

```c
typedef struct OIFSSharedVolume OIFSSharedVolume;
typedef struct OIFSSharedFileReader OIFSSharedFileReader;
typedef struct OIFSSharedFileWriter OIFSSharedFileWriter;
typedef struct OIFSSharedImagePool OIFSSharedImagePool;

#define OIFS_SHARED_COHERENCE_AUTO           0
#define OIFS_SHARED_COHERENCE_LOCAL_FAST     1
#define OIFS_SHARED_COHERENCE_NETWORK_STRICT 2

#define OIFS_SHARED_OPEN_WRITE_FAIL_FAST     0
#define OIFS_SHARED_OPEN_WRITE_WAIT_TIMEOUT  1

#define OIFS_SHARED_PATH_WALK_OPTIMISTIC     0
#define OIFS_SHARED_PATH_WALK_STRICT_LOCKED  1

typedef struct {
    uint8_t coherence;                 /* OIFS_SHARED_COHERENCE_* */
    uint8_t open_write_behavior;       /* OIFS_SHARED_OPEN_WRITE_* */
    uint8_t path_walk_mode;            /* OIFS_SHARED_PATH_WALK_* */
    uint8_t durability;                /* OIFS_DURABILITY_LAZY or STRICT */
    uint8_t fadvise_dontneed_on_stale; /* 0=off, 1=on (Linux NetworkStrict) */
    uint8_t auto_grow_enabled;         /* 0=off, 1=on (InPlace only) */
    uint8_t _reserved[2];
    uint64_t lock_timeout_ms;          /* 0 uses default 10,000 ms */
    uint64_t auto_grow_max_size_bytes; /* 0 = uncapped */
} OIFSSharedDiskOptions;

typedef struct { ... } OIFSSharedVolumeMetrics; // lock_wait latency, dir cache, cow commits, orphans
typedef struct { ... } OIFSSharedPoolStats;     // open/max volumes, hits/misses/evictions
typedef struct { ... } OIFSSharedStat;          // inode_id, size, compressed_size, generation, mtime, flags

/* SharedVolume lifecycle & metadata */
OIFSSharedVolume* oifs_shared_volume_create(const char* path, uint64_t size,
                                            const char* password, uint8_t cipher,
                                            const OIFSSharedDiskOptions* opts);
OIFSSharedVolume* oifs_shared_volume_open(const char* path, const char* password,
                                          uint8_t read_only, const OIFSSharedDiskOptions* opts);
void oifs_shared_volume_close(OIFSSharedVolume* vol);
int32_t oifs_shared_volume_is_read_only(const OIFSSharedVolume* vol);
int32_t oifs_shared_volume_coherence_mode(const OIFSSharedVolume* vol);
int32_t oifs_shared_volume_metrics(const OIFSSharedVolume* vol, OIFSSharedVolumeMetrics* out);
int32_t oifs_shared_volume_reclaim_orphan_blocks(const OIFSSharedVolume* vol, uint64_t* out_reclaimed);
int32_t oifs_shared_volume_lookup(const OIFSSharedVolume* vol, const char* path, uint64_t* out_inode);
int32_t oifs_shared_volume_stat(const OIFSSharedVolume* vol, const char* path, OIFSSharedStat* out);
int32_t oifs_shared_volume_list_dir(const OIFSSharedVolume* vol, const char* path,
                                    ListCallback cb, void* user_data);
int32_t oifs_shared_volume_mkdir(const OIFSSharedVolume* vol, const char* path, uint64_t* out_inode);
int32_t oifs_shared_volume_remove(const OIFSSharedVolume* vol, const char* path);
int32_t oifs_shared_volume_rename(const OIFSSharedVolume* vol, const char* old_path, const char* new_path);

/* SharedFileReader (thread-safe shared reader lease) */
OIFSSharedFileReader* oifs_shared_volume_open_read(const OIFSSharedVolume* vol, const char* path);
OIFSSharedFileReader* oifs_shared_volume_open_read_inode(const OIFSSharedVolume* vol, uint64_t inode_id);
void oifs_shared_reader_close(OIFSSharedFileReader* reader);
uint64_t oifs_shared_reader_inode_id(const OIFSSharedFileReader* reader);
uint64_t oifs_shared_reader_size(const OIFSSharedFileReader* reader);
uint64_t oifs_shared_reader_generation(const OIFSSharedFileReader* reader);
int64_t oifs_shared_reader_read_at(const OIFSSharedFileReader* reader, uint64_t offset,
                                   uint8_t* out_buf, size_t len);

/* SharedFileWriter (single-thread exclusive writer lease; commit consumes inner writer) */
OIFSSharedFileWriter* oifs_shared_volume_open_write(const OIFSSharedVolume* vol, const char* path);
OIFSSharedFileWriter* oifs_shared_volume_open_write_inode(const OIFSSharedVolume* vol, uint64_t inode_id);
OIFSSharedFileWriter* oifs_shared_volume_create_write(const OIFSSharedVolume* vol, const char* path);
void oifs_shared_writer_close(OIFSSharedFileWriter* writer);
uint64_t oifs_shared_writer_inode_id(const OIFSSharedFileWriter* writer);
uint64_t oifs_shared_writer_base_generation(const OIFSSharedFileWriter* writer);
uint64_t oifs_shared_writer_size(const OIFSSharedFileWriter* writer);
int32_t oifs_shared_writer_set_policy(OIFSSharedFileWriter* writer, uint32_t policy_flags, int32_t zstd_level);
int32_t oifs_shared_writer_set_filters(OIFSSharedFileWriter* writer, const OIFSFilterConfig* filters);
int32_t oifs_shared_writer_write_all(OIFSSharedFileWriter* writer, const uint8_t* data, size_t len);
int32_t oifs_shared_writer_write_at(OIFSSharedFileWriter* writer, uint64_t offset,
                                    const uint8_t* data, size_t len);
int64_t oifs_shared_writer_read_at(const OIFSSharedFileWriter* writer, uint64_t offset,
                                   uint8_t* out_buf, size_t len);
int32_t oifs_shared_writer_truncate(OIFSSharedFileWriter* writer, uint64_t new_size);
int32_t oifs_shared_writer_commit(OIFSSharedFileWriter* writer, uint64_t* out_generation);
int32_t oifs_shared_writer_commit_if_generation(OIFSSharedFileWriter* writer,
                                                uint64_t expected_generation,
                                                uint64_t* out_generation);

/* SharedImagePool (64-shard bounded-FD Second-Chance Clock handle pool) */
OIFSSharedImagePool* oifs_shared_pool_new(size_t max_open_volumes,
                                          const OIFSSharedDiskOptions* default_opts);
void oifs_shared_pool_free(OIFSSharedImagePool* pool);
OIFSSharedVolume* oifs_shared_pool_get_or_open(const OIFSSharedImagePool* pool,
                                               const char* path, const char* password,
                                               uint8_t read_only);
int32_t oifs_shared_pool_evict_idle(const OIFSSharedImagePool* pool, size_t* out_evicted);
int32_t oifs_shared_pool_remove(const OIFSSharedImagePool* pool, const char* path, uint8_t read_only);
int32_t oifs_shared_pool_stats(const OIFSSharedImagePool* pool, OIFSSharedPoolStats* out_stats);
```

---

## C++17/20 Header-Only RAPI Wrapper (`include/oifs.hpp`)

All wrappers are move-only, non-copyable, and exception-safe. Errors throw `oifs::Error` (`std::runtime_error` subclass).

### Core Types & Enums
```cpp
namespace oifs {
    enum class StorageMode : uint8_t { Mmap = 0, FileIo = 1 };
    enum class IoBackend : uint8_t { Mmap = 0, Pread = 1, IoUring = 2 };
    enum class DurabilityMode : uint8_t { Lazy = 0, RangeAsync = 1, Strict = 2 };
    enum class EncryptionCipher : uint8_t { Default = 0, XChaCha20Poly1305 = 2, Aes256Gcm = 3 };
    enum class WritePolicy : uint32_t { Default = 0x00, Raw = 0x01, Stream = 0x02, Seekable64K = 0x08 };
    enum class CloneMethod : uint8_t { ApfsClonefile = 0, LinuxFiclone = 1, StandardCopy = 2 };
    enum class TransferMethod : uint8_t { Reflink = 0, CopyFileRange = 1, RawBlockCopy = 2, LogicalReencode = 3 };
    enum class SpliceTrimMode : uint8_t { Keep = 0, PunchHole = 1, CollapseRange = 2 };
    enum class ResizeMethod : uint8_t { NoOp = 0, InPlace = 1, AtomicRelayout = 2 };
    // Shared-disk enums
    enum class SharedCoherenceMode : uint8_t { Auto = 0, LocalFast = 1, NetworkStrict = 2 };
    enum class SharedOpenWriteBehavior : uint8_t { FailFastBusy = 0, WaitTimeout = 1 };
    enum class SharedPathWalkMode : uint8_t { OptimisticGeneration = 0, StrictLockedWalk = 1 };
}
```

### Helper Types
- `Span<T>` – lightweight typed non-owning contiguous span (C++17 & C++20 compatible; implicitly converts to `std::span` in C++20).
- `ByteView` – read-only view over contiguous bytes; `as_span<T>()` validates alignment and size multiple.
- `MutableByteSpan` – mutable view over contiguous bytes.
- `FilterConfig` – SIMD pre-compression pipeline builder (`numeric()`, `delta_only()`, `shuffle_only()`, `bitshuffle()`).

### `FileSystem` – Main RAII Handle
```cpp
class FileSystem {
public:
    // Open static factories
    static FileSystem open(std::string_view path, uint64_t size = 0);
    static FileSystem open_with_password(std::string_view path, uint64_t size, std::string_view password);
    static FileSystem open_with_options(std::string_view path, const OpenOptions& opts);
    static FileSystem open_read_only(std::string_view path, std::string_view password = {},
                                     StorageMode mode = StorageMode::Mmap);
    static FileSystem get_or_open(std::string_view path, uint64_t size = 0);
    static FileSystem get_or_open_with_password(std::string_view path, uint64_t size, std::string_view password);
    static bool unregister_session(std::string_view path);
    static void clear_session_registry();
    static CloneMethod clone_image(std::string_view src, std::string_view dst);

    // Lifecycle
    explicit operator bool() const noexcept;
    void close() noexcept;
    bool is_read_only() const noexcept;
    uint8_t encryption_scheme_version() const;
    std::string last_error() const;

    // Configuration
    void flush();
    void set_durability_mode(DurabilityMode mode);
    void set_file_io_cache_bytes(std::size_t bytes);
    IoBackend set_io_backend(IoBackend backend);
    IoBackend get_io_backend() const;

    // Directory ops
    void mkdir(std::string_view path);
    void delete_file(std::string_view path);
    void rename(std::string_view old_path, std::string_view new_path);
    void truncate_file(std::string_view path, uint64_t new_size);

    // Listing & metadata
    std::vector<DirEntry> ls() const;
    std::vector<DirEntry> ls(std::string_view path) const;
    FileStat stat(std::string_view path) const;
    bool exists(std::string_view path) const;
    uint64_t resolve_path(std::string_view path) const;

    // Synchronous reads
    std::vector<uint8_t> read_file(std::string_view path, std::size_t max_bytes = MAX_READ_FILE_BYTES) const;
    std::size_t read_at(std::string_view path, uint64_t offset, MutableByteSpan dst) const;
    std::size_t read_at_inode(uint64_t inode_id, uint64_t offset, MutableByteSpan dst) const;
    void read_at_batch(std::vector<OIFSReadBatchItem>& items) const;

    // Synchronous writes
    uint64_t create_file_with_data(std::string_view path, ByteView data,
                                   uint32_t policy_flags = OIFS_WRITE_POLICY_DEFAULT, int32_t zstd_level = 0,
                                   FilterConfig filter = FilterConfig::none());
    void write_file(std::string_view path, ByteView data);
    void write_file(std::string_view path, uint64_t offset, ByteView data,
                    uint32_t policy_flags = OIFS_WRITE_POLICY_DEFAULT, int32_t zstd_level = 0,
                    FilterConfig filter = FilterConfig::none());
    // Templated write_span/span/create_file_with_span overloads for typed data

    // Cross-image ops
    TransferStats transfer_file_to(std::string_view src_path, FileSystem& dst,
                                   std::string_view dst_path, TransferOptions opts = {});
    SpliceStats splice_range_to(uint64_t src_inode, uint64_t src_off, FileSystem& dst,
                                uint64_t dst_inode, uint64_t dst_off, uint64_t len,
                                SpliceOptions opts = {});

    // Online maintenance
    FsckReport verify_integrity() const;
    FragmentationStats analyze_fragmentation() const;
    DefragStats defragment();

    // Auto-grow, resize, vacuum
    uint64_t image_size_bytes() const;
    void set_auto_grow(const AutoGrowConfig& config);
    AutoGrowConfig auto_grow_config() const;
    ResizeStats grow(uint64_t new_size_bytes);
    ResizeStats resize(uint64_t new_size_bytes);
    VacuumStats vacuum(const VacuumOptions& options = {});

    // Write batch
    WriteBatch begin_write_batch();

    // Zstd dictionaries
    uint32_t register_zstd_dict(ByteView dict_bytes);
    uint32_t register_and_use_zstd_dict(ByteView dict_bytes);
    void set_default_zstd_dict(std::optional<uint32_t> dict_id);
    std::optional<uint32_t> default_zstd_dict_id() const;
    bool unregister_zstd_dict(uint32_t dict_id);
    std::vector<uint32_t> registered_zstd_dict_ids() const;
    void clear_zstd_dicts();
    static std::vector<uint8_t> train_zstd_dict(const std::vector<ByteView>& samples, std::size_t max_dict_bytes);
    std::vector<uint8_t> train_zstd_dict_from_dir(std::string_view dir_path,
                                                  std::size_t max_dict_bytes,
                                                  std::size_t max_samples = 1024) const;

    // Read sessions
    ReadSession begin_read() const;

    // Async operations (return AsyncFuture)
    AsyncFuture read_at_async(uint64_t inode_id, uint64_t offset, MutableByteSpan dst) const;
    AsyncFuture create_file_with_data_async(std::string_view path, ByteView data,
                                            uint32_t policy_flags = OIFS_WRITE_POLICY_DEFAULT, int32_t zstd_level = 0);
    AsyncFuture write_file_async(std::string_view path, uint64_t offset, ByteView data,
                                 uint32_t policy_flags = OIFS_WRITE_POLICY_DEFAULT, int32_t zstd_level = 0);
    AsyncFuture flush_async();

    // Async with C++ callbacks
    template <typename Fn>
    void read_at_async_cb(uint64_t inode_id, uint64_t offset, uint64_t len, Fn&& cb) const;
    template <typename Fn>
    void create_file_with_data_async_cb(std::string_view path, ByteView data,
                                        uint32_t policy_flags, int32_t zstd_level, Fn&& cb);

    // FUSE
    std::size_t fuse_dispatch_frame(ByteView req_frame, MutableByteSpan resp_buf) const;
    std::vector<uint8_t> fuse_dispatch_frame(ByteView req_frame) const;

    // Observability
    OIFSMetricsSnapshot metrics() const;
    void reset_metrics();
    void set_metrics_enabled(bool enabled);

    // Sparse seeking
    std::optional<uint64_t> seek_data(uint64_t inode_id, uint64_t offset) const;
    std::optional<uint64_t> seek_data(std::string_view path, uint64_t offset) const;
    std::optional<uint64_t> seek_hole(uint64_t inode_id, uint64_t offset) const;
    std::optional<uint64_t> seek_hole(std::string_view path, uint64_t offset) const;

    // POSIX xattrs
    void set_xattr(std::string_view path, std::string_view name, ByteView value, uint32_t flags = 0);
    std::optional<std::vector<uint8_t>> get_xattr(std::string_view path, std::string_view name) const;
    std::vector<std::string> list_xattrs(std::string_view path) const;
    bool remove_xattr(std::string_view path, std::string_view name);
};
```

### `ReadSession` – Amortized Read Lock
```cpp
class ReadSession {
public:
    explicit operator bool() const noexcept;
    void close() noexcept;
    FileReadHandle open_file(std::string_view path) const;
    FileReadHandle open_inode(uint64_t inode_id) const;
};
```

### `FileReadHandle` – Pinned File with Zero-Copy Access
```cpp
class FileReadHandle {
public:
    explicit operator bool() const noexcept;
    uint64_t size() const noexcept;
    uint64_t inode_id() const noexcept;
    std::size_t read_at(uint64_t offset, MutableByteSpan dst) const;
    std::optional<ByteView> try_mmap_view(uint64_t offset, uint64_t max_len) const; // Mmap-only
    std::size_t read_pinnable(uint64_t offset, uint64_t max_len, PinnableSlice& out) const; // Unified
    PinnableSlice read_pinnable(uint64_t offset, uint64_t max_len) const;               // Convenience
    void close() noexcept;
};
```

### `PinnableSlice` – RocksDB-Style Zero-Copy / 1-Copy Fallback
```cpp
class PinnableSlice {
public:
    const uint8_t* data() const noexcept;
    std::size_t size() const noexcept;
    bool empty() const noexcept;
    bool is_pinned() const noexcept;     // true = zero-copy pinned (Mmap slice or FileIo Arc page)
    bool is_zero_copy() const noexcept;  // alias
    ByteView view() const noexcept;
    operator ByteView() const noexcept;
    std::string_view as_string_view() const noexcept;
    template <typename T> Span<const T> as_span() const;
    void reset() noexcept;               // release pins, retain fallback buffer capacity
};
```
**Behavior**:
- `StorageMode::Mmap` + raw contiguous extent → pins memory-mapped address directly (`is_pinned() == true`, 0 memcpy, 0 heap allocation).
- `StorageMode::FileIo` + single-block (≤4 KiB, non-cross-boundary) raw cached read → pins 4 KiB user-space page `Arc` directly (`is_pinned() == true`, COW-isolated across later writes).
- Multi-block `FileIo`, cross-block boundaries, disabled cache, compressed, encrypted, sparse, or non-contiguous → falls back to reading into internal `std::vector<uint8_t>` (`is_pinned() == false`).

### `AsyncFuture` – Async Task with Polling & `co_await`
```cpp
class AsyncFuture {
public:
    explicit operator bool() const noexcept;
    void reset() noexcept;
    bool is_ready() const noexcept;          // non-blocking poll (Inline Fast-Path hits are ready immediately)
    int64_t wait();                          // blocks until complete, throws on error
    std::string last_error() const;          // diagnostic message from failed future

#if defined(OIFS_HAS_CPP20_COROUTINE)
    Awaiter operator co_await();             // C++20 coroutine support
#endif
};
```
**Inline Fast-Path**: Cache/mmap hits complete immediately on the calling thread (`is_ready() == true`, zero suspension).  
**Pending futures**: Suspend and await `oifs_async_wait` on an owned waiter `std::thread`.  
**Cancellation safety**: If the coroutine is destroyed early, `~Awaiter()` marks `cancelled = true` and synchronously joins the worker, holding the drop barrier until the underlying Rust task stops touching any caller buffer (preventing UAF).

### `WriteBatch` – Explicit Multi-Op Atomic Write Batch
```cpp
class WriteBatch {
public:
    explicit operator bool() const noexcept;
    std::size_t size() const noexcept;
    bool empty() const noexcept;
    WriteBatch& create_file_with_data(std::string_view path, ByteView data,
                                      uint32_t policy_flags = OIFS_WRITE_POLICY_DEFAULT, int32_t zstd_level = 0,
                                      FilterConfig filter = FilterConfig::none());
    WriteBatch& mkdir(std::string_view path);
    WriteBatch& delete_file(std::string_view path);
    WriteBatch& rename(std::string_view old_path, std::string_view new_path);
    BatchCommitResult commit();  // returns created_inodes, ops_executed, wal_transactions
};
```

### Shared-Disk Multi-Process C++ Wrappers
```cpp
// SharedDiskOptions – configuration struct
// SharedVolume – move-only RAII wrapper around OIFSSharedVolume
// SharedFileReader – thread-safe shared reader lease
// SharedFileWriter – single-thread exclusive writer lease (commit consumes inner writer)
// SharedImagePool – 64-shard bounded-FD Second-Chance Clock handle pool
```

---

## Error Code Conventions

| Layer | Convention |
|-------|------------|
| C FFI | Functions return `-1` (or `NULL` for pointers) on error. `oifs_last_error(handle, buf, buf_size)` retrieves NUL-terminated message. `handle` may be `NULL` for handleless errors. |
| C++ Wrapper | Throws `oifs::Error` (`std::runtime_error`) with message from `oifs_last_error`. All C++ exceptions caught at extern "C" boundary and converted to error codes. |
| Async Future | `oifs_async_wait` returns `-1` on failure; use `oifs_async_last_error` for details. Callback receives `status < 0` for errors. |
| Batch Commit | Returns `-1` on failure; `oifs_last_error` on handle. Individual item results stored in `OIFSReadBatchItem.result` (-1 = error). |

---

## Async Polling Pattern (C)

```c
OIFSAsyncFuture* fut = oifs_read_at_async(handle, inode_id, offset, buf, buf_size);
while (oifs_async_poll(fut) == 0) {
    // do other work, or sleep/yield
}
int64_t result = oifs_async_wait(fut);  // or just read result if already known ready
if (result < 0) {
    char err[256];
    oifs_async_last_error(fut, err, sizeof(err));
    // handle error
}
oifs_async_free(fut);
```

**Key guarantees**:
- Inline Fast-Path: Hot reads return ready immediately (`oifs_async_poll == 1` before first poll call).
- `oifs_async_free` enforces a drop barrier: if a background read is still writing into `buf`, it waits for completion.
- C++ `AsyncFuture` destructor calls `oifs_async_free`, providing RAII safety.

---

## Lifetime & Ownership Rules

| Handle | Owner | Destruction Order |
|--------|-------|-------------------|
| `OIFSHandle` | Caller | `oifs_close` releases `DiskManager` + FUSE state. |
| `OIFSReadSession` | Caller | `oifs_end_read` drops `Arc<FfiSharedSession>`; `RwLockReadGuard` released before `DiskManager`. |
| `OIFSFileHandle` | Caller | Holds its own `Arc<FfiSharedSession>`; safe even if parent `OIFSReadSession` destroyed first. `oifs_file_close` drops `FileReadHandle` + `Arc`. |
| `OIFSAsyncFuture` | Caller | `oifs_async_free` waits for in-flight write to caller buffer before freeing. |
| `OIFSPinnedBlock` | Caller | `oifs_pinned_block_free` drops `Arc<[u8; 4096]>`. Must not outlive originating `OIFSFileHandle` (though `Arc` prevents UAF). |
| `OIFSWriteBatch` | Caller | `oifs_batch_free` rolls back uncommitted ops. `oifs_batch_commit` consumes batch. |
| `OIFSSharedVolume` | Caller | `oifs_shared_volume_close` releases locks. |
| `OIFSSharedFileReader/Writer` | Caller | `close()` releases lease. Writer `commit()` consumes inner writer. |
| `OIFSSharedImagePool` | Caller | `oifs_shared_pool_free` evicts all volumes. |

**Out-of-order destruction safety**: `OIFSFileHandle` and `PinnableSlice` each hold an `Arc` to the shared session, guaranteeing the mmap and read lock stay valid even if `OIFSReadSession` is destroyed first.

---

## Configuration Constants Summary

| Category | Constants |
|----------|-----------|
| Storage Mode | `OIFS_STORAGE_MODE_MMAP (0)`, `OIFS_STORAGE_MODE_FILE_IO (1)` |
| Durability | `OIFS_DURABILITY_LAZY (0)`, `OIFS_DURABILITY_RANGE_ASYNC (1)`, `OIFS_DURABILITY_STRICT (2)` |
| Cipher | `OIFS_CIPHER_DEFAULT (0)`, `OIFS_CIPHER_XCHACHA20_POLY1305 (2)`, `OIFS_CIPHER_AES256_GCM (3)` |
| Write Policy | `DEFAULT (0x00)`, `RAW (0x01)`, `STREAM (0x02)`, `SEEKABLE_64K (0x08)` |
| Clone Method | `APFS_CLONEFILE (0)`, `LINUX_FICLONE (1)`, `STANDARD_COPY (2)` |
| Transfer Method | `REFLINK (0)`, `COPY_FILE_RANGE (1)`, `RAW_BLOCK_COPY (2)`, `LOGICAL_REENCODE (3)` |
| Splice Trim | `KEEP (0)`, `PUNCH_HOLE (1)`, `COLLAPSE (2)` |
| Resize Method | `NO_OP (0)`, `IN_PLACE (1)`, `ATOMIC_RELAYOUT (2)` |
| IO Backend | `MMAP (0)`, `PREAD (1)`, `IO_URING (2)` |
| Shared Coherence | `AUTO (0)`, `LOCAL_FAST (1)`, `NETWORK_STRICT (2)` |
| Shared Open Write | `FAIL_FAST (0)`, `WAIT_TIMEOUT (1)` |
| Shared Path Walk | `OPTIMISTIC (0)`, `STRICT_LOCKED (1)` |
| Xattr Flags | `CREATE (1)`, `REPLACE (2)`, `NOT_FOUND (-2)` |
| Version Compat | `OK (0)`, `WARN (1)`, `ERR (-1)` |

---

## Related Pages

- [Async I/O & Engines](../architecture/async_io_and_engines.md) – Deep dive on the async task system, Inline Fast-Path, and group commit.
- [FFI Integration Guide](../integrations/ffi_integration.md) – Language binding patterns, Python/Go/Rust examples.
- [FFI Workflow](../workflows/ffi_workflow.md) – End-to-end usage patterns for common operations.
