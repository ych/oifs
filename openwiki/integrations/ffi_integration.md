---
type: "Reference"
title: "OIFS FFI Integration Guide"
description: "Embedding OIFS via C/C++ FFI: build linkage, initialization, error handling, async patterns, and zero-copy I/O."
tags: ["ffi", "c", "cpp", "integration", "embedding"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-f9a8a5ec259e5381eba4c51a
    resource: repo://include/oifs.h
  - id: openwiki-source-b74bd574146fa2bcf5a3aea3
    resource: repo://include/oifs.hpp
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# OIFS FFI Integration Guide

This guide explains how to embed the OIFS shared library (`liboifs.so` / `liboifs.dylib` / `oifs.dll`) into applications via the stable C ABI ([`include/oifs.h`](repo://include/oifs.h), [`src/ffi.rs`](repo://src/ffi.rs)) and the header-only C++17/20 RAII wrapper ([`include/oifs.hpp`](repo://include/oifs.hpp)). It covers building the cdylib/rlib, opaque handle lifecycle, multi-process IPC (Master-Proxy), synchronous and asynchronous I/O, zero-copy `PinnableSlice` reads, encryption, cross-image operations, and common pitfalls.

## 1. Building and Linking

### Build the Shared Library

OIFS is a `cdylib` crate built with Cargo. The `[lib]` section declares both `cdylib` (dynamic library for C/C++ FFI) and `rlib` (Rust static library for Rust consumers):

```toml
# Cargo.toml
[lib]
crate-type = ["cdylib", "rlib"]
```

```bash
# Release build (optimized, no debug symbols)
cargo build --release

# Output:
#   target/release/liboifs.so     (Linux)
#   target/release/liboifs.dylib  (macOS)
#   target/release/oifs.dll       (Windows)
```

### C/C++ Include Path

```bash
# GCC / Clang
-I/path/to/oifs/include

# MSVC
/I"C:\path\to\oifs\include"
```

### Linking

```bash
# Linux (requires -ldl for oifs_loaded_path symbol resolution)
-L/path/to/oifs/target/release -loifs -ldl

# macOS
-L/path/to/oifs/target/release -loifs

# Windows (MSVC)
/LIBPATH:C:\path\to\oifs\target\release oifs.lib
```

### Runtime Library Path

Set the runtime library search path so the dynamic loader finds `liboifs`:

```bash
# Linux
export LD_LIBRARY_PATH=/path/to/oifs/target/release:$LD_LIBRARY_PATH

# macOS
export DYLD_LIBRARY_PATH=/path/to/oifs/target/release:$DYLD_LIBRARY_PATH

# Windows: place oifs.dll next to the executable or in PATH
```

## 2. Header Inclusion

### C

```c
#include <oifs.h>
```

### C++ (Recommended: RAII Wrapper)

```cpp
#include <oifs.hpp>
// namespace oifs provides FileSystem, ReadSession, FileReadHandle, PinnableSlice, AsyncFuture
```

## 3. Version Handshake (Required at Startup)

Every application **must** call `oifs_check_version` (or `oifs::check_version()`) immediately after loading the library to enforce forward-compatibility policy: only older library versions are rejected; newer versions are permitted with a warning.

```c
// C
int status = OIFS_CHECK_VERSION();
if (status == OIFS_VERSION_COMPAT_ERR) {
    char path[512] = {0};
    oifs_loaded_path(path, sizeof(path));
    fprintf(stderr, "FATAL [liboifs]: Outdated library '%s' (v%s) loaded! Expected >= v%s.\n",
            path, oifs_version_string(), OIFS_VERSION_STRING);
    abort();
} else if (status == OIFS_VERSION_COMPAT_WARN) {
    fprintf(stderr, "WARN [liboifs]: Newer library (v%s) loaded than compiled with (v%s).\n",
            oifs_version_string(), OIFS_VERSION_STRING);
}
```

```cpp
// C++
int status = oifs::check_version();  // uses header compile-time version by default
if (status == oifs::OIFS_VERSION_COMPAT_ERR) { /* ... */ }
```

The handshake compares the compile-time version embedded in `oifs.h` (`OIFS_VERSION_CODE = (major<<32)|(minor<<16)|patch`) against the runtime version returned by the loaded dynamic library. The policy is:

| Return Code | Meaning | Action |
|-------------|---------|--------|
| `0` (`OIFS_VERSION_COMPAT_OK`) | Exact match | Proceed cleanly |
| `1` (`OIFS_VERSION_COMPAT_WARN`) | Library newer than header | Proceed, log warning |
| `-1` (`OIFS_VERSION_COMPAT_ERR`) | Library older than header | Abort immediately |

Runtime version query functions: `oifs_version_major`, `oifs_version_minor`, `oifs_version_patch`, `oifs_version_code`, `oifs_version_string`, `oifs_loaded_path`.

## 4. Opaque Handle Lifecycle

All FFI objects are opaque pointers with strict ownership semantics:

| Handle | C Type | C++ RAII Wrapper | Ownership |
|--------|--------|------------------|-----------|
| Filesystem | `OIFSHandle*` | `oifs::FileSystem` | Single owner, move-only |
| Read Session | `OIFSReadSession*` | `oifs::ReadSession` | Move-only, thread-safe destroy |
| Pinned File | `OIFSFileHandle*` | `oifs::FileReadHandle` | Move-only, Arc-protected lifetime |
| Async Future | `OIFSAsyncFuture*` | `oifs::AsyncFuture` | Move-only, drop barrier |
| Write Batch | `OIFSWriteBatch*` | `oifs::WriteBatch` | Move-only |
| Pinned Block | `OIFSPinnedBlock*` | internal | Must free with `oifs_pinned_block_free` |

### C Lifecycle Rules

```c
// Opening
OIFSHandle* fs = oifs_open("data.img", 16*1024*1024);
if (!fs) { /* check oifs_last_error(NULL, ...) */ }

// Closing (idempotent, null-safe)
oifs_close(fs);

// Session registry cleanup (releases file locks & mmap immediately)
oifs_session_unregister("data.img");
oifs_session_clear_registry();
```

### C++ RAII Semantics

All C++ wrappers are **move-only** (non-copyable) and automatically release resources in destructors. Moving transfers ownership; the source becomes null/empty.

```cpp
oifs::FileSystem fs = oifs::FileSystem::open("data.img", 16*1024*1024);
oifs::ReadSession sess = fs.begin_read();
oifs::FileReadHandle fh = sess.open_file("file.bin");
oifs::PinnableSlice slice = fh.read_pinnable(0, UINT64_MAX);
// All automatically closed/dropped at scope exit
```

Destruction order is flexible: `FileReadHandle` and `PinnableSlice` hold `shared_ptr`/`Arc` references to their parent `ReadSession`, so they remain valid even if the session is destroyed first.

## 5. Opening and Creating Filesystems

### Basic Open (Create or Open Existing)

```c
OIFSHandle* fs = oifs_open("data.img", 16*1024*1024);  // size used only if creating
```

```cpp
auto fs = oifs::FileSystem::open("data.img", 16*1024*1024);
```

### With Password (Encryption)

```c
OIFSHandle* fs = oifs_open_with_password("data.img", 16*1024*1024, "secret");
```

```cpp
auto fs = oifs::FileSystem::open_with_password("data.img", 16*1024*1024, "secret");
```

### Full Options (Storage Mode, Journaling, Cipher)

```c
OIFSHandle* fs = oifs_open_with_cipher("data.img", 16*1024*1024, "secret",
    OIFS_STORAGE_MODE_MMAP, 1 /*journaled*/, OIFS_CIPHER_AES256_GCM);
```

```cpp
oifs::OpenOptions opts;
opts.size = 16*1024*1024;
opts.password = "secret";
opts.storage_mode = oifs::StorageMode::Mmap;
opts.journaled = true;
opts.cipher = oifs::EncryptionCipher::Aes256Gcm;  // XAES-256-GCM + AES-256-GCM-SIV (default v3)
auto fs = oifs::FileSystem::open_with_options("data.img", opts);
```

### Read-Only Open (Multi-Process Safe)

```c
OIFSHandle* ro = oifs_open_read_only("data.img", "secret", OIFS_STORAGE_MODE_MMAP);
```

```cpp
auto ro = oifs::FileSystem::open_read_only("data.img", "secret", oifs::StorageMode::Mmap);
```

Acquires a shared `F_RDLCK` lock; multiple read-only processes can open the same `0444` image concurrently. Mutating operations return `EROFS`.

### Master-Proxy (Single-Writer, Multi-Reader)

```c
// Process 1 (Master): creates/opens RW, registers in process-wide session registry
OIFSHandle* master = oifs_get_or_open("data.img", 16*1024*1024);

// Process 2..N (Proxies): same call returns a Remote proxy handle
OIFSHandle* proxy = oifs_get_or_open("data.img", 16*1024*1024);
```

The registry coordinates a single writer (Master) with multiple read-only Proxies via IPC. `oifs_session_unregister`/`oifs_session_clear_registry` clean up.

## 6. Error Handling

### C: Thread-Local Error Buffer

```c
char errbuf[512];
oifs_last_error(handle, errbuf, sizeof(errbuf));
// errbuf contains NUL-terminated message, or "No error" if none
```

`handle` may be `NULL` to query errors from failed `oifs_open` calls. The buffer is thread-local; concurrent threads do not overwrite each other's errors.

### C++: Exceptions

All C++ API functions throw `oifs::Error` (derived from `std::runtime_error`) on failure with the captured error message. `last_error()` returns the message as `std::string`.

```cpp
try {
    fs.write_file("data.bin", oifs::ByteView(payload));
} catch (const oifs::Error& e) {
    std::cerr << "OIFS error: " << e.what() << '\n';
}
```

## 7. Synchronous I/O

### Directory Operations

```c
int32_t oifs_ls(OIFSHandle*, ListCallback, void* user_data);
int32_t oifs_ls_dir(OIFSHandle*, const char* path, ListCallback, void* user_data);
int32_t oifs_mkdir(OIFSHandle*, const char* path);
```

```cpp
std::vector<oifs::DirEntry> entries = fs.ls();          // root
std::vector<oifs::DirEntry> entries = fs.ls("subdir");  // subdirectory
fs.mkdir("newdir");
```

### File Metadata

```c
typedef struct { uint64_t inode_id, size, compressed_size, created_at, modified_at; ... } OIFSFileStat;
int32_t oifs_stat(OIFSHandle*, const char* path, OIFSFileStat* out);
int32_t oifs_exists(OIFSHandle*, const char* path);
int64_t oifs_resolve_path(OIFSHandle*, const char* path);  // returns inode_id
```

```cpp
oifs::FileStat st = fs.stat("file.bin");
bool exists = fs.exists("file.bin");
uint64_t inode = fs.resolve_path("file.bin");
```

### Positional Read / Write

```c
// Raw read at offset (chunked/direct, zero heap allocation for uncompressed mmap)
int64_t oifs_read_at(OIFSHandle*, const char* filename, uint64_t offset,
                     uint8_t* buf, uint64_t buf_size);

// Sequential read from start
int64_t oifs_read_file(OIFSHandle*, const char* filename, uint8_t* buf, uint64_t buf_size);

// Write with policy flags
#define OIFS_WRITE_POLICY_DEFAULT       0x00  // Auto/stream compression
#define OIFS_WRITE_POLICY_RAW           0x01  // Never compress
#define OIFS_WRITE_POLICY_STREAM        0x02  // Stream compression (custom zstd_level)
#define OIFS_WRITE_POLICY_SEEKABLE_64K  0x08  // Seekable 64KB chunked compression

int32_t oifs_write_file_with_policy(OIFSHandle*, const char* filename, uint64_t offset,
                                    const uint8_t* buf, uint64_t buf_size,
                                    uint32_t policy_flags, int32_t zstd_level);
```

```cpp
// Read into vector
std::vector<uint8_t> data = fs.read_file("file.bin");

// Positional read into mutable span
std::vector<uint8_t> buf(4096);
std::size_t n = fs.read_at("file.bin", 1024, oifs::MutableByteSpan(buf));

// Write with policy
fs.write_file("file.bin", oifs::ByteView(payload));
fs.write_file("file.bin", 1024, oifs::ByteView(payload),
              oifs::WritePolicy::Stream, 3);  // zstd level 3

// Truncate/extend
fs.truncate_file("file.bin", new_size);
```

### Single-Transaction Create + Write (Atomic)

```c
int64_t oifs_create_file_with_data(OIFSHandle*, const char* path,
                                   const uint8_t* buf, uint64_t buf_size,
                                   uint32_t policy_flags, int32_t zstd_level);
// Returns new inode_id on success
```

```cpp
uint64_t inode = fs.create_file_with_data("new.bin", oifs::ByteView(payload),
                                          oifs::WritePolicy::Raw, 0);
```

### Scatter-Gather Batch Read

```c
typedef struct { uint64_t inode_id, offset; uint8_t* buf; uint64_t buf_size; int64_t result; } OIFSReadBatchItem;
int32_t oifs_read_at_batch(OIFSHandle*, OIFSReadBatchItem* items, size_t count);
// Executes all reads under single read lock + single I/O engine submission
```

```cpp
std::vector<oifs::OIFSReadBatchItem> items = { ... };
fs.read_at_batch(items);  // populates items[i].result
```

### SIMD Pre-Compression Filters

```c
typedef struct { uint8_t typesize; uint8_t delta; uint8_t shuffle; uint8_t bitshuffle; } OIFSFilterConfig;
int64_t oifs_create_file_with_data_filtered(... const OIFSFilterConfig* filter_cfg);
int32_t oifs_write_file_with_filters(... const OIFSFilterConfig* filter_cfg);
```

```cpp
oifs::FilterConfig filter = oifs::FilterConfig::numeric(8);  // 8-byte elements, delta+shuffle
fs.create_file_with_data("data.bin", oifs::ByteView(payload),
                         oifs::WritePolicy::Stream, 3, filter);
```

## 8. Zero-Copy Reads: ReadSession + PinnableSlice

For high-throughput read paths, use **ReadSession** to amortize the outer `RwLock` and inode lookups, combined with **PinnableSlice** for true zero-copy access.

### ReadSession (Lock Amortization)

```c
OIFSReadSession* sess = oifs_begin_read(handle);
OIFSFileHandle* fh = oifs_session_open_file(sess, "file.bin");
OIFSFileHandle* fh = oifs_session_open_inode(sess, inode_id);
oifs_file_close(fh);
oifs_end_read(sess);
```

```cpp
oifs::ReadSession sess = fs.begin_read();
oifs::FileReadHandle fh = sess.open_file("file.bin");
// or by inode
oifs::FileReadHandle fh = sess.open_inode(inode_id);
```

The `ReadSession` holds a shared `RwLock` read guard for its lifetime. Multiple `FileReadHandle`s from the same session share this lock.

### FileReadHandle (Pinned, Zero Lookup)

```c
uint64_t oifs_file_size(const OIFSFileHandle*);
uint64_t oifs_file_inode_id(const OIFSFileHandle*);
int64_t oifs_file_read_at(const OIFSFileHandle*, uint64_t offset, uint8_t* buf, uint64_t buf_size);
```

```cpp
uint64_t size = fh.size();
uint64_t inode = fh.inode_id();
std::size_t n = fh.read_at(offset, oifs::MutableByteSpan(buf));
```

### True Zero-Copy: `oifs_file_pin_slice` / `PinnableSlice`

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 7: ...k <=4KiB| G[Pin Arc<[u8;4096]>; pin!=nul Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'SQS' -->
```text
flowchart TD
    A[read_pinnable offset, max_len] --> B{StorageMode?}
    B -->|Mmap| C[Try direct mmap slice]
    B -->|FileIo| D[Try DataPageCache single-block pin]
    C -->|contiguous extent| E[Pin mmap ptr; pin=null]
    C -->|cross-block/compressed/encrypted| F[Fallback: read into vector]
    D -->|single block <=4KiB| G[Pin Arc<[u8;4096]>; pin!=null]
    D -->|multi-block/cross-boundary/disabled| F
    E --> H[PinnableSlice.is_pinned() == true]
    G --> H
    F --> I[PinnableSlice.is_pinned() == false]
```

```c
// Mmap-only zero-copy (simpler, no pin token)
int32_t oifs_file_mmap_slice(const OIFSFileHandle*, uint64_t offset, uint64_t max_len,
                             const uint8_t** out_ptr, uint64_t* out_len);
// Returns 0=success (ptr valid while file/session open), 1=unavailable, -1=error

// Unified zero-copy (Mmap + FileIo cached page)
int32_t oifs_file_pin_slice(const OIFSFileHandle*, uint64_t offset, uint64_t max_len,
                            const uint8_t** out_ptr, uint64_t* out_len,
                            OIFSPinnedBlock** out_pin);
// Returns 0=success, 1=unavailable, -1=error
// If *out_pin != NULL (FileIo cached page), MUST call oifs_pinned_block_free(*out_pin)
// If *out_pin == NULL (Mmap), valid while file/session stays open
void oifs_pinned_block_free(OIFSPinnedBlock* pin);
```

```cpp
oifs::PinnableSlice slice;
std::size_t n = fh.read_pinnable(0, UINT64_MAX, slice);
// or auto slice = fh.read_pinnable(0, UINT64_MAX);

if (slice.is_pinned()) {
    // Zero-copy: slice.data() points directly into mmap or pinned 4KiB page
    auto view = slice.view();  // oifs::ByteView
    process(view.as_span<float>());  // typed access
} else {
    // 1-copy fallback: slice backed by internal vector
    auto view = slice.view();
    process(view.as_span<uint8_t>());
}
// Reusable: slice.reset() clears pin, slice.prepare_fallback() reuses capacity
```

`PinnableSlice` is **move-only** and automatically releases any pinned block/page on destruction or `reset()`. The same `PinnableSlice` instance can be reused across reads, alternating between pinned (zero-copy) and fallback (1-copy) modes.

## 9. Asynchronous I/O & Group-Commit Writes

### Future/Poll API (C)

```c
OIFSAsyncFuture* oifs_read_at_async(OIFSHandle*, uint64_t inode_id, uint64_t offset,
                                    uint8_t* buf, uint64_t buf_size);
OIFSAsyncFuture* oifs_create_file_with_data_async(OIFSHandle*, const char* path,
                                                  const uint8_t* buf, uint64_t buf_size,
                                                  uint32_t policy_flags, int32_t zstd_level);
OIFSAsyncFuture* oifs_write_file_async(OIFSHandle*, const char* path, uint64_t offset,
                                       const uint8_t* buf, uint64_t buf_size,
                                       uint32_t policy_flags, int32_t zstd_level);
OIFSAsyncFuture* oifs_flush_async(OIFSHandle*);

// Poll: 1=ready, 0=pending, -1=invalid
int32_t oifs_async_poll(const OIFSAsyncFuture*);
// Wait: blocks until done, returns result (bytes_read/inode_id/0) or -1 on error
int64_t oifs_async_wait(OIFSAsyncFuture*);
// Error message from failed future
int32_t oifs_async_last_error(const OIFSAsyncFuture*, char* buf, uint32_t buf_size);
// Release: blocks if background write still touching caller buffer (UAF-safe)
void oifs_async_free(OIFSAsyncFuture*);
```

### Callback API (C)

```c
typedef void (*OifsAsyncReadCallback)(int64_t status_or_len, const uint8_t* data, size_t data_len, void* user_data);
typedef void (*OifsAsyncStatusCallback)(int64_t status_or_inode, void* user_data);

int32_t oifs_read_at_async_cb(OIFSHandle*, uint64_t inode_id, uint64_t offset, uint64_t len,
                              OifsAsyncReadCallback cb, void* user_data);
int32_t oifs_create_file_with_data_async_cb(OIFSHandle*, const char* path,
                                            const uint8_t* buf, uint64_t buf_size,
                                            uint32_t policy_flags, int32_t zstd_level,
                                            OifsAsyncStatusCallback cb, void* user_data);
```

### C++ AsyncFuture (Move-Only, co_await)

```cpp
oifs::AsyncFuture fut = fs.read_at_async(inode, 0, oifs::MutableByteSpan(buf));

// Non-blocking poll
if (fut.is_ready()) { /* completed inline */ }

// Blocking wait with exception on error
int64_t n = fut.wait();

// Error introspection
std::string err = fut.last_error();

// C++20 coroutine awaiter (inline fast-path resumes immediately)
int64_t n = co_await fs.read_at_async(inode, 0, oifs::MutableByteSpan(buf));
// If cache/mmap hit: await_ready() == true, zero suspension, zero thread hop
// If cold/compressed: suspends, resumes on background pool completion
```

The `AsyncFuture::Awaiter` implements the full C++20 coroutine protocol. When `await_ready()` returns `true` (inline fast-path hit), the coroutine resumes immediately without any context switch. For pending operations, `await_suspend` spawns a waiter thread that calls `oifs_async_wait` and resumes the coroutine on completion. If the coroutine is cancelled early, `~Awaiter()` joins the waiter thread, enforcing the drop barrier that prevents use-after-free of caller buffers.

### C++ Lambda Callback Trampolines

```cpp
// Async read with callback
fs.read_at_async_cb(inode, 0, len, [](int64_t status, oifs::ByteView data) {
    if (status >= 0) process(data);
    else handle_error(status);
});

// Async create/write with callback
fs.create_file_with_data_async_cb("new.bin", oifs::ByteView(payload),
    oifs::WritePolicy::Raw, 0, [](int64_t status_or_inode) {
        if (status_or_inode >= 0) created_inode = status_or_inode;
        else handle_error(status_or_inode);
    });
```

The C++ API handles heap allocation of the lambda and exception-safe trampoline cleanup.

## 10. WriteBatch (Explicit Multi-Op Atomic Commit)

```c
OIFSWriteBatch* oifs_batch_begin(OIFSHandle*);
void oifs_batch_free(OIFSWriteBatch*);
size_t oifs_batch_len(const OIFSWriteBatch*);
int32_t oifs_batch_create_file_with_data(OIFSWriteBatch*, const char* path,
                                         const uint8_t* buf, uint64_t buf_size,
                                         uint32_t policy_flags, int32_t zstd_level,
                                         const OIFSFilterConfig* filter_cfg);
int32_t oifs_batch_mkdir(OIFSWriteBatch*, const char* path);
int32_t oifs_batch_delete(OIFSWriteBatch*, const char* path);
int32_t oifs_batch_rename(OIFSWriteBatch*, const char* old_path, const char* new_path);

typedef struct { uint64_t ops_executed, wal_transactions, created_count; } OIFSBatchCommitResult;
int32_t oifs_batch_commit(OIFSWriteBatch*, OIFSBatchCommitResult* out_result,
                          uint64_t* out_created_inodes, size_t out_created_cap);
```

```cpp
oifs::WriteBatch batch = fs.begin_write_batch();
batch.create_file_with_data("a.bin", oifs::ByteView(data_a), oifs::WritePolicy::Raw, 0);
batch.create_file_with_data("b.bin", oifs::ByteView(data_b), oifs::WritePolicy::Stream, 3);
batch.mkdir("subdir");
batch.rename("old.txt", "new.txt");
auto result = batch.commit();
// result.created_inodes: vector of inode IDs for created files
// result.ops_executed, result.wal_transactions
```

All operations in a batch execute in a single WAL transaction (or minimal transactions). If any operation fails, the entire batch rolls back.

## 11. I/O Backend Selection

OIFS supports three pluggable read backends:

| Constant | Value | Description |
|----------|-------|-------------|
| `OIFS_IO_BACKEND_MMAP` | 0 | Memory-mapped I/O (default, all platforms) |
| `OIFS_IO_BACKEND_PREAD` | 1 | Positional `pread(2)` per coalesced extent (all Unix) |
| `OIFS_IO_BACKEND_IO_URING` | 2 | Linux `io_uring` (requires `io_uring` cargo feature, Linux ≥ 5.6; falls back to Pread if unavailable) |

```c
int32_t oifs_set_io_backend(OIFSHandle* handle, uint8_t backend);  // returns effective backend
int32_t oifs_get_io_backend(const OIFSHandle* handle);  // returns effective backend
```

```cpp
oifs::IoBackend eff = fs.set_io_backend(oifs::IoBackend::IoUring);  // returns effective
oifs::IoBackend cur = fs.get_io_backend();
```

Under `StorageMode::FileIo`, requesting `Mmap` automatically falls back to `Pread`. The effective backend is what actually executes reads.

## 12. Durability Modes

```c
#define OIFS_DURABILITY_LAZY        0  // OS page-cache writeback (default)
#define OIFS_DURABILITY_RANGE_ASYNC 1  // Batched dirty-range async flush
#define OIFS_DURABILITY_STRICT      2  // Synchronous msync/sync_data barriers
```

```cpp
fs.set_durability_mode(oifs::DurabilityMode::Strict);
```

Group-commit async writes under `Strict` share a single physical sync barrier per batch.

## 13. Encryption

Creation-time cipher selection; reopen auto-detects from SuperBlock.

| Constant | Value | Scheme |
|----------|-------|--------|
| `OIFS_CIPHER_DEFAULT` | 0 | Default (AES256-GCM v3) |
| `OIFS_CIPHER_XCHACHA20_POLY1305` | 2 | XChaCha20-Poly1305 (v2) |
| `OIFS_CIPHER_AES256_GCM` | 3 | C2SP XAES-256-GCM + AES-256-GCM-SIV (v3, default) |

```c
int32_t oifs_encryption_cipher(const OIFSHandle*);  // 0=unencrypted, 1/2=v2, 3=v3
```

```cpp
uint8_t version = fs.encryption_scheme_version();
```

## 14. Auto-Grow, Resize & Vacuum

### Auto-Grow Configuration

```c
typedef struct {
    uint8_t enabled;
    uint8_t allow_relayout;
    double growth_factor;
    uint64_t min_increment_bytes;
    uint64_t max_size_bytes;
} OIFSAutoGrowConfig;

int32_t oifs_set_auto_grow(OIFSHandle*, const OIFSAutoGrowConfig*);
int32_t oifs_get_auto_grow(OIFSHandle*, OIFSAutoGrowConfig* out);
```

```cpp
oifs::AutoGrowConfig cfg = oifs::AutoGrowConfig::create_enabled()
    .with_growth_factor(1.5)
    .with_min_increment_bytes(4*1024*1024)
    .with_max_size_bytes(100*1024*1024*1024ULL);
fs.set_auto_grow(cfg);
```

When enabled, the container automatically grows on block or inode exhaustion.

### Explicit Grow / Resize

```c
typedef struct { uint64_t bytes_before, bytes_after, blocks_before, blocks_after, inodes_before, inodes_after; uint8_t method; } OIFSResizeStats;
int32_t oifs_grow(OIFSHandle*, uint64_t new_size_bytes, OIFSResizeStats* out);
int32_t oifs_resize(OIFSHandle*, uint64_t new_size_bytes, OIFSResizeStats* out);
```

```cpp
auto stats = fs.grow(32*1024*1024);   // only grows
auto stats = fs.resize(64*1024*1024); // grows or shrinks
```

### Vacuum (Reclaim Space)

```c
typedef struct { uint64_t min_headroom_bytes, min_image_bytes; uint8_t headroom_percent, allow_relayout; } OIFSVacuumOptions;
typedef struct { uint64_t bytes_before, bytes_after, bytes_reclaimed, blocks_before, blocks_after, blocks_relocated; uint8_t method; } OIFSVacuumStats;
int32_t oifs_vacuum(OIFSHandle*, const OIFSVacuumOptions*, OIFSVacuumStats* out);
```

```cpp
oifs::VacuumOptions opts;
opts.with_min_headroom_bytes(1*1024*1024)
    .with_headroom_percent(15)
    .with_allow_relayout(true);
auto stats = fs.vacuum(opts);
```

## 15. Custom Zstd Dictionary Management

```c
int64_t oifs_register_zstd_dict(OIFSHandle*, const uint8_t* dict_buf, size_t dict_len, uint8_t set_as_default);
int32_t oifs_set_default_zstd_dict(OIFSHandle*, uint32_t dict_id);
int64_t oifs_default_zstd_dict_id(const OIFSHandle*);
int32_t oifs_unregister_zstd_dict(OIFSHandle*, uint32_t dict_id);
int32_t oifs_clear_zstd_dicts(OIFSHandle*);
int64_t oifs_registered_zstd_dict_ids(const OIFSHandle*, uint32_t* out_ids, size_t cap);
int64_t oifs_train_zstd_dict(const OIFSByteSlice* samples, size_t sample_count,
                             size_t max_dict_bytes, uint8_t* out_buf, size_t out_cap);
int64_t oifs_train_zstd_dict_from_dir(OIFSHandle*, const char* dir_path,
                                      size_t max_dict_bytes, size_t max_samples,
                                      uint8_t* out_buf, size_t out_cap);
```

```cpp
uint32_t dict_id = fs.register_and_use_zstd_dict(oifs::ByteView(dict_bytes));
fs.set_default_zstd_dict(dict_id);
std::vector<uint32_t> ids = fs.registered_zstd_dict_ids();
auto dict = oifs::FileSystem::train_zstd_dict(samples, 128*1024);
auto dict = fs.train_zstd_dict_from_dir("sample_dir", 128*1024, 1024);
```

## 16. Cross-Image Operations

### Whole-Image CoW Clone

```c
#define OIFS_CLONE_METHOD_APFS_CLONEFILE  0
#define OIFS_CLONE_METHOD_LINUX_FICLONE   1
#define OIFS_CLONE_METHOD_STANDARD_COPY   2

int32_t oifs_clone_image(const char* src_path, const char* dst_path, uint8_t* out_method);
```

```cpp
oifs::CloneMethod method = oifs::FileSystem::clone_image("src.img", "dst.img");
```

Uses `clonefile(2)` on macOS APFS, `FICLONE` ioctl on Linux, or standard copy fallback.

### 3-Tier File Transfer

```c
#define OIFS_TRANSFER_METHOD_REFLINK           0
#define OIFS_TRANSFER_METHOD_COPY_FILE_RANGE   1
#define OIFS_TRANSFER_METHOD_RAW_BLOCK_COPY    2
#define OIFS_TRANSFER_METHOD_LOGICAL_REENCODE  3

#define OIFS_TRANSFER_FLAG_MOVE       0x01
#define OIFS_TRANSFER_FLAG_OVERWRITE  0x02

int32_t oifs_transfer_file_to(OIFSHandle* src, const char* src_path,
                              OIFSHandle* dst, const char* dst_path,
                              uint32_t flags, OIFSTransferStats* out_stats);
```

```cpp
oifs::TransferStats stats = fs.transfer_file_to("src.bin", dst_fs, "dst.bin",
    oifs::TransferOptions{.move_file=true, .overwrite=false});
```

Pipeline: Reflink → CopyFileRange → RawBlockCopy → LogicalReencode (across encryption boundaries).

### Sub-Range Splice

```c
#define OIFS_SPLICE_TRIM_KEEP        0
#define OIFS_SPLICE_TRIM_PUNCH_HOLE  1
#define OIFS_SPLICE_TRIM_COLLAPSE    2

int32_t oifs_splice_range_to(OIFSHandle* src, uint64_t src_inode, uint64_t src_off,
                             OIFSHandle* dst, uint64_t dst_inode, uint64_t dst_off,
                             uint64_t len, uint8_t trim_mode, OIFSSpliceStats* out_stats);
```

```cpp
oifs::SpliceStats stats = fs.splice_range_to(src_inode, src_off, dst_fs, dst_inode, dst_off, len,
    oifs::SpliceOptions{.trim_mode=oifs::SpliceTrimMode::PunchHole});
```

Splices `[src_off, src_off+len)` into `[dst_off, dst_off+len)` with optional source trimming.

## 17. FUSE Kernel Protocol Dispatch

```c
int64_t oifs_fuse_dispatch_frame(OIFSHandle*, const uint8_t* req_buf, size_t req_len,
                                 uint8_t* resp_buf, size_t resp_cap);
// Returns response byte length, or -1 on error/insufficient capacity
```

```cpp
// Dispatch into pre-allocated response buffer
std::size_t n = fs.fuse_dispatch_frame(req_frame, resp_buf);

// Dispatch returning owned response vector
std::vector<uint8_t> resp = fs.fuse_dispatch_frame(req_frame);
```

Handles FUSE Kernel ABI v7.28. Open file/directory handles (`fh`) persist across calls on the same `OIFSHandle`. Read-only handles reject mutating opcodes with `-EROFS`.

## 18. Diagnostics & Observability

### Metrics Snapshot

```c
typedef struct { /* latency histograms (read/write/metadata/lookup/flush/lock_wait/storage_sync/ipc_rtt), throughput, WAL, cache metrics */ } OIFSMetricsSnapshot;
int32_t oifs_get_metrics(const OIFSHandle*, OIFSMetricsSnapshot* out);
int32_t oifs_reset_metrics(OIFSHandle*);
int32_t oifs_set_metrics_enabled(OIFSHandle*, uint8_t enabled);
```

```cpp
auto metrics = fs.metrics();
fs.reset_metrics();
fs.set_metrics_enabled(true);
```

### Sparse Seeking

```c
int32_t oifs_seek_data(const OIFSHandle*, uint64_t inode_id, uint64_t offset, uint64_t* out_offset);  // SEEK_DATA
int32_t oifs_seek_hole(const OIFSHandle*, uint64_t inode_id, uint64_t offset, uint64_t* out_offset);  // SEEK_HOLE
```

```cpp
auto next_data = fs.seek_data(inode, offset);  // std::optional<uint64_t>
auto next_hole = fs.seek_hole(inode, offset);
```

### POSIX Extended Attributes

```c
#define OIFS_XATTR_CREATE  1
#define OIFS_XATTR_REPLACE 2
#define OIFS_XATTR_NOT_FOUND -2

int32_t oifs_set_xattr(OIFSHandle*, const char* path, const char* name,
                       const uint8_t* value, size_t value_len, uint32_t flags);
int64_t oifs_get_xattr(const OIFSHandle*, const char* path, const char* name,
                       uint8_t* out_buf, size_t out_cap);  // pass NULL/0 to probe length
int64_t oifs_list_xattrs(const OIFSHandle*, const char* path, uint8_t* out_buf, size_t out_cap);
int32_t oifs_remove_xattr(OIFSHandle*, const char* path, const char* name);
```

```cpp
fs.set_xattr("file.bin", "user.checksum", oifs::ByteView(checksum));
auto value = fs.get_xattr("file.bin", "user.checksum");  // std::optional<vector<uint8_t>>
auto names = fs.list_xattrs("file.bin");  // vector<string>
bool existed = fs.remove_xattr("file.bin", "user.checksum");
```

## 19. Integrity & Maintenance

```c
int32_t oifs_verify_integrity(OIFSHandle*, OIFSFsckReport* out);
int32_t oifs_analyze_fragmentation(OIFSHandle*, OIFSFragmentationStats* out);
int32_t oifs_defragment(OIFSHandle*, OIFSDefragStats* out);
```

```cpp
auto fsck = fs.verify_integrity();      // is_clean, orphan_inodes, leaked_blocks, ...
auto frag = fs.analyze_fragmentation(); // fragmentation_ratio, largest_free_run, ...
auto defrag = fs.defragment();          // files_processed, bytes_moved, frag_before/after
```

## 20. C++ Buffer Abstractions

| Type | Description |
|------|-------------|
| `oifs::ByteView` | Non-owning read-only `const uint8_t* + size`, constructible from `string_view`, `vector<uint8_t>`, `span<const uint8_t>` |
| `oifs::MutableByteSpan` | Non-owning mutable `uint8_t* + size`, constructible from `vector<uint8_t>&`, `span<uint8_t>`, array ref |
| `oifs::Span<T>` | Lightweight typed span (C++17/20 compatible), implicit conversion to `std::span<T>` in C++20 |
| `ByteView::as_span<T>()` | Reinterprets bytes as typed span with alignment/size validation |

```cpp
std::vector<uint8_t> data = ...;
fs.write_file("file.bin", oifs::ByteView(data));
fs.write_span("file.bin", 0, oifs::Span<const float>(float_data), oifs::WritePolicy::Stream, 3);
```

## 21. Common Pitfalls

| Pitfall | Prevention |
|---------|------------|
| Forgetting version handshake | Always call `oifs_check_version()` / `oifs::check_version()` at startup |
| Use-after-free on async buffers | Always `oifs_async_free` / `AsyncFuture` destructor waits for background writes |
| Leaking pinned blocks | Call `oifs_pinned_block_free` for every non-null `out_pin` from `oifs_file_pin_slice` |
| Ignoring `OIFS_VERSION_COMPAT_WARN` | Log warning but proceed; do not treat as error |
| Blocking in async callback | Callbacks execute on background pool; keep non-blocking |
| Double-close handles | C++ RAII is idempotent; C API `oifs_close`/`oifs_async_free` are null-safe |
| Overlapping buffers in `oifs_read_at_batch` | API validates and rejects overlapping output buffers |
| Unaligned access in `ByteView::as_span<T>()` | Validates alignment; throws `oifs::Error` on mismatch |
| Coroutine early cancellation UAF | `AsyncFuture::Awaiter` drop barrier joins waiter thread before buffer reuse |

## 22. Minimal Working Examples

### C: Synchronous Read/Write

```c
#include <oifs.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main() {
    int status = OIFS_CHECK_VERSION();
    if (status == OIFS_VERSION_COMPAT_ERR) return 1;

    OIFSHandle* fs = oifs_open("example.img", 16*1024*1024);
    if (!fs) {
        char err[512];
        oifs_last_error(NULL, err, sizeof(err));
        fprintf(stderr, "open failed: %s\n", err);
        return 1;
    }

    const char* msg = "Hello, OIFS FFI!";
    if (oifs_write_file(fs, "greeting.txt", (const uint8_t*)msg, strlen(msg)) != 0) {
        char err[512];
        oifs_last_error(fs, err, sizeof(err));
        fprintf(stderr, "write failed: %s\n", err);
        oifs_close(fs);
        return 1;
    }

    uint8_t buf[256];
    int64_t n = oifs_read_file(fs, "greeting.txt", buf, sizeof(buf));
    if (n < 0) {
        char err[512];
        oifs_last_error(fs, err, sizeof(err));
        fprintf(stderr, "read failed: %s\n", err);
    } else {
        printf("Read %lld bytes: %.*s\n", (long long)n, (int)n, buf);
    }

    oifs_flush(fs);
    oifs_close(fs);
    return 0;
}
```

### C++: Zero-Copy Read + Coroutine Async

```cpp
#include <oifs.hpp>
#include <iostream>
#include <vector>

int main() {
    int status = oifs::check_version();
    if (status == oifs::OIFS_VERSION_COMPAT_ERR) return 1;

    oifs::FileSystem fs = oifs::FileSystem::open("example.img", 16*1024*1024);

    // Write test data
    std::string payload(65536, 'x');
    for (size_t i = 0; i < payload.size(); ++i) payload[i] = 'A' + (i % 26);
    fs.create_file_with_data("large.bin", oifs::ByteView(payload), oifs::WritePolicy::Raw, 0);

    // Zero-copy read via ReadSession + PinnableSlice
    oifs::ReadSession sess = fs.begin_read();
    oifs::FileReadHandle fh = sess.open_file("large.bin");

    oifs::PinnableSlice slice = fh.read_pinnable(0, UINT64_MAX);
    if (slice.is_pinned()) {
        std::cout << "Zero-copy: " << slice.size() << " bytes pinned\n";
    } else {
        std::cout << "Fallback 1-copy: " << slice.size() << " bytes\n";
    }

    // C++20 coroutine async (requires -std=c++20)
    #if defined(OIFS_HAS_CPP20_COROUTINE)
    auto coro = [&]() -> oifs::SyncCoroTask {
        std::vector<uint8_t> buf(4096);
        int64_t n = co_await fs.read_at_async(fh.inode_id(), 0, oifs::MutableByteSpan(buf));
        std::cout << "co_await read: " << n << " bytes\n";
    };
    coro().wait();
    #endif

    fs.flush();
    return 0;
}
```

## 23. Related Pages

- [Async I/O and Engines](../architecture/async_io_and_engines.md) — Background pool, inline fast-path, io_uring integration
- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — DiskManager, WAL, StorageMode, encryption
- [FFI Workflow](../workflows/ffi_workflow.md) — End-to-end embedding walkthrough
