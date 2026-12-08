---
type: "Reference"
title: "OIFS FFI Integration Guide"
description: "Embedding OIFS via C/C++ FFI: build linkage, initialization, error handling, async patterns, and zero-copy I/O."
tags: ["ffi", "c", "cpp", "integration", "embedding"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-f9a8a5ec259e5381eba4c51a
    resource: repo://include/oifs.h
  - id: openwiki-source-b74bd574146fa2bcf5a3aea3
    resource: repo://include/oifs.hpp
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

OIFS enforces a compatibility policy at runtime: **block older library versions, allow newer versions with a warning**. Every application must call the version handshake macro immediately after `dlopen` / process start, before any other OIFS function:

```c
#include <oifs.h>
#include <stdio.h>
#include <stdlib.h>

int main() {
    int status = OIFS_CHECK_VERSION();
    if (status == OIFS_VERSION_COMPAT_ERR) {
        char path[512] = {0};
        oifs_loaded_path(path, sizeof(path));
        fprintf(stderr,
                "FATAL [liboifs]: Outdated library '%s' (v%s) loaded! Expected >= v%s.\n",
                path, oifs_version_string(), OIFS_VERSION_STRING);
        abort();
    } else if (status == OIFS_VERSION_COMPAT_WARN) {
        fprintf(stderr, "WARN [liboifs]: Newer library (v%s) loaded than compiled with (v%s).\n",
                oifs_version_string(), OIFS_VERSION_STRING);
    }

    // ... proceed with oifs_open etc.
}
```

- `OIFS_VERSION_COMPAT_OK` (0): Exact expected version match (clean).
- `OIFS_VERSION_COMPAT_WARN` (1): Newer library loaded (permitted, warning only).
- `OIFS_VERSION_COMPAT_ERR` (-1): Older library loaded (blocked, error out).

The compile-time version is embedded in `OIFS_VERSION_STRING` (e.g., `"1.9.0"`). The runtime version is queried via `oifs_version_string()`. The `oifs_loaded_path()` function returns the absolute filesystem path from which the dynamic library was loaded (uses `dladdr` on POSIX).

## 4. Opening Filesystem Images

All open functions return an opaque `OIFSHandle*` on success, or `NULL` on failure. Call `oifs_last_error(handle, buf, buf_size)` for diagnostics.

### 4.1 Basic Open (Unencrypted)

```c
// Creates new image if missing; opens existing.
// size > 0 creates/truncates; size == 0 opens existing.
OIFSHandle* fs = oifs_open("/path/to/data.img", 64 * 1024 * 1024);
if (!fs) { /* handle error */ }
```

### 4.2 Encrypted Open (Password-Protected)

```c
OIFSHandle* fs = oifs_open_with_password("/path/to/secure.img", 64 * 1024 * 1024, "my-secret");
if (!fs) { /* wrong password or corrupted image */ }
```

### 4.3 Full Options Open (Storage Mode, WAL Journaling, Cipher Suite)

```c
// storage_mode: 0 = MMAP (default), 1 = FileIo
// journaled:    1 = enable metadata WAL journaling
// cipher:       0 = default (AES-256-GCM v3), 2 = XChaCha20-Poly1305 (v2), 3 = AES-256-GCM v3
OIFSHandle* fs = oifs_open_with_cipher(
    "/path/to/data.img",
    64 * 1024 * 1024,
    "password",
    OIFS_STORAGE_MODE_MMAP,
    1, // journaled
    OIFS_CIPHER_AES256_GCM
);
```

**Cipher suite constants:**

| Constant | Value | Description |
|----------|-------|-------------|
| `OIFS_CIPHER_DEFAULT` | 0 | Default (AES-256-GCM v3) |
| `OIFS_CIPHER_XCHACHA20_POLY1305` | 2 | XChaCha20-Poly1305 (v2) |
| `OIFS_CIPHER_AES256_GCM` | 3 | C2SP XAES-256-GCM + AES-256-GCM-SIV (v3) |

Existing encrypted images auto-detect their cipher from the superblock; `cipher` only applies at creation.

### 4.4 Read-Only Shared Access (Multi-Process)

```c
// Acquires F_RDLCK shared lock; never opens backing file for writing.
// Supports multiple concurrent processes on 0444 images.
OIFSHandle* ro = oifs_open_read_only("/path/to/data.img", "password", OIFS_STORAGE_MODE_MMAP);
```

Use `oifs_is_read_only(handle)` to query read-only status (returns `1` = read-only, `0` = read-write, `-1` = NULL handle).

### 4.5 Master-Proxy Handle Reuse (IPC)

When multiple processes need read-write access to the same image, the **Master-Proxy** protocol allows one Master to hold the exclusive write lock while Proxies share read-only access via a Unix domain socket.

```c
// First process becomes Master; subsequent callers become Proxies (returns NULL here, use IPC instead).
OIFSHandle* fs = oifs_get_or_open("/path/to/data.img", 64 * 1024 * 1024);

// With password
OIFSHandle* fs = oifs_get_or_open_with_password("/path/to/data.img", 64 * 1024 * 1024, "pwd");
```

- Master opens with `oifs_get_or_open*` and holds `OIFSHandle*` for writes.
- Proxies connect via the OIFS CLI (`oifs proxy <path>`) or the FUSE mount; direct FFI `oifs_get_or_open*` returns `NULL` for Proxies (use `oifs_open_read_only` instead).
- The Master must call `oifs_flush()` before Proxies can see new data.

### 4.6 Closing and Flushing

```c
// Explicit flush: forces dirty pages and WAL to stable storage.
// Does NOT close the handle.
int32_t rc = oifs_flush(fs);

// Close: destroys handle, drops locks, does NOT implicitly flush.
oifs_close(fs);
```

> **Important:** `oifs_close` does **not** call `oifs_flush`. Durability requires an explicit `oifs_flush` (or `oifs_flush_async`) before closing.

## 5. Durability & I/O Backend Configuration

### 5.1 Durability Modes

```c
// mode: 0 = LAZY (OS page cache, default)
//       1 = RANGE_ASYNC (batched dirty-range async flush)
//       2 = STRICT (sync msync/sync_data barriers per write batch)
oifs_set_durability_mode(fs, OIFS_DURABILITY_STRICT);
```

### 5.2 I/O Engine Backend Selection

```c
// backend: 0 = MMAP (default)
//          1 = PREAD
//          2 = IO_URING (Linux only; falls back to PREAD if unsupported)
oifs_set_io_backend(fs, OIFS_IO_BACKEND_IO_URING);

// Query current backend (returns 0, 1, or 2)
int backend = oifs_get_io_backend(fs);
```

### 5.3 FileIo Cache Size (StorageMode::FileIo only)

```c
// Sets DataPageCache capacity in bytes (default 8 MiB).
oifs_set_file_io_cache_bytes(fs, 32 * 1024 * 1024);
```

## 6. Directory Operations

```c
// List root directory
struct ListContext { int count; uint64_t total; };
void cb(const char* name, uint64_t size, uint64_t mtime, void* u) {
    ListContext* ctx = (ListContext*)u;
    ctx->count++;
    ctx->total += size;
}

ListContext ctx = {0};
oifs_ls(fs, cb, &ctx);

// List subdirectory
oifs_ls_dir(fs, "subdir", cb, &ctx);

// Create directory
oifs_mkdir(fs, "subdir");
```

## 7. File Operations & Metadata

### 7.1 Basic File I/O

```c
// Sequential read entire file (offset 0)
uint8_t buf[4096];
int64_t n = oifs_read_file(fs, "file.bin", buf, sizeof(buf));

// Chunked positional read at arbitrary offset
int64_t n = oifs_read_at(fs, "file.bin", 4096, buf, sizeof(buf));

// Write entire file (creates if missing, truncates if exists)
oifs_write_file(fs, "file.bin", data, data_len);

// Write with policy, offset, and zstd level
oifs_write_file_with_policy(fs, "file.bin", 0, data, data_len,
                            OIFS_WRITE_POLICY_SEEKABLE_64K, 3); // zstd level 3

// Truncate or extend file
oifs_truncate_file(fs, "file.bin", new_size);
```

### 7.2 Write Policy Flags

| Flag | Value | Description |
|------|-------|-------------|
| `OIFS_WRITE_POLICY_DEFAULT` | 0x00 | Auto / Full-file stream compression |
| `OIFS_WRITE_POLICY_RAW` | 0x01 | Never compress |
| `OIFS_WRITE_POLICY_STREAM` | 0x02 | Stream compression (custom zstd level) |
| `OIFS_WRITE_POLICY_SEEKABLE_64K` | 0x08 | Seekable 64KB chunked compression |

### 7.3 Metadata & Existence

```c
// Stat
OIFSFileStat st;
oifs_stat(fs, "file.bin", &st);
// st.inode_id, st.size, st.compressed_size, st.created_at, st.modified_at,
// st.is_dir, st.encrypted, st.seekable_64k, st.filter_typesize,
// st.filter_delta, st.filter_shuffle, st.filter_bitshuffle

// Exists check
int32_t exists = oifs_exists(fs, "file.bin"); // 1 = yes, 0 = no, -1 = error

// Resolve path to inode_id
int64_t inode_id = oifs_resolve_path(fs, "file.bin");
```

### 7.4 Single-Transaction Create + Write (Atomic)

```c
// Atomically creates file and writes initial payload in one WAL transaction.
// Returns inode_id (>= 0) or -1 on error.
int64_t inode_id = oifs_create_file_with_data(fs, "new.bin", data, len,
                                              OIFS_WRITE_POLICY_RAW, 0);

// With SIMD pre-compression filters
OIFSFilterConfig filter = { .typesize = 4, .delta = 1, .shuffle = 1, .bitshuffle = 0 };
int64_t inode_id = oifs_create_file_with_data_filtered(fs, "new.bin", data, len,
                                                       OIFS_WRITE_POLICY_STREAM, 3,
                                                       &filter);
```

### 7.5 Direct Inode I/O & Batch Reads

```c
// Read by inode_id (avoids path resolution)
int64_t n = oifs_read_at_inode(fs, inode_id, offset, buf, buf_size);

// Scatter-gather batch read under single read lock
OIFSReadBatchItem items[2] = {
    { .inode_id = id1, .offset = 0, .buf = buf1, .buf_size = 4096 },
    { .inode_id = id2, .offset = 1024, .buf = buf2, .buf_size = 2048 }
};
oifs_read_at_batch(fs, items, 2);
// items[i].result = bytes read (>= 0) or -1 on per-item error
```

## 8. Shared Read Session & Zero-Copy Pinnable Slice

For high-throughput read workloads, use `OIFSReadSession` to amortize the outer `RwLock` acquisition and inode lookup across multiple file opens and reads.

```mermaid
sequenceDiagram
    participant App
    participant OIFSReadSession
    participant OIFSFileHandle
    participant Mmap/FileIo

    App->>OIFSReadSession: oifs_begin_read(handle)
    OIFSReadSession-->>App: session
    App->>OIFSFileHandle: oifs_session_open_file(session, "file.bin")
    OIFSFileHandle-->>App: file_handle
    loop Many reads
        App->>OIFSFileHandle: oifs_file_read_at(file, offset, buf, len)
        OIFSFileHandle-->>App: bytes read
        alt Zero-copy available
            App->>OIFSFileHandle: oifs_file_mmap_slice(file, offset, max_len, &ptr, &len)
            OIFSFileHandle-->>App: 0 (success), ptr/len valid
        else Zero-copy unavailable
            App->>OIFSFileHandle: oifs_file_pin_slice(file, offset, max_len, &ptr, &len, &pin)
            OIFSFileHandle-->>App: 0 (pinned), 1 (fallback), or -1 (error)
        end
    end
    App->>OIFSFileHandle: oifs_file_close(file_handle)
    App->>OIFSReadSession: oifs_end_read(session)
```

### 8.1 Session Lifecycle

```c
// Acquire shared read session
OIFSReadSession* session = oifs_begin_read(fs);

// Open pinned file handles (by path or inode_id)
OIFSFileHandle* fh = oifs_session_open_file(session, "file.bin");
OIFSFileHandle* fh = oifs_session_open_inode(session, inode_id);

// Query file metadata
uint64_t size = oifs_file_size(fh);
uint64_t inode_id = oifs_file_inode_id(fh);

// Positional read (zero RwLock, zero inode lookup)
int64_t n = oifs_file_read_at(fh, offset, buf, buf_size);

// Close file handle
oifs_file_close(fh);

// Release session
oifs_end_read(session);
```

> **Safety:** `OIFSReadSession` and `OIFSFileHandle` use internal `Arc`-protected lifetimes. They may be closed **in any order from any thread** without use-after-free (the `OIFSFileHandle` holds its own reference to the shared session).

### 8.2 True Zero-Copy Mmap Slice (`StorageMode::Mmap`)

```c
const uint8_t* ptr = NULL;
uint64_t len = 0;
int32_t rc = oifs_file_mmap_slice(fh, offset, max_len, &ptr, &len);

if (rc == 0) {
    // Zero-copy succeeded: ptr points directly into the memory-mapped image.
    // Valid while fh or its parent session remains open.
    process(ptr, len);
} else if (rc == 1) {
    // Zero-copy unavailable: compressed/encrypted file, sparse hole, non-contiguous block boundary.
    // Fall back to oifs_file_read_at.
} else {
    // Error
}
```

### 8.3 Unified Zero-Copy Pin Slice (Mmap + FileIo)

```c
const uint8_t* ptr = NULL;
uint64_t len = 0;
OIFSPinnedBlock* pin = NULL;
int32_t rc = oifs_file_pin_slice(fh, offset, max_len, &ptr, &len, &pin);

if (rc == 0) {
    // Zero-copy succeeded.
    // - If pin == NULL (Mmap): ptr valid while file/session open.
    // - If pin != NULL (FileIo cached page): caller MUST call oifs_pinned_block_free(pin).
    process(ptr, len);
    if (pin) oifs_pinned_block_free(pin);
} else if (rc == 1) {
    // Zero-copy unavailable: fall back to oifs_file_read_at.
} else {
    // Error
}
```

> **FileIo pinning:** Single-block (<= 4 KiB, non-cross-boundary) raw reads on `StorageMode::FileIo` pin the `Arc<[u8; 4096]>` cache page directly (COW-isolated across later writes). Multi-block, cross-boundary, compressed, encrypted, or sparse ranges return `1` (fallback).

## 9. Asynchronous I/O (`OIFSAsyncFuture`)

OIFS provides a future-based async API with an **Inline Fast-Path** (cache/mmap hits complete immediately on the calling thread) and **Group Commit** for concurrent writes under `DURABILITY_STRICT`.

### 9.1 Core Async Operations

```c
// Async read: hot cache/mmap hits return ready future (oifs_async_poll == 1).
// Cold reads dispatch to background pool.
OIFSAsyncFuture* fut = oifs_read_at_async(fs, inode_id, offset, buf, buf_size);

// Async single-transaction create + write
OIFSAsyncFuture* fut = oifs_create_file_with_data_async(fs, "new.bin", data, len,
                                                         OIFS_WRITE_POLICY_RAW, 0);

// Async write at offset
OIFSAsyncFuture* fut = oifs_write_file_async(fs, "file.bin", offset, data, len,
                                              OIFS_WRITE_POLICY_STREAM, 3);

// Async flush
OIFSAsyncFuture* fut = oifs_flush_async(fs);
```

### 9.2 Future Polling, Waiting, and Freeing

```c
// Non-blocking poll: 1 = ready, 0 = pending, -1 = invalid
int32_t ready = oifs_async_poll(fut);

// Blocking wait: returns result (bytes_read / inode_id / 0) or -1 on error.
// Does NOT free the future; caller must call oifs_async_free.
int64_t result = oifs_async_wait(fut);

// Retrieve error message from failed future
char err[256];
oifs_async_last_error(fut, err, sizeof(err));

// Free future. If background task is still writing to caller's buffer,
// oifs_async_free BLOCKS until the write finishes (use-after-free barrier).
oifs_async_free(fut);
```

### 9.3 Inline Fast-Path Behavior

| Storage Mode | File Type | First Read | Subsequent Reads |
|--------------|-----------|------------|------------------|
| `Mmap` | Raw contiguous | **Inline ready** (`poll=1`) | **Inline ready** |
| `Mmap` | Seekable 64K | Background (decodes chunk) | **Inline ready** (ChunkReadCache) |
| `Mmap` | Stream compressed | Background (decodes blob) | **Inline ready** (DecodedBlobCache) |
| `FileIo` | Raw | Background (fills DataPageCache) | **Inline ready** (DataPageCache) |
| Any | Encrypted | Background (decrypt) | Background |

### 9.4 Group Commit (Strict Durability)

Under `OIFS_DURABILITY_STRICT`, concurrent `oifs_create_file_with_data_async` / `oifs_write_file_async` calls share a **single physical sync barrier per batch**. The background pool coalesces in-flight writes and issues one `msync`/`fdatasync` for the group.

### 9.5 Callback APIs (Alternative to Futures)

```c
// Read callback: status >= 0 = bytes read, data valid for callback duration
void on_read(i64 status, const uint8_t* data, size_t len, void* user) { ... }
oifs_read_at_async_cb(fs, inode_id, offset, len, on_read, user_data);

// Create callback: status >= 0 = created inode_id
void on_create(i64 status_or_inode, void* user) { ... }
oifs_create_file_with_data_async_cb(fs, "new.bin", data, len,
                                     OIFS_WRITE_POLICY_RAW, 0, on_create, user_data);
```

## 10. C++17/20 RAII Wrapper (`oifs.hpp`)

The header-only `include/oifs.hpp` provides move-only RAII types with `std::span`/`ByteView`/`MutableByteSpan` integration, lambda callback trampolines, and C++20 coroutine awaiter for `AsyncFuture`.

### 10.1 Core Types

| C Type | C++ Wrapper | Description |
|--------|-------------|-------------|
| `OIFSHandle*` | `oifs::FileSystem` | Filesystem handle |
| `OIFSReadSession*` | `oifs::ReadSession` | Shared read session |
| `OIFSFileHandle*` | `oifs::FileReadHandle` | Pinned file in session |
| `OIFSPinnedBlock*` | (internal) | Page pin token |
| `OIFSAsyncFuture*` | `oifs::AsyncFuture` | Async operation future |
| `OIFSWriteBatch*` | `oifs::WriteBatch` | Multi-op atomic batch |

All wrappers are **move-only**, non-copyable, and destroy the underlying C handle in their destructor.

### 10.2 Filesystem Lifecycle

```cpp
#include <oifs.hpp>

// Open unencrypted
auto fs = oifs::FileSystem::open("data.img", 64 * 1024 * 1024);

// Open encrypted
auto fs = oifs::FileSystem::open_with_password("secure.img", 64 * 1024 * 1024, "pwd");

// Full options
oifs::OpenOptions opts;
opts.size = 64 * 1024 * 1024;
opts.password = "pwd";
opts.storage_mode = oifs::StorageMode::Mmap;
opts.journaled = true;
opts.cipher = oifs::EncryptionCipher::Aes256Gcm;
auto fs = oifs::FileSystem::open_with_options("data.img", opts);

// Read-only shared
auto ro = oifs::FileSystem::open_read_only("data.img", "pwd", oifs::StorageMode::Mmap);

// Master-Proxy
auto fs = oifs::FileSystem::get_or_open("data.img", 64 * 1024 * 1024);
auto fs = oifs::FileSystem::get_or_open_with_password("data.img", 64 * 1024 * 1024, "pwd");

// Close (RAII)
fs.close(); // or let destructor run
```

### 10.3 File I/O with `ByteView` / `MutableByteSpan`

```cpp
// Write from any contiguous byte range (vector, array, span, string_view)
std::vector<uint8_t> data = ...;
fs.write_file("file.bin", data); // ByteView overload

// Write at offset with policy
fs.write_file("file.bin", 4096, data, oifs::WritePolicy::Seekable64K, 3);

// Read into mutable buffer
std::vector<uint8_t> buf(4096);
std::size_t n = fs.read_at("file.bin", 0, oifs::MutableByteSpan(buf));

// Read entire file into vector
auto vec = fs.read_file("file.bin"); // throws if > MAX_READ_FILE_BYTES (2 GiB)
```

### 10.4 Shared Read Session & `PinnableSlice`

```cpp
// Amortized read session
auto session = fs.begin_read();

// Open file handle
auto fh = session.open_file("file.bin");
auto fh = session.open_inode(inode_id);

// Positional read (zero lock/lookup)
std::size_t n = fh.read_at(offset, oifs::MutableByteSpan(buf));

// True zero-copy mmap slice (Mmap only)
std::optional<oifs::ByteView> view = fh.try_mmap_view(offset, max_len);
if (view) process(view->data(), view->size());

// Unified pinnable slice (Mmap direct + FileIo page pin + fallback)
oifs::PinnableSlice slice;
std::size_t n = fh.read_pinnable(offset, max_len, slice);
if (slice.is_pinned()) {
    // Zero-copy: slice.data() points to pinned memory
    process(slice.data(), slice.size());
} else {
    // 1-copy fallback: slice.data() points to internal buffer
    process(slice.data(), slice.size());
}

// PinnableSlice is move-only, auto-releases pin on destruction
```

### 10.5 Async Future with C++20 Coroutine Support

```cpp
// Future-based
auto fut = fs.read_at_async(inode_id, offset, oifs::MutableByteSpan(buf));
if (fut.is_ready()) { /* inline fast-path */ }
int64_t result = fut.wait(); // blocks, throws on error

// C++20 coroutine awaiter (inline fast-path resumes immediately)
auto fut = fs.read_at_async(inode_id, offset, oifs::MutableByteSpan(buf));
int64_t n = co_await fut; // suspends only if not ready
```

> **Awaiter safety:** If the coroutine is cancelled/destroyed early from outside the waiter thread, `~Awaiter()` joins the background worker, holding the drop barrier until the Rust task stops touching any caller buffer (prevents UAF).

### 10.6 Lambda Callbacks

```cpp
// Async read with lambda
fs.read_at_async_cb(inode_id, offset, len,
    [](int64_t status, oifs::ByteView data) {
        if (status >= 0) process(data.data(), data.size());
    });

// Async create with lambda
fs.create_file_with_data_async_cb("new.bin", data,
    [](int64_t status_or_inode) {
        if (status_or_inode >= 0) std::cout << "Created inode " << status_or_inode << "\n";
    });
```

### 10.7 Multi-Operation Write Batch

```cpp
auto batch = fs.begin_write_batch()
    .create_file_with_data("a.bin", data1, oifs::WritePolicy::Raw)
    .create_file_with_data("b.bin", data2, oifs::WritePolicy::Seekable64K, 3)
    .mkdir("logs")
    .rename("b.bin", "logs/b.bin")
    .delete_file("temp.bin");

auto result = batch.commit();
// result.created_inodes: vector of created inode IDs
// result.ops_executed, result.wal_transactions
```

## 11. Cross-Image Operations

### 11.1 Whole-Image CoW Clone

```c
// Clones .img using fastest host OS CoW primitive:
// APFS clonefile (macOS), Linux FICLONE ioctl, or standard copy fallback.
uint8_t method;
int32_t rc = oifs_clone_image("src.img", "dst.img", &method);
// method: 0=APFS, 1=Linux FICLONE, 2=Standard Copy
```

```cpp
// C++
auto method = oifs::FileSystem::clone_image("src.img", "dst.img");
```

### 11.2 3-Tier File Transfer

```c
// Transfers file from src to dst using pipeline:
// Reflink -> copy_file_range -> Raw Block Copy -> Logical Re-encode (fallback across encryption)
OIFSTransferStats stats;
int32_t rc = oifs_transfer_file_to(src_fs, "src/file.bin", dst_fs, "dst/file.bin",
                                   OIFS_TRANSFER_FLAG_OVERWRITE, &stats);
// stats.method: 0=Reflink, 1=CopyFileRange, 2=RawBlockCopy, 3=LogicalReencode
```

```cpp
// C++
oifs::TransferOptions opts{.overwrite = true};
auto stats = fs.transfer_file_to("src/file.bin", dst_fs, "dst/file.bin", opts);
```

### 11.3 Sub-Range Splice

```c
// Splices byte range [src_off, src_off+len) from src_inode into [dst_off, dst_off+len) of dst_inode.
// trim_mode: 0=KEEP, 1=PUNCH_HOLE, 2=COLLAPSE
OIFSSpliceStats stats;
int32_t rc = oifs_splice_range_to(src_fs, src_inode, src_off,
                                  dst_fs, dst_inode, dst_off, len,
                                  OIFS_SPLICE_TRIM_PUNCH_HOLE, &stats);
```

```cpp
// C++
oifs::SpliceOptions opts{oifs::SpliceTrimMode::PunchHole};
auto stats = fs.splice_range_to(src_inode, src_off, dst_fs, dst_inode, dst_off, len, opts);
```

## 12. Online Maintenance & Diagnostics

```c
// Structural integrity check (fsck)
OIFSFsckReport report;
oifs_verify_integrity(fs, &report);
// report.is_clean, .orphan_inodes, .leaked_blocks, .missing_blocks, .cross_linked_blocks

// Fragmentation analysis
OIFSFragmentationStats stats;
oifs_analyze_fragmentation(fs, &stats);
// stats.total_blocks, .used_blocks, .free_blocks, .free_runs, .largest_free_run,
// .avg_gap_size, .fragmentation_ratio

// Online defragmentation
OIFSDefragStats dstats;
oifs_defragment(fs, &dstats);
// dstats.files_processed, .bytes_moved, .blocks_freed, .frag_before, .frag_after
```

## 13. Dynamic Auto-Grow, Resize & Vacuum

```c
// Auto-Grow config
OIFSAutoGrowConfig ag = {
    .enabled = 1,
    .allow_relayout = 1,
    .growth_factor = 1.5,
    .min_increment_bytes = 4 * 1024 * 1024,
    .max_size_bytes = 16 * 1024 * 1024
};
oifs_set_auto_grow(fs, &ag);

// Explicit grow
OIFSResizeStats rstats;
oifs_grow(fs, 128 * 1024 * 1024, &rstats);

// Resize (grow or shrink)
oifs_resize(fs, new_size, &rstats);

// Vacuum (compact trailing free space)
OIFSVacuumOptions vopts = {
    .min_headroom_bytes = 1024 * 1024,
    .headroom_percent = 15,
    .allow_relayout = 1
};
OIFSVacuumStats vstats;
oifs_vacuum(fs, &vopts, &vstats);
```

## 14. Custom Zstd Dictionary Management

```c
// Train dictionary from samples
OIFSByteSlice samples[] = { {data1, len1}, {data2, len2}, ... };
uint8_t dict_buf[4096];
int64_t dict_len = oifs_train_zstd_dict(samples, count, 4096, dict_buf, sizeof(dict_buf));

// Register (optionally set as default)
uint32_t dict_id = oifs_register_zstd_dict(fs, dict_buf, dict_len, 1);

// Set/clear default
oifs_set_default_zstd_dict(fs, dict_id);
oifs_set_default_zstd_dict(fs, 0); // clear

// Train directly from directory in image
oifs_train_zstd_dict_from_dir(fs, "corpus", 4096, 1024, dict_buf, sizeof(dict_buf));
```

## 15. Error Handling

All FFI functions follow a consistent convention:

- **Return value:** `0` on success, `-1` on error (functions returning pointers return `NULL` on error).
- **Error retrieval:** Call `oifs_last_error(handle, buf, buf_size)` on the **same thread** immediately after a failure. The `handle` may be `NULL` (queries thread-local error for handleless failures like `oifs_open`).
- **Thread-local storage:** Error messages are stored per-thread; no cross-thread contamination.

```c
if (oifs_write_file(fs, "file.bin", data, len) != 0) {
    char err[512];
    oifs_last_error(fs, err, sizeof(err));
    fprintf(stderr, "Write failed: %s\n", err);
}

// For async futures
if (oifs_async_wait(fut) < 0) {
    char err[512];
    oifs_async_last_error(fut, err, sizeof(err));
    fprintf(stderr, "Async failed: %s\n", err);
}
```

## 16. Thread Safety & Concurrency

| Object | Thread Safety |
|--------|---------------|
| `OIFSHandle*` (`FileSystem`) | **NOT thread-safe**. Each thread requiring filesystem access should open its own handle or implement external synchronization. |
| `OIFSReadSession*` (`ReadSession`) | Thread-safe for concurrent `oifs_session_open_file/inode` and `oifs_file_read_at`/`mmap_slice`/`pin_slice`. |
| `OIFSFileHandle*` (`FileReadHandle`) | Thread-safe for concurrent reads; holds its own `Arc` to the session. |
| `OIFSAsyncFuture*` (`AsyncFuture`) | Thread-safe for `oifs_async_poll`/`wait`/`free` from any thread. |
| `OIFSWriteBatch*` (`WriteBatch`) | NOT thread-safe; single-threaded builder. |

> **Note:** The C++ RAII wrappers (`FileSystem`, `ReadSession`, `FileReadHandle`, `AsyncFuture`, `WriteBatch`) are move-only and may be safely moved between threads. Destruction on any thread is safe.

## 17. FUSE Kernel Protocol Integration

OIFS implements a FUSE Kernel ABI v7.28 frame dispatcher for userspace filesystem mounts:

```c
// Dispatch raw FUSE request frame, write response frame to resp_buf.
// Returns response length (>=16 for request/reply, 0 for one-way like FUSE_FORGET),
// or -1 on error/insufficient resp_cap.
int64_t n = oifs_fuse_dispatch_frame(fs, req_buf, req_len, resp_buf, resp_cap);
```

- Open FUSE file/directory handles (`fh`) persist across calls on the same `OIFSHandle`.
- Read-only handles automatically reject mutating opcodes with `-EROFS`.

## 18. Common Pitfalls

| Pitfall | Symptom | Fix |
|---------|---------|-----|
| Forgetting `OIFS_CHECK_VERSION()` | Crash or silent corruption with older `liboifs` | Call at startup before any OIFS function |
| Not calling `oifs_flush` before `oifs_close` | Data loss on power failure | Explicit `oifs_flush` or `oifs_flush_async` |
| Using single `OIFSHandle*` from multiple threads | Data races, corruption | Open per-thread handle or use external mutex |
| Ignoring `oifs_file_mmap_slice` return `1` | Use-after-free on compressed/encrypted files | Always check return; fallback to `oifs_file_read_at` |
| Not calling `oifs_pinned_block_free` on FileIo pins | Memory leak (Arc never released) | Always free pin token when done |
| Freeing buffer before `oifs_async_free` on slow future | Use-after-free | `oifs_async_free` blocks until background write finishes |
| Passing non-NULL empty string `""` as password | Silent unencrypted open | Pass `NULL` for unencrypted; never `""` |

## 19. Formal Verification

OIFS includes Kani formal verification proofs for critical FFI functions:

- **`oifs_check_version`**: Proves version policy soundness — never blocks newer, always blocks older, never overflows/panics for any symbolic input.
- **`policy_to_compression_mode`**: Proves totality and precedence (`SEEKABLE_64K > RAW > STREAM > DEFAULT`) for all symbolic `(policy_flags, zstd_level)`.
- **Resize/Vacuum/Auto-Grow conversions**: Proves total, panic-free, bounds-preserving for all symbolic FFI inputs (including non-finite `growth_factor` and `headroom_percent > 100`).

Run with: `cargo kani --test ffi_version_test` (requires Kani toolchain).

## 20. Example: Complete C Workflow

```c
#include <oifs.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main() {
    // 1. Version handshake
    int status = OIFS_CHECK_VERSION();
    if (status == OIFS_VERSION_COMPAT_ERR) {
        char path[512]; oifs_loaded_path(path, sizeof(path));
        fprintf(stderr, "Outdated liboifs: %s\n", path); return 1;
    }

    // 2. Open encrypted filesystem
    OIFSHandle* fs = oifs_open_with_password("app.img", 64*1024*1024, "secret");
    if (!fs) { fprintf(stderr, "Open failed: "); char e[256]; oifs_last_error(NULL,e,sizeof(e)); fprintf(stderr, "%s\n", e); return 1; }

    // 3. Set strict durability
    oifs_set_durability_mode(fs, OIFS_DURABILITY_STRICT);

    // 4. Create directory & file
    oifs_mkdir(fs, "data");
    const char* payload = "Hello, OIFS FFI!";
    oifs_write_file(fs, "data/msg.txt", (uint8_t*)payload, strlen(payload));

    // 5. Chunked read
    uint8_t buf[64];
    int64_t n = oifs_read_at(fs, "data/msg.txt", 7, buf, 5);
    fwrite(buf, 1, n, stdout); // prints "OIFS "

    // 6. Cleanup
    oifs_flush(fs);
    oifs_close(fs);
    return 0;
}
```

## 21. Example: Complete C++ Workflow

```cpp
#include <oifs.hpp>
#include <iostream>
#include <vector>
#include <string>

int main() {
    // 1. Version handshake
    if (oifs::check_version() == -1) {
        std::cerr << "Outdated liboifs: " << oifs::loaded_path() << "\n";
        return 1;
    }

    // 2. Open with RAII
    auto fs = oifs::FileSystem::open_with_password("app.img", 64*1024*1024, "secret");
    fs.set_durability_mode(oifs::DurabilityMode::Strict);

    // 3. Write using ByteView
    std::string msg = "Hello, OIFS C++!";
    fs.write_file("data/msg.txt", oifs::ByteView(msg));

    // 4. Read into vector with zero-copy attempt
    auto session = fs.begin_read();
    auto fh = session.open_file("data/msg.txt");
    oifs::PinnableSlice slice;
    fh.read_pinnable(0, fh.size(), slice);

    if (slice.is_pinned()) {
        std::cout << "Zero-copy: " << slice.as_string_view() << "\n";
    } else {
        std::cout << "1-copy: " << slice.as_string_view() << "\n";
    }

    // 5. Async with C++20 coroutine (if available)
    #if defined(OIFS_HAS_CPP20_COROUTINE)
    auto fut = fs.read_at_async(fh.inode_id(), 0, oifs::MutableByteSpan(buf));
    std::size_t n = co_await fut;
    #endif

    // 6. RAII cleanup (flush + close)
    fs.flush();
    return 0;
}
```
