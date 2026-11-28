---
type: "Reference"
title: "OIFS FFI Integration Guide"
description: "Embedding OIFS via C/C++ FFI: build linkage, initialization, error handling, and async patterns."
tags: ["ffi", "c", "cpp", "integration", "embedding"]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-f9a8a5ec259e5381eba4c51a
    resource: repo://include/oifs.h
  - id: openwiki-source-b74bd574146fa2bcf5a3aea3
    resource: repo://include/oifs.hpp
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
---

# OIFS FFI Integration Guide

This guide explains how to embed the OIFS shared library (`liboifs.so` / `liboifs.dylib` / `oifs.dll`) into applications via the stable C ABI ([`include/oifs.h`](repo://include/oifs.h), [`src/ffi.rs`](repo://src/ffi.rs)) and the header-only C++17/20 RAII wrapper ([`include/oifs.hpp`](repo://include/oifs.hpp)). It covers building the cdylib/rlib, opaque handle lifecycle, multi-process IPC (Master-Proxy), synchronous and asynchronous I/O, zero-copy `PinnableSlice` reads, encryption, and common pitfalls.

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

OIFS uses a compile-time vs. runtime version compatibility check. The header embeds `OIFS_VERSION_MAJOR/MINOR/PATCH` (currently `1.7.0`). At startup, call `oifs_check_version()` to verify the loaded library matches or exceeds expectations.

**Policy: "Only block older versions; do NOT block newer versions."**

| Return Code | Constant | Meaning |
|-------------|----------|---------|
| 0 | `OIFS_VERSION_COMPAT_OK` | Exact version match — clean |
| 1 | `OIFS_VERSION_COMPAT_WARN` | Newer library loaded — permitted, logs warning |
| -1 | `OIFS_VERSION_COMPAT_ERR` | Older library loaded — **block**, incompatible |

```c
// C
if (oifs_check_version(OIFS_VERSION_MAJOR, OIFS_VERSION_MINOR, OIFS_VERSION_PATCH) == OIFS_VERSION_COMPAT_ERR) {
    fprintf(stderr, "Incompatible liboifs version\n");
    exit(1);
}
```

```cpp
// C++
if (oifs::check_version() == OIFS_VERSION_COMPAT_ERR) {
    throw std::runtime_error("Incompatible liboifs version");
}
```

The runtime library version is also queryable:

```c
const char* version = oifs_version_string(); // e.g., "1.7.0"
char path[4096];
oifs_loaded_path(path, sizeof(path)); // absolute filesystem path of loaded liboifs
```

## 4. Filesystem Handle Lifecycle

All operations require an `OIFSHandle*` obtained by opening or creating a container image.

### Open / Create (Read-Write)

| Function | Purpose |
|----------|---------|
| `oifs_open(path, size)` | Open existing or create new image; `size` bytes pre-allocates for new images, ignored for existing |
| `oifs_open_with_password(path, size, password)` | Same with AES-256-GCM encryption (XChaCha20-Poly1305 v2 also supported) |
| `oifs_open_with_options(path, size, password, storage_mode, journaled)` | Explicit storage mode + WAL journaling flag (password optional) |
| `oifs_open_with_cipher(path, size, password, storage_mode, journaled, cipher)` | Full control: `OIFS_CIPHER_AES256_GCM` (v3, default) or `OIFS_CIPHER_XCHACHA20_POLY1305` (v2) |

```c
OIFSHandle* h = oifs_open_with_cipher("data.img", 1024*1024*1024, "secret",
                                      OIFS_STORAGE_MODE_MMAP, 1, OIFS_CIPHER_AES256_GCM);
if (!h) { /* handle error */ }
```

### Open Read-Only (Multi-Process Shared)

```c
// Acquires shared F_RDLCK, never opens for writing, works on 0444 files
OIFSHandle* ro = oifs_open_read_only("data.img", "secret", OIFS_STORAGE_MODE_MMAP);
```

### Master-Proxy Handle Reuse (IPC)

Avoids re-opening the same image in the same process group; returns an existing master handle if already open.

```c
OIFSHandle* h = oifs_get_or_open("data.img", 1024*1024*1024);
OIFSHandle* h2 = oifs_get_or_open_with_password("data.img", 1024*1024*1024, "secret");
```

### Close & Flush

- `oifs_close(handle)` — destroys handle **without implicit flush** (caller must call `oifs_flush` first for durability)
- `oifs_flush(handle)` — explicit durability barrier (msync / WAL sync)

```c
oifs_flush(h);  // ensure durability
oifs_close(h);  // release handle
```

### Read-Only Query

```c
int is_ro = oifs_is_read_only(h);  // 1 = read-only, 0 = read-write, -1 = invalid
```

### Durability Mode

```c
oifs_set_durability_mode(h, OIFS_DURABILITY_LAZY);      // 0: OS page cache (default)
oifs_set_durability_mode(h, OIFS_DURABILITY_RANGE_ASYNC); // 1: batched async flush
oifs_set_durability_mode(h, OIFS_DURABILITY_STRICT);    // 2: sync msync/group commit
```

### Storage Engine Selection

```c
// At open time (see oifs_open_with_options)
OIFS_STORAGE_MODE_MMAP;    // 0: memory-mapped (default, fastest for reads)
OIFS_STORAGE_MODE_FILE_IO; // 1: pure pread/pwrite, zero mmap (containers, read-only media)
```

### I/O Backend (Advanced)

```c
oifs_set_io_backend(h, OIFS_IO_BACKEND_MMAP);    // 0: mmap (default)
oifs_set_io_backend(h, OIFS_IO_BACKEND_PREAD);   // 1: pread/pwrite
oifs_set_io_backend(h, OIFS_IO_BACKEND_IO_URING); // 2: io_uring (Linux, falls back to PREAD)
```

### Error Handling

Most FFI functions return `0` on success, `-1` on error. Retrieve the last error message:

```c
char errbuf[512];
oifs_last_error(handle, errbuf, sizeof(errbuf));
fprintf(stderr, "Error: %s\n", errbuf);
```

**Thread Safety**: The `OIFSHandle` is **not thread-safe**. Each thread needing filesystem access should open its own handle or implement external synchronization.

---

## 5. Directory Operations

```c
// List root directory
oifs_ls(handle, callback, user_data);

// List subdirectory
oifs_ls_dir(handle, "subdir", callback, user_data);

// Create directory
oifs_mkdir(handle, "subdir");
```

Callback signature:
```c
void list_cb(const char* name, uint64_t size, uint64_t mtime, void* user_data);
```

---

## 6. File Operations & Metadata

### Creation / Deletion / Rename

```c
oifs_create_file(handle, "file.txt");
oifs_create_or_open_file(handle, "file.txt"); // idempotent
oifs_delete_file(handle, "file.txt");
oifs_rename(handle, "old.txt", "new.txt");
```

### Metadata (`OIFSFileStat`)

```c
OIFSFileStat st;
if (oifs_stat(handle, "file.txt", &st) == 0) {
    // st.inode_id, st.size, st.compressed_size, st.created_at, st.modified_at,
    // st.is_dir, st.encrypted, st.seekable_64k, st.filter_typesize, ...
}
```

### Existence Check

```c
if (oifs_exists(handle, "file.txt") == 1) { /* exists */ }
```

---

## 7. Synchronous I/O

### Positional Read

```c
uint8_t buf[4096];
int64_t n = oifs_read_at(handle, "file.txt", 0, buf, sizeof(buf));
// Returns bytes read (>=0) or -1 on error
```

### Sequential Read / Write

```c
// Read entire file (offset 0)
oifs_read_file(handle, "file.txt", buf, sizeof(buf));

// Write entire file (auto compression)
oifs_write_file(handle, "file.txt", data, data_len);
```

### Extended Write with Policy

```c
// Write at offset with explicit compression policy
oifs_write_file_with_policy(handle, "file.txt", 0, data, data_len,
                            OIFS_WRITE_POLICY_STREAM, 3); // zstd level 3

// Policy flags (bitwise OR):
// OIFS_WRITE_POLICY_DEFAULT       = 0x00 (auto/stream)
// OIFS_WRITE_POLICY_RAW           = 0x01 (never compress)
// OIFS_WRITE_POLICY_STREAM        = 0x02 (stream with custom zstd_level)
// OIFS_WRITE_POLICY_SEEKABLE_64K  = 0x08 (seekable 64KB chunks)
```

### Single-Transaction Create + Write (Atomic)

```c
int64_t inode_id = oifs_create_file_with_data(handle, "file.txt", data, data_len,
                                              OIFS_WRITE_POLICY_DEFAULT, 0);
// Returns new inode_id (>=0) or -1 on error
```

### Truncate

```c
oifs_truncate_file(handle, "file.txt", new_size);
```

### Inode-Direct Operations (Skip Path Resolution)

```c
int64_t inode_id = oifs_resolve_path(handle, "file.txt");
int64_t n = oifs_read_at_inode(handle, inode_id, offset, buf, buf_size);
```

### Scatter-Gather Batch Read

```c
OIFSReadBatchItem items[2] = {
    { .inode_id = id1, .offset = 0, .buf = buf1, .buf_size = 4096 },
    { .inode_id = id2, .offset = 100, .buf = buf2, .buf_size = 2048 },
};
oifs_read_at_batch(handle, items, 2);
// Each items[i].result populated with bytes read or -1
```

---

## 8. Shared Read Session & Zero-Copy `PinnableSlice`

For high-throughput reads across many files, use a shared read session to amortize `RwLock` acquisition and inode lookups.

### C API

```c
// Begin session (acquires shared read lock)
OIFSReadSession* sess = oifs_begin_read(handle);

// Open file within session
OIFSFileHandle* fh = oifs_session_open_file(sess, "file.txt");
// or by inode
OIFSFileHandle* fh2 = oifs_session_open_inode(sess, inode_id);

// Positional read (no RwLock, no inode lookup)
int64_t n = oifs_file_read_at(fh, offset, buf, buf_size);

// True zero-copy mmap slice
const uint8_t* ptr = NULL;
uint64_t len = 0;
int32_t rc = oifs_file_mmap_slice(fh, offset, max_len, &ptr, &len);
// rc == 0: zero-copy success, ptr/len valid while fh/sess open
// rc == 1: zero-copy unavailable (compressed, encrypted, sparse, FileIo mode) — fallback to oifs_file_read_at
// rc == -1: error

// Cleanup
oifs_file_close(fh);
oifs_end_read(sess);
```

### C++ RAII: `PinnableSlice` (RocksDB-style Zero-Copy / 1-Copy Fallback)

```cpp
oifs::ReadSession sess = fs.begin_read();
oifs::FileReadHandle fh = sess.open_file("file.txt");

oifs::PinnableSlice slice;
fh.read_pinnable(offset, max_len, slice);

if (slice.is_pinned()) {
    // Zero-copy: slice.data() points directly into mmap
    process(slice.view());
} else {
    // 1-copy fallback: slice.data() points to internal buffer
    process(slice.view());
}
// slice destructor releases pinned handle reference automatically
```

**Zero-copy is available when:**
- Storage mode is `Mmap`
- File is uncompressed and unencrypted
- Range is contiguous in a single block extent
- No sparse holes

**Otherwise falls back to 1-copy** (reads into `PinnableSlice`'s internal `std::vector<uint8_t>`).

---

## 9. Asynchronous I/O

OIFS async operations use `OIFSAsyncFuture` with three completion patterns:

### Inline Fast-Path

Cache/mmap hits complete **immediately on the calling thread** — `oifs_async_poll()` returns `1` before any background work is scheduled.

### Group Commit

Concurrent async writes under `OIFS_DURABILITY_STRICT` share a single physical sync barrier per batch.

### Use-After-Free Safety

`oifs_async_free()` waits for any in-flight write into the caller's buffer to finish before returning (drop barrier).

### Future + Poll / Wait (C)

```c
// Async read
OIFSAsyncFuture* fut = oifs_read_at_async(handle, inode_id, offset, buf, buf_size);

// Non-blocking poll
while (oifs_async_poll(fut) == 0) {
    // do other work
}

// Blocking wait (returns bytes_read or -1)
int64_t result = oifs_async_wait(fut);

// Error details
char errbuf[512];
oifs_async_last_error(fut, errbuf, sizeof(errbuf));

// Release (waits for in-flight buffer writes)
oifs_async_free(fut);
```

### Async Write / Flush

```c
// Create file + write data async
OIFSAsyncFuture* fut = oifs_create_file_with_data_async(handle, "file.txt",
                                                        data, data_len,
                                                        OIFS_WRITE_POLICY_DEFAULT, 0);

// Write at offset async
OIFSAsyncFuture* fut = oifs_write_file_async(handle, "file.txt", offset,
                                             data, data_len,
                                             OIFS_WRITE_POLICY_DEFAULT, 0);

// Flush async
OIFSAsyncFuture* fut = oifs_flush_async(handle);
```

### Callback APIs (C)

```c
// Read callback
void read_cb(int64_t status_or_len, const uint8_t* data, size_t data_len, void* user_data) {
    if (status_or_len >= 0) {
        // data[0..data_len] valid for callback duration
    }
}
oifs_read_at_async_cb(handle, inode_id, offset, len, read_cb, user_data);

// Create file callback
void create_cb(int64_t status_or_inode, void* user_data) { ... }
oifs_create_file_with_data_async_cb(handle, "file.txt", data, data_len,
                                    policy, zstd_level, create_cb, user_data);
```

### C++ RAII: `AsyncFuture` with Coroutines

```cpp
oifs::AsyncFuture fut = fs.read_at_async(inode_id, offset, buffer);

// Poll
if (fut.is_ready()) { /* ... */ }

// Blocking wait
int64_t bytes = fut.wait(); // throws oifs::Error on failure

// C++20 coroutine (inline fast-path resumes immediately)
co_await fs.read_at_async(inode_id, offset, buffer);
// Resumes on caller thread for cache hits; suspends for cold reads

// Lambda callbacks
fs.read_at_async_cb(inode_id, offset, len,
    [](int64_t status, oifs::ByteView data) { /* ... */ });

fs.create_file_with_data_async_cb("file.txt", data, OIFS_WRITE_POLICY_DEFAULT, 0,
    [](int64_t status_or_inode) { /* ... */ });
```

---

## 10. Advanced Features

### SIMD Numeric Pre-Compression Filters

```c
OIFSFilterConfig filter = {
    .typesize = 8,    // element size: 1, 2, 4, or 8 (0 = disabled)
    .delta = 1,       // first-order delta encoding
    .shuffle = 1,     // byte shuffle
    .bitshuffle = 0   // bit shuffle
};

oifs_create_file_with_data_filtered(handle, "file.txt", data, len,
                                    OIFS_WRITE_POLICY_DEFAULT, 3, &filter);

oifs_write_file_with_filters(handle, "file.txt", offset, data, len,
                             OIFS_WRITE_POLICY_DEFAULT, 3, &filter);
```

### Cross-Image Operations

**Whole-Image CoW Clone:**
```c
uint8_t method;
oifs_clone_image("src.img", "dst.img", &method);
// method: OIFS_CLONE_METHOD_APFS_CLONEFILE (0), LINUX_FICLONE (1), STANDARD_COPY (2)
```

**3-Tier File Transfer (Reflink → copy_file_range → RawBlock → LogicalReencode):**
```c
OIFSTransferStats stats;
oifs_transfer_file_to(src_handle, "src.txt", dst_handle, "dst.txt",
                      OIFS_TRANSFER_FLAG_OVERWRITE, &stats);
// stats.method: REFLINK (0), COPY_FILE_RANGE (1), RAW_BLOCK_COPY (2), LOGICAL_REENCODE (3)
```

**Sub-Range Splice:**
```c
OIFSSpliceStats stats;
oifs_splice_range_to(src_handle, src_inode, src_off,
                     dst_handle, dst_inode, dst_off,
                     len, OIFS_SPLICE_TRIM_KEEP, &stats);
// trim_mode: KEEP (0), PUNCH_HOLE (1), COLLAPSE (2)
```

### Explicit Multi-Op Write Batch (Atomic)

```c
OIFSWriteBatch* batch = oifs_batch_begin(handle);
oifs_batch_create_file_with_data(batch, "a.txt", data1, len1, policy, level, NULL);
oifs_batch_mkdir(batch, "subdir");
oifs_batch_delete(batch, "old.txt");
oifs_batch_rename(batch, "old.txt", "new.txt");

OIFSBatchCommitResult result;
uint64_t created_inodes[10];
oifs_batch_commit(batch, &result, created_inodes, 10);
// result.ops_executed, result.wal_transactions, result.created_count
oifs_batch_free(batch);
```

### Zstd Dictionary Management

```c
// Register dictionary
int64_t dict_id = oifs_register_zstd_dict(handle, dict_buf, dict_len, 0);
// Set as default
oifs_set_default_zstd_dict(handle, dict_id);
// Train from samples
oifs_train_zstd_dict(samples, sample_count, max_dict_bytes, out_buf, out_cap);
// Train from directory
oifs_train_zstd_dict_from_dir(handle, "dir/", max_dict_bytes, max_samples, out_buf, out_cap);
```

### Online Maintenance

```c
OIFSFsckReport fsck;
oifs_verify_integrity(handle, &fsck);

OIFSFragmentationStats frag;
oifs_analyze_fragmentation(handle, &frag);

OIFSDefragStats defrag;
oifs_defragment(handle, &defrag);

// Auto-grow
OIFSAutoGrowConfig cfg = { .enabled = 1, .growth_factor = 1.5, ... };
oifs_set_auto_grow(handle, &cfg);
oifs_grow(handle, new_size, &resize_stats);
oifs_resize(handle, new_size, &resize_stats);

// Vacuum (reclaim space)
OIFSVacuumOptions vac = { .min_headroom_bytes = 1<<20, .headroom_percent = 15, ... };
oifs_vacuum(handle, &vac, &vacuum_stats);
```

---

## 11. FUSE Kernel Protocol Integration

Dispatch raw FUSE Kernel ABI v7.28 frames:

```c
uint8_t resp[64*1024];
int64_t resp_len = oifs_fuse_dispatch_frame(handle, req_buf, req_len, resp, sizeof(resp));
// Returns response byte length, 0 for FUSE_FORGET, -1 on error
```

- File handles (`fh`) persist across calls on the same `OIFSHandle`
- Read-only handles reject mutating opcodes with `-EROFS`

---

## 12. Language-Specific Binding Examples

### Python (ctypes)

```python
import ctypes
import os

lib = ctypes.CDLL(os.path.join(os.path.dirname(__file__), "target/release/liboifs.so"))

# Version check
lib.oifs_check_version.argtypes = [ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32]
lib.oifs_check_version.restype = ctypes.c_int32
if lib.oifs_check_version(1, 7, 0) == -1:
    raise RuntimeError("Incompatible liboifs version")

# Open
lib.oifs_open.argtypes = [ctypes.c_char_p, ctypes.c_uint64]
lib.oifs_open.restype = ctypes.c_void_p
handle = lib.oifs_open(b"data.img", 1024*1024*1024)

# Read
lib.oifs_read_at.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint64,
                             ctypes.POINTER(ctypes.c_uint8), ctypes.c_uint64]
lib.oifs_read_at.restype = ctypes.c_int64

buf = (ctypes.c_uint8 * 4096)()
n = lib.oifs_read_at(handle, b"file.txt", 0, buf, 4096)
data = bytes(buf[:n])

# Close
lib.oifs_close(handle)
```

### Node.js (node-ffi-napi)

```javascript
const ffi = require('ffi-napi');
const ref = require('ref-napi');

const lib = ffi.Library('./target/release/liboifs.dylib', {
  oifs_check_version: ['int32', ['uint32', 'uint32', 'uint32']],
  oifs_open: ['pointer', ['string', 'uint64']],
  oifs_read_at: ['int64', ['pointer', 'string', 'uint64', 'pointer', 'uint64']],
  oifs_close: ['void', ['pointer']],
  oifs_last_error: ['int32', ['pointer', 'pointer', 'uint32']],
});

if (lib.oifs_check_version(1, 7, 0) === -1) {
  throw new Error('Incompatible liboifs version');
}

const handle = lib.oifs_open('data.img', 1024*1024*1024);
const buf = Buffer.alloc(4096);
const n = lib.oifs_read_at(handle, 'file.txt', 0, buf, 4096);
const data = buf.subarray(0, n);

lib.oifs_close(handle);
```

### Go (CGO)

```go
package main

/*
#cgo LDFLAGS: -L${SRCDIR}/target/release -loifs -ldl
#include <oifs.h>
*/
import "C"
import (
    "fmt"
    "unsafe"
)

func main() {
    if C.oifs_check_version(C.OIFS_VERSION_MAJOR, C.OIFS_VERSION_MINOR, C.OIFS_VERSION_PATCH) == C.OIFS_VERSION_COMPAT_ERR {
        panic("Incompatible liboifs version")
    }

    handle := C.oifs_open(C.CString("data.img"), C.uint64_t(1024*1024*1024))
    if handle == nil {
        panic("Failed to open")
    }
    defer C.oifs_close(handle)

    buf := make([]byte, 4096)
    n := C.oifs_read_at(handle, C.CString("file.txt"), 0, (*C.uint8_t)(unsafe.Pointer(&buf[0])), C.uint64_t(len(buf)))
    fmt.Printf("Read %d bytes\n", n)
}
```

### Rust (bindgen / direct)

```rust
// Since OIFS is a Rust crate, prefer direct dependency:
use oifs::{DiskManager, CompressionMode};

let dm = DiskManager::open("data.img", 1024*1024*1024)?;
dm.create_file_with_data(parent, "file.txt", b"hello", CompressionMode::Auto)?;

// For true FFI from Rust:
extern "C" {
    fn oifs_open(path: *const c_char, size: u64) -> *mut OIFSHandle;
    // ...
}
```

---

## 13. Common Pitfalls & Checklist

| Pitfall | Solution |
|---------|----------|
| **Forgot version check** | Always call `oifs_check_version()` at startup |
| **No flush before close** | Call `oifs_flush(handle)` before `oifs_close(handle)` for durability |
| **Thread-unsafe handle sharing** | Open separate handles per thread or use external mutex |
| **Zero-copy lifetime** | `PinnableSlice` / `oifs_file_mmap_slice` pointers valid only while `FileReadHandle` / `ReadSession` / `OIFSHandle` alive |
| **Async buffer reuse** | Never reuse buffer passed to `oifs_read_at_async` until `oifs_async_free` returns (drop barrier) |
| **Read-only handle mutations** | `oifs_open_read_only` handles reject writes with `ReadOnly` error |
| **Null pointer deref** | Check all `*const c_char` and buffer pointers before calling FFI |
| **Embedded NUL in paths** | C++ wrapper validates; C callers must ensure no embedded NUL |

---

## 14. Quick Reference: Core Function Signatures

```c
// Version
int32_t oifs_check_version(uint32_t req_major, uint32_t req_minor, uint32_t req_patch);
const char* oifs_version_string(void);
int32_t oifs_loaded_path(char* buf, size_t buf_size);

// Lifecycle
OIFSHandle* oifs_open(const char* path, uint64_t size);
OIFSHandle* oifs_open_with_password(const char* path, uint64_t size, const char* password);
OIFSHandle* oifs_open_with_options(const char* path, uint64_t size, const char* password, uint8_t storage_mode, uint8_t journaled);
OIFSHandle* oifs_open_with_cipher(const char* path, uint64_t size, const char* password, uint8_t storage_mode, uint8_t journaled, uint8_t cipher);
OIFSHandle* oifs_open_read_only(const char* path, const char* password, uint8_t storage_mode);
OIFSHandle* oifs_get_or_open(const char* path, uint64_t size);
OIFSHandle* oifs_get_or_open_with_password(const char* path, uint64_t size, const char* password);
void oifs_close(OIFSHandle* handle);
int32_t oifs_flush(OIFSHandle* handle);
int32_t oifs_is_read_only(const OIFSHandle* handle);
int32_t oifs_encryption_cipher(const OIFSHandle* handle);

// Durability / Storage / I/O
int32_t oifs_set_durability_mode(OIFSHandle* handle, uint8_t mode);
int32_t oifs_set_file_io_cache_bytes(OIFSHandle* handle, size_t bytes);
int32_t oifs_set_io_backend(OIFSHandle* handle, uint8_t backend);
int32_t oifs_get_io_backend(const OIFSHandle* handle);

// Error
int32_t oifs_last_error(OIFSHandle* handle, char* buf, uint32_t buf_size);
int32_t oifs_async_last_error(const OIFSAsyncFuture* fut, char* buf, uint32_t buf_size);

// Directory
int32_t oifs_ls(OIFSHandle* handle, ListCallback cb, void* user_data);
int32_t oifs_ls_dir(OIFSHandle* handle, const char* path, ListCallback cb, void* user_data);
int32_t oifs_mkdir(OIFSHandle* handle, const char* path);

// File metadata
int32_t oifs_stat(OIFSHandle* handle, const char* path, OIFSFileStat* out_stat);
int32_t oifs_exists(OIFSHandle* handle, const char* path);
int64_t oifs_resolve_path(OIFSHandle* handle, const char* path);

// File ops
int32_t oifs_create_file(OIFSHandle* handle, const char* path);
int32_t oifs_create_or_open_file(OIFSHandle* handle, const char* path);
int32_t oifs_delete_file(OIFSHandle* handle, const char* path);
int32_t oifs_rename(OIFSHandle* handle, const char* old_path, const char* new_path);
int32_t oifs_truncate_file(OIFSHandle* handle, const char* filename, uint64_t new_size);

// Sync I/O
int64_t oifs_read_at(OIFSHandle* handle, const char* filename, uint64_t offset, uint8_t* buf, uint64_t buf_size);
int64_t oifs_read_file(OIFSHandle* handle, const char* filename, uint8_t* buf, uint64_t buf_size);
int32_t oifs_write_file(OIFSHandle* handle, const char* filename, const uint8_t* buf, uint64_t buf_size);
int32_t oifs_write_file_with_policy(OIFSHandle* handle, const char* filename, uint64_t offset, const uint8_t* buf, uint64_t buf_size, uint32_t policy_flags, int32_t zstd_level);
int64_t oifs_create_file_with_data(OIFSHandle* handle, const char* path, const uint8_t* buf, uint64_t buf_size, uint32_t policy_flags, int32_t zstd_level);
int64_t oifs_read_at_inode(OIFSHandle* handle, uint64_t inode_id, uint64_t offset, uint8_t* buf, uint64_t buf_size);
int32_t oifs_read_at_batch(OIFSHandle* handle, OIFSReadBatchItem* items, size_t count);

// Read session
OIFSReadSession* oifs_begin_read(OIFSHandle* handle);
void oifs_end_read(OIFSReadSession* session);
OIFSFileHandle* oifs_session_open_file(const OIFSReadSession* session, const char* path);
OIFSFileHandle* oifs_session_open_inode(const OIFSReadSession* session, uint64_t inode_id);
void oifs_file_close(OIFSFileHandle* file);
uint64_t oifs_file_size(const OIFSFileHandle* file);
uint64_t oifs_file_inode_id(const OIFSFileHandle* file);
int64_t oifs_file_read_at(const OIFSFileHandle* file, uint64_t offset, uint8_t* buf, uint64_t buf_size);
int32_t oifs_file_mmap_slice(const OIFSFileHandle* file, uint64_t offset, uint64_t max_len, const uint8_t** out_ptr, uint64_t* out_len);

// Async
OIFSAsyncFuture* oifs_read_at_async(OIFSHandle* handle, uint64_t inode_id, uint64_t offset, uint8_t* buf, uint64_t buf_size);
OIFSAsyncFuture* oifs_create_file_with_data_async(OIFSHandle* handle, const char* path, const uint8_t* buf, uint64_t buf_size, uint32_t policy_flags, int32_t zstd_level);
OIFSAsyncFuture* oifs_write_file_async(OIFSHandle* handle, const char* path, uint64_t offset, const uint8_t* buf, uint64_t buf_size, uint32_t policy_flags, int32_t zstd_level);
OIFSAsyncFuture* oifs_flush_async(OIFSHandle* handle);
int32_t oifs_async_poll(const OIFSAsyncFuture* fut);
int64_t oifs_async_wait(OIFSAsyncFuture* fut);
void oifs_async_free(OIFSAsyncFuture* fut);
int32_t oifs_read_at_async_cb(OIFSHandle* handle, uint64_t inode_id, uint64_t offset, uint64_t len, OifsAsyncReadCallback cb, void* user_data);
int32_t oifs_create_file_with_data_async_cb(OIFSHandle* handle, const char* path, const uint8_t* buf, uint64_t buf_size, uint32_t policy_flags, int32_t zstd_level, OifsAsyncStatusCallback cb, void* user_data);
```
