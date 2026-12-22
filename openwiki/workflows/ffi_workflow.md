---
type: "Reference"
title: "FFI Integration Workflow"
openwiki_generated: true
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f9a8a5ec259e5381eba4c51a
    resource: repo://include/oifs.h
  - id: openwiki-source-b74bd574146fa2bcf5a3aea3
    resource: repo://include/oifs.hpp
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-bbb9785c826d2923a01e6e09
    resource: repo://tests/ffi_c_cpp_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---


# FFI Integration Workflow

This document provides a complete end-to-end workflow for integrating the OIFS C FFI interface into C/C++ applications. It covers project setup and build configuration, the opaque handle lifecycle, synchronous and asynchronous I/O patterns, zero-copy read sessions, cross-language error handling, and deployment considerations. The FFI bindings are defined in [include/oifs.h](repo://include/oifs.h) with a header-only C++17/20 RAII wrapper in [include/oifs.hpp](repo://include/oifs.hpp), implemented in [src/ffi.rs](repo://src/ffi.rs).

---

## 1. Project Setup & Build Configuration

### 1.1 Building the Shared Library

OIFS is a `cdylib` crate. Build the dynamic library with Cargo:

```bash
# Release build (optimized, no debug symbols)
cargo build --release

# Output artifacts:
#   target/release/liboifs.so     (Linux)
#   target/release/liboifs.dylib  (macOS)
#   target/release/oifs.dll       (Windows)
```

The `Cargo.toml` declares both `cdylib` (for C/C++ FFI) and `rlib` (for Rust consumers):

```toml
[lib]
crate-type = ["cdylib", "rlib"]
```

### 1.2 C/C++ Compiler Flags

```bash
# GCC / Clang (C11)
-I/path/to/oifs/include -std=c11 -Wall -Wextra -Wpedantic -Werror

# GCC / Clang (C++17)
-I/path/to/oifs/include -std=c++17 -Wall -Wextra -Wpedantic -Werror -pthread

# MSVC (C++)
/I"C:\path\to\oifs\include" /std:c++17 /W4 /WX
```

### 1.3 Linker Configuration

| Platform | Linker Flags | Runtime Path |
|----------|--------------|--------------|
| Linux | `-L/path/to/oifs/target/release -loifs -ldl` | `LD_LIBRARY_PATH` or `-Wl,-rpath,/path/to/oifs/target/release` |
| macOS | `-L/path/to/oifs/target/release -loifs` | `DYLD_LIBRARY_PATH` or `-Wl,-rpath,@loader_path/../lib` |
| Windows (MSVC) | `/LIBPATH:C:\path\to\oifs\target\release oifs.lib` | Place `oifs.dll` next to executable or in `PATH` |
| Windows (MinGW) | `-L/path/to/oifs/target/release -loifs` | `PATH` or copy `oifs.dll` |

**Note**: Linux requires `-ldl` for the `oifs_loaded_path` symbol resolution.

### 1.4 CMake Integration (Example)

```cmake
cmake_minimum_required(VERSION 3.15)
project(MyOIFSApp LANGUAGES C CXX)

find_library(OIFS_LIB
  NAMES oifs
  PATHS /path/to/oifs/target/release
  NO_DEFAULT_PATH
)

find_path(OIFS_INCLUDE_DIR
  NAMES oifs.h
  PATHS /path/to/oifs/include
  NO_DEFAULT_PATH
)

if(NOT OIFS_LIB OR NOT OIFS_INCLUDE_DIR)
  message(FATAL_ERROR "OIFS not found. Set OIFS_ROOT_DIR or install to standard prefix.")
endif()

add_executable(my_app src/main.c)
target_include_directories(my_app PRIVATE ${OIFS_INCLUDE_DIR})
target_link_libraries(my_app PRIVATE ${OIFS_LIB})

if(UNIX AND NOT APPLE)
  target_link_libraries(my_app PRIVATE dl)
  target_link_options(my_app PRIVATE "-Wl,-rpath,${CMAKE_INSTALL_PREFIX}/lib")
endif()
```

### 1.5 Makefile Integration (Example)

```makefile
OIFS_ROOT ?= /path/to/oifs
OIFS_INC  = -I$(OIFS_ROOT)/include
OIFS_LIB  = -L$(OIFS_ROOT)/target/release -loifs

ifeq ($(UNAME_S),Linux)
  OIFS_LIB += -ldl
  LDFLAGS  += -Wl,-rpath,$(OIFS_ROOT)/target/release
endif

CFLAGS   = -std=c11 -Wall -Wextra -Wpedantic -Werror $(OIFS_INC)
CXXFLAGS = -std=c++17 -Wall -Wextra -Wpedantic -Werror -pthread $(OIFS_INC)

all: demo_c demo_cpp

demo_c: demo.c
	$(CC) $(CFLAGS) $< $(OIFS_LIB) -o $@

demo_cpp: demo.cpp
	$(CXX) $(CXXFLAGS) $< $(OIFS_LIB) -o $@
```

---

## 2. Version Handshake (Mandatory at Startup)

Every application **must** perform a version handshake immediately after loading the library. The header embeds compile-time constants (`OIFS_VERSION_MAJOR`, `OIFS_VERSION_MINOR`, `OIFS_VERSION_PATCH`, `OIFS_VERSION_STRING`, `OIFS_VERSION_CODE`). The runtime library exposes matching getters.

```c
#include <stdio.h>
#include "oifs.h"

int main(void) {
    // Convenience macro: checks header version against runtime library
    int v_status = OIFS_CHECK_VERSION();

    if (v_status == OIFS_VERSION_COMPAT_ERR) {
        // Loaded library is OLDER than headers: FATAL, abort
        char lib_path[512] = {0};
        oifs_loaded_path(lib_path, sizeof(lib_path));
        fprintf(stderr, "FATAL: Outdated liboifs at '%s' (v%s), need >= v%s\n",
                lib_path, oifs_version_string(), OIFS_VERSION_STRING);
        return 1;
    } else if (v_status == OIFS_VERSION_COMPAT_WARN) {
        // Loaded library is NEWER: allowed, but warn
        fprintf(stderr, "WARN: Newer liboifs (v%s) than headers (v%s)\n",
                oifs_version_string(), OIFS_VERSION_STRING);
    }
    // v_status == OIFS_VERSION_COMPAT_OK: exact match

    // Optional: Query individual version components
    printf("Running against liboifs v%u.%u.%u\n",
           oifs_version_major(), oifs_version_minor(), oifs_version_patch());

    // ... continue with filesystem operations
}
```

**Version Policy**: "Only block older versions; do NOT block newer versions."
- `OIFS_VERSION_COMPAT_OK` (0): Exact version match
- `OIFS_VERSION_COMPAT_WARN` (1): Newer library loaded (permitted)
- `OIFS_VERSION_COMPAT_ERR` (-1): Older library loaded (blocked)

You can also retrieve the absolute filesystem path from which the dynamic library was loaded via `oifs_loaded_path(buf, buf_size)`.

**C++ RAII**:
```cpp
#include <oifs.hpp>
using namespace oifs;

int main() {
    assert(check_version() == OIFS_VERSION_COMPAT_OK);
    std::cout << "liboifs version: " << version_string() << "\n";
    std::cout << "Loaded from: " << loaded_path() << "\n";
}
```

---

## 3. Lifecycle Management

### 3.1 Opening Filesystem Images

| Function | Purpose |
|----------|---------|
| `oifs_open(path, size)` | Open existing or create new unencrypted image |
| `oifs_open_with_password(path, size, password)` | Open/create encrypted image (Argon2id → 256-bit AEAD key) |
| `oifs_open_with_options(path, size, password, storage_mode, journaled)` | Explicit storage mode & WAL journaling |
| `oifs_open_with_cipher(path, size, password, storage_mode, journaled, cipher)` | Explicit creation-time cipher suite |
| `oifs_open_read_only(path, password, storage_mode)` | Read-only with shared `F_RDLCK` (supports `0444` images) |
| `oifs_get_or_open(path, size)` | Process-level deduplication (reuses existing `DiskManager`) |
| `oifs_get_or_open_with_password(path, size, password)` | Deduplication for encrypted images |

```c
// Create new 16 MB image or open existing
OIFSHandle* handle = oifs_open("/path/to/image.img", 16 * 1024 * 1024);
if (!handle) { /* handle error via oifs_last_error */ }

// Encrypted image with explicit options
OIFSHandle* handle = oifs_open_with_options("/path/to/encrypted.img",
                                             16 * 1024 * 1024,
                                             "password",
                                             OIFS_STORAGE_MODE_FILE_IO,  // zero mmap
                                             1);                          // journaled = true

// Read-only access (multiple processes can open same 0444 image)
OIFSHandle* ro_handle = oifs_open_read_only("/path/to/image.img", NULL, OIFS_STORAGE_MODE_MMAP);
int is_ro = oifs_is_read_only(ro_handle);  // 1 = read-only, 0 = read-write, -1 = error
```

**Storage Mode Constants**:
- `OIFS_STORAGE_MODE_MMAP` (0): Memory-mapped container (default)
- `OIFS_STORAGE_MODE_FILE_IO` (1): Pure positional `pread`/`pwrite` (zero mmap)

**Durability Constants**:
- `OIFS_DURABILITY_LAZY` (0): OS page-cache writeback (default)
- `OIFS_DURABILITY_RANGE_ASYNC` (1): Batched dirty-range async flush
- `OIFS_DURABILITY_STRICT` (2): Synchronous `msync` / `sync_data` barriers

**Cipher Suite Constants**:
- `OIFS_CIPHER_DEFAULT` (0): Uses default (`OIFS_CIPHER_AES256_GCM`)
- `OIFS_CIPHER_XCHACHA20_POLY1305` (2): XChaCha20-Poly1305 (v2)
- `OIFS_CIPHER_AES256_GCM` (3): C2SP XAES-256-GCM + AES-256-GCM-SIV (v3, default)

### 3.2 Session Registry & Deduplication

The process-wide session registry avoids duplicate file handles and mmap mappings for the same image path:

```c
// Returns existing handle if image already opened in this process
OIFSHandle* handle = oifs_get_or_open("/path/to/image.img", 0);

// Remove path from registry so file lock and mmap are released on oifs_close
int removed = oifs_session_unregister("/path/to/image.img");  // 1 = removed, 0 = not registered, -1 = error

// Clear all cached sessions (useful for testing or fork safety)
oifs_session_clear_registry();
```

### 3.3 Closing & Flushing

```c
// Flush all pending writes and WAL transactions
int rc = oifs_flush(handle);

// Set durability mode
oifs_set_durability_mode(handle, OIFS_DURABILITY_STRICT);

// Tune FileIo read cache size
oifs_set_file_io_cache_bytes(handle, 64 * 1024 * 1024);

// Close handle (decrements refcount; actual close when last ref drops)
oifs_close(handle);
```

### 3.4 C++ RAII Handle Management

```cpp
#include <oifs.hpp>
#include <memory>

using namespace oifs;

struct OIFSDeleter {
    void operator()(OIFSHandle* h) const noexcept { if (h) oifs_close(h); }
};
using UniqueOIFS = std::unique_ptr<OIFSHandle, OIFSDeleter>;

// Or use the wrapper's FileSystem class (C++20)
FileSystem fs = FileSystem::open("image.img", OpenOptions{.size = 16_MiB, .journaled = true});
```

---

## 4. Synchronous File & Directory Operations

### 4.1 Directory Operations

```c
// List root directory
void list_cb(const char* name, uint64_t size, uint64_t mtime, void* user_data) {
    printf("  %s (%llu bytes)\n", name, size);
}
oifs_ls(handle, list_cb, NULL);

// List arbitrary subdirectory
oifs_ls_dir(handle, "subdir/path", list_cb, NULL);

// Create directory
oifs_mkdir(handle, "new/subdir");
```

### 4.2 File Operations

```c
// Create empty file
oifs_create_file(handle, "path/to/file");

// Create or open existing
oifs_create_or_open_file(handle, "path/to/file");

// Delete file
oifs_delete_file(handle, "path/to/file");

// Rename / move
oifs_rename(handle, "old/path", "new/path");

// Sequential read (entire file from offset 0)
uint8_t buf[4096];
int64_t bytes = oifs_read_file(handle, "path/to/file", buf, sizeof(buf));

// Positional read (arbitrary offset)
int64_t bytes = oifs_read_at(handle, "path/to/file", 1024, buf, sizeof(buf));

// Write full file (create or overwrite from offset 0)
uint8_t data[] = "Hello, OIFS!";
oifs_write_file(handle, "path/to/file", data, sizeof(data));

// Positional write with explicit compression policy
oifs_write_file_with_policy(handle, "path/to/file", 1024,
                             data, sizeof(data),
                             OIFS_WRITE_POLICY_STREAM, 3);  // zstd level 3

// Truncate / extend file
oifs_truncate_file(handle, "path/to/file", 100);
```

**Write Policy Flags**:
- `OIFS_WRITE_POLICY_DEFAULT` (0x00): Auto / full-file stream compression
- `OIFS_WRITE_POLICY_RAW` (0x01): Never compress
- `OIFS_WRITE_POLICY_STREAM` (0x02): Stream compression with custom zstd level
- `OIFS_WRITE_POLICY_SEEKABLE_64K` (0x08): Seekable 64KB chunked compression

### 4.3 Atomic Single-Transaction File Creation

Create a file and write its initial payload in a single transaction (no intermediate visible state):

```c
// With default compression
int64_t inode_id = oifs_create_file_with_data(handle, "path/to/file",
                                               data, len,
                                               OIFS_WRITE_POLICY_DEFAULT, 0);

// With SIMD pre-compression filters
OIFSFilterConfig cfg = {.typesize = 4, .delta = 1, .shuffle = 1, .bitshuffle = 0};
int64_t inode_id = oifs_create_file_with_data_filtered(handle, "path/to/file",
                                                        data, len,
                                                        OIFS_WRITE_POLICY_STREAM, 3,
                                                        &cfg);
```

### 4.4 Direct Inode Operations (Path Resolution Bypass)

```c
// Resolve path to inode ID
int64_t inode_id = oifs_resolve_path(handle, "path/to/file");

// Read by inode ID (no path lookup)
int64_t bytes = oifs_read_at_inode(handle, inode_id, offset, buf, buf_size);

// Scatter-gather batch read under single read lock
OIFSReadBatchItem items[3] = {
    { .inode_id = id1, .offset = 0,   .buf = buf1, .buf_size = 4096 },
    { .inode_id = id2, .offset = 100, .buf = buf2, .buf_size = 2048 },
    { .inode_id = id3, .offset = 0,   .buf = buf3, .buf_size = 8192 },
};
oifs_read_at_batch(handle, items, 3);
// Each items[i].result contains bytes read (>=0) or -1 on per-item error
```

### 4.5 File Metadata & Existence

```c
// Stat (inode metadata)
OIFSFileStat stat = {0};
oifs_stat(handle, "path/to/file", &stat);
// stat.inode_id, .size, .compressed_size, .created_at, .modified_at
// stat.is_dir, .encrypted, .seekable_64k, .filter_typesize, .filter_delta, .filter_shuffle, .filter_bitshuffle

// Existence check
int exists = oifs_exists(handle, "path/to/file");  // 1 = exists, 0 = not found, -1 = error

// Query encryption cipher (0 = unencrypted, 1/2 = XChaCha20-Poly1305, 3 = XAES-256-GCM)
int cipher = oifs_encryption_cipher(handle);
```

---

## 5. Shared Read Sessions & Zero-Copy Access

For high-throughput read workloads, use a shared read session to amortize `RwLock` acquisition and inode lookups. File handles pinned from a session support true zero-copy mmap slices.

### 5.1 Session Lifecycle

```c
// Begin read session (acquires shared lock, caches inode lookups)
OIFSReadSession* session = oifs_begin_read(handle);
if (!session) { /* error */ }

// ... use session ...

// End session (releases shared lock)
oifs_end_read(session);
```

### 5.2 Opening Files from Session

```c
// By path
OIFSFileHandle* file = oifs_session_open_file(session, "path/to/file");
// By inode ID (faster, no path resolution)
OIFSFileHandle* file = oifs_session_open_inode(session, inode_id);

// Read from pinned file handle (zero RwLock, zero inode lookup)
int64_t bytes = oifs_file_read_at(file, offset, buf, buf_size);

// Query metadata
uint64_t size = oifs_file_size(file);
uint64_t inode_id = oifs_file_inode_id(file);

// Close file handle
oifs_file_close(file);
```

### 5.3 True Zero-Copy Mmap Slice (Mmap Storage Mode)

```c
const uint8_t* ptr = NULL;
uint64_t len = 0;

// Returns 0 = zero-copy OK (ptr/len valid while file/session open)
//          1 = zero-copy unavailable (fall back to oifs_file_read_at)
//         -1 = error
int rc = oifs_file_mmap_slice(file, offset, max_len, &ptr, &len);
if (rc == 0) {
    // Direct access to memory-mapped bytes: process ptr[0..len-1]
} else if (rc == 1) {
    // Fallback: use oifs_file_read_at
}
```

Zero-copy succeeds only for uncompressed, unencrypted files on `Mmap` storage mode at contiguous block boundaries.

### 5.4 True Zero-Copy with FileIo Page Pinning

```c
const uint8_t* ptr = NULL;
uint64_t len = 0;
OIFSPinnedBlock* pin = NULL;

// Returns 0 = zero-copy OK, 1 = unavailable, -1 = error
int rc = oifs_file_pin_slice(file, offset, max_len, &ptr, &len, &pin);
if (rc == 0) {
    if (pin != NULL) {
        // FileIo: ptr points to pinned 4 KiB cache page, release with oifs_pinned_block_free
    } else {
        // Mmap: ptr points directly into memory-mapped image
    }
    // Use ptr[0..len-1] ...
    if (pin) oifs_pinned_block_free(pin);
} else if (rc == 1) {
    // Fallback: use oifs_file_read_at
}
```

### 5.5 C++ Zero-Copy ReadSession & PinnableSlice

```cpp
#include <oifs.hpp>
using namespace oifs;

// Amortized read lock + inode cache
ReadSession session(oifs_begin_read(fs.get()));

// Open file by path or inode
FileReadHandle fh = session.open_file("data.bin");
FileReadHandle fh = session.open_inode(inode_id);

// Positional read
std::vector<uint8_t> buf(fh.size());
fh.read_at(0, MutableByteSpan(buf.data(), buf.size()));

// Zero-copy mmap view (Mmap storage mode, uncompressed/unencrypted)
auto view = fh.try_mmap_view(0, fh.size());
if (view) {
    // view->data() points directly into mmap
}

// PinnableSlice: zero-copy on Mmap OR FileIo single-block cached pages
PinnableSlice slice;
size_t n = fh.read_pinnable(offset, max_len, slice);
if (slice.is_pinned()) {
    // slice.data() is zero-copy (mmap or pinned FileIo page)
    process_data(slice.view());
} else {
    // slice.data() is 1-copy fallback buffer
    process_data(slice.view());
}
```

---

## 6. Asynchronous I/O

The async API uses an **Inline Fast-Path**: cache/mmap hits complete immediately on the calling thread (`oifs_async_poll` returns `1`), while cold reads and compressed/encrypted decodes execute on a persistent background pool. Write operations use **Group Commit**: concurrent async writes under `OIFS_DURABILITY_STRICT` share a single physical sync barrier per batch.

### 6.1 Future-Based API (Polling Loop)

```c
// Async read (by inode ID)
OIFSAsyncFuture* fut = oifs_read_at_async(handle, inode_id, offset, buf, buf_size);
if (!fut) { /* error */ }

// Poll without blocking: 1 = ready, 0 = pending, -1 = invalid
while (oifs_async_poll(fut) == 0) {
    // Do other work, or sleep/yield
}

// Wait for completion and get result (bytes read or -1 on error)
int64_t result = oifs_async_wait(fut);

// Retrieve error message on failure
if (result < 0) {
    char errbuf[256];
    oifs_async_last_error(fut, errbuf, sizeof(errbuf));
    fprintf(stderr, "Async read failed: %s\n", errbuf);
}

// Release future (waits for in-flight write to caller's buffer if needed)
oifs_async_free(fut);
```

### 6.2 Async Write / Create / Flush

```c
// Async create file with data (Group Commit)
OIFSAsyncFuture* fut = oifs_create_file_with_data_async(handle, "path",
                                                         data, len,
                                                         OIFS_WRITE_POLICY_STREAM, 3);

// Async write at offset
OIFSAsyncFuture* fut = oifs_write_file_async(handle, "path", offset,
                                              data, len,
                                              OIFS_WRITE_POLICY_RAW, 0);

// Async flush
OIFSAsyncFuture* fut = oifs_flush_async(handle);
```

### 6.3 Callback-Based API

```c
void read_cb(int64_t status_or_len, const uint8_t* data, size_t data_len, void* user_data) {
    if (status_or_len >= 0) {
        // data[0..data_len-1] valid for callback duration
    } else {
        // Error
    }
}

// Async read with callback
int rc = oifs_read_at_async_cb(handle, inode_id, offset, len,
                                read_cb, user_data);

void create_cb(int64_t status_or_inode, void* user_data) {
    if (status_or_inode >= 0) {
        // File created with inode_id = status_or_inode
    }
}

// Async create with callback
int rc = oifs_create_file_with_data_async_cb(handle, "path", data, len,
                                              policy, zstd_level,
                                              create_cb, user_data);
```

### 6.4 Use-After-Free Safety

`oifs_async_free` blocks until any background task writing into the caller's buffer completes, guaranteeing the buffer is never accessed after `oifs_async_free` returns. This is enforced by the `wait_on_drop = true` policy in the Rust `OifsAsyncTask` implementation.

### 6.5 C++ AsyncFuture with C++20 Coroutines

```cpp
#if __cplusplus >= 202002L && defined(__cpp_impl_coroutine)
// co_await support for AsyncFuture
auto read_async = [&](uint64_t inode, uint64_t off, std::vector<uint8_t>& buf) -> int64_t {
    AsyncFuture fut(oifs_read_at_async(fs.get(), inode, off, buf.data(), buf.size()));
    co_await fut;  // suspends if not ready (inline fast-path resumes immediately)
    co_return fut.wait();
};
#endif
```

---

## 7. I/O Backend Configuration

Switch the I/O engine backend at runtime:

```c
// Backends: 0 = Mmap, 1 = Pread, 2 = IoUring (Linux, falls back to Pread)
oifs_set_io_backend(handle, OIFS_IO_BACKEND_IO_URING);

// Query current backend
int backend = oifs_get_io_backend(handle);
```

**Backend Constants**:
- `OIFS_IO_BACKEND_MMAP` (0): Memory-mapped I/O (default)
- `OIFS_IO_BACKEND_PREAD` (1): Positional `pread`/`pwrite`
- `OIFS_IO_BACKEND_IO_URING` (2): Linux `io_uring` (falls back to Pread if unsupported)

---

## 8. Cross-Image CoW Clone, Transfer & Splice

### 8.1 Clone Entire Image (CoW)

```c
uint8_t method = 0;
int rc = oifs_clone_image("/src.img", "/dst.img", &method);
// method: 0 = APFS clonefile, 1 = Linux FICLONE, 2 = Standard copy
```

### 8.2 Transfer File Between Images (3-Tier Fast Path)

```c
OIFSTransferStats stats = {0};
int rc = oifs_transfer_file_to(src_handle, "/src/file",
                                dst_handle, "/dst/file",
                                OIFS_TRANSFER_FLAG_OVERWRITE,
                                &stats);
// Stats: logical_bytes, physical_bytes, extents_transferred, method
```

**Transfer Methods (tiered fast-path)**:
1. `OIFS_TRANSFER_METHOD_REFLINK` (0): `FICLONE` / `clonefile` (CoW)
2. `OIFS_TRANSFER_METHOD_COPY_FILE_RANGE` (1): Kernel `copy_file_range`
3. `OIFS_TRANSFER_METHOD_RAW_BLOCK_COPY` (2): Raw block copy (same encryption)
4. `OIFS_TRANSFER_METHOD_LOGICAL_REENCODE` (3): Logical re-encode (across encryption boundaries)

**Flags**: `OIFS_TRANSFER_FLAG_MOVE` (0x01), `OIFS_TRANSFER_FLAG_OVERWRITE` (0x02)

### 8.3 Splice Sub-Range Between Files

```c
OIFSSpliceStats stats = {0};
int rc = oifs_splice_range_to(src_handle, src_inode, src_off,
                               dst_handle, dst_inode, dst_off,
                               len,
                               OIFS_SPLICE_TRIM_PUNCH_HOLE,  // trim mode
                               &stats);
```

**Trim Modes**: `OIFS_SPLICE_TRIM_KEEP` (0), `OIFS_SPLICE_TRIM_PUNCH_HOLE` (1), `OIFS_SPLICE_TRIM_COLLAPSE` (2)

---

## 9. SIMD Numeric Pre-Compression Filters

Apply fast SIMD filters (delta, shuffle, bitshuffle) before compression for numerical data:

```c
OIFSFilterConfig cfg = {
    .typesize = 4,      // element size: 1, 2, 4, or 8 (0 = disabled)
    .delta = 1,         // first-order delta encoding
    .shuffle = 1,       // byte shuffle
    .bitshuffle = 0     // bit shuffle
};

// Atomic create with filters
int64_t inode_id = oifs_create_file_with_data_filtered(handle, "/path",
                                                        data, len,
                                                        OIFS_WRITE_POLICY_STREAM, 3,
                                                        &cfg);

// Write with filters at offset
int rc = oifs_write_file_with_filters(handle, "/path", offset,
                                       data, len,
                                       OIFS_WRITE_POLICY_STREAM, 3,
                                       &cfg);
```

Pass `NULL` for `filter_cfg` to disable all filters.

---

## 10. Online Maintenance & Diagnostics

### 10.1 Full Structural Consistency Check (fsck)

```c
OIFSFsckReport report = {0};
int rc = oifs_verify_integrity(handle, &report);
// report.is_clean, .orphan_inodes, .leaked_blocks, .missing_blocks, .cross_linked_blocks
```

### 10.2 Fragmentation Analysis

```c
OIFSFragmentationStats stats = {0};
int rc = oifs_analyze_fragmentation(handle, &stats);
// stats.total_blocks, .used_blocks, .free_blocks, .free_runs, .largest_free_run
// stats.avg_gap_size, .fragmentation_ratio
```

### 10.3 Online Defragmentation

```c
OIFSDefragStats stats = {0};
int rc = oifs_defragment(handle, &stats);
// stats.files_processed, .bytes_moved, .blocks_freed, .frag_before, .frag_after
```

---

## 11. Dynamic Auto-Grow, Resize & Vacuum

### 11.1 Configure Auto-Grow

```c
OIFSAutoGrowConfig cfg = {
    .enabled = 1,
    .allow_relayout = 1,
    .growth_factor = 1.5,
    .min_increment_bytes = 4 * 1024 * 1024,
    .max_size_bytes = 0  // 0 = unlimited
};
oifs_set_auto_grow(handle, &cfg);

// Query current config
OIFSAutoGrowConfig current = {0};
oifs_get_auto_grow(handle, &current);
```

### 11.2 Explicit Grow / Resize

```c
OIFSResizeStats stats = {0};
oifs_grow(handle, 100 * 1024 * 1024, &stats);    // Grow to at least 100 MB
oifs_resize(handle, 50 * 1024 * 1024, &stats);    // Grow or shrink to 50 MB
```

### 11.3 Vacuum (Compact Trailing Free Space)

```c
OIFSVacuumOptions opts = {
    .min_headroom_bytes = 1024 * 1024,
    .headroom_percent = 15,
    .min_image_bytes = 0,
    .allow_relayout = 1
};
OIFSVacuumStats stats = {0};
oifs_vacuum(handle, &opts, &stats);
```

---

## 12. Cross-Language Error Handling

All operations return `-1` or `NULL` on error. Error state is **thread-local and handle-isolated**. Successful calls clear it; failures populate it.

### 12.1 C Error Retrieval

```c
OIFSHandle* handle = oifs_open("/path/to/image.img", size);
if (!handle) {
    char errbuf[256];
    oifs_last_error(NULL, errbuf, sizeof(errbuf));  // NULL handle = thread error
    fprintf(stderr, "Open failed: %s\n", errbuf);
}

// Or with an existing handle
int rc = oifs_write_file(handle, "/path", data, len);
if (rc < 0) {
    char errbuf[256];
    oifs_last_error(handle, errbuf, sizeof(errbuf));
    fprintf(stderr, "Write failed: %s\n", errbuf);
}
```

**Function signature**:
```c
int32_t oifs_last_error(OIFSHandle *handle, char *buf, uint32_t buf_size);
```
- Returns `0` on success, `-1` if `buf` is `NULL` or `buf_size == 0`
- Copies NUL-terminated message into `buf`, truncating cleanly if needed
- `handle` may be `NULL` to query handleless or failed-open errors on the current thread

### 12.2 C++ Exception Wrapper

```cpp
#include <oifs.hpp>
using namespace oifs;

try {
    oifs_write_file(fs.get(), "file", data.data(), data.size());
} catch (const Error& e) {
    std::cerr << "OIFS error: " << e.what() << '\n';
}
```

The `oifs::Error` class wraps `oifs_last_error` and provides a `std::runtime_error`-compatible interface.

### 12.3 Async Error Retrieval

```c
int64_t result = oifs_async_wait(fut);
if (result < 0) {
    char errbuf[256];
    oifs_async_last_error(fut, errbuf, sizeof(errbuf));
    fprintf(stderr, "Async failed: %s\n", errbuf);
}
oifs_async_free(fut);
```

---

## 13. FUSE Kernel Protocol Dispatch

For userspace filesystem implementations, dispatch raw FUSE ABI frames:

```c
// req_buf: incoming FUSE request frame (fuse_in_header + payload)
// resp_buf: output buffer for response frame (must hold at least 16 bytes for header)
int64_t resp_len = oifs_fuse_dispatch_frame(handle, req_buf, req_len, resp_buf, resp_cap);
// Returns response byte length (>= 16), or 0 for one-way notifications (FUSE_FORGET), -1 on error
```

File handles opened via `FUSE_OPEN`/`FUSE_CREATE`/`FUSE_OPENDIR` persist across calls on the same `OIFSHandle`. Read-only handles enforce `-EROFS` on all mutating opcodes.

---

## 14. Explicit Multi-Op Write Batch

Group multiple filesystem mutations into a single WAL transaction:

```c
OIFSWriteBatch* batch = oifs_batch_begin(handle);

// Add operations
oifs_batch_create_file_with_data(batch, "path", data, len, policy, level, filter_cfg);
oifs_batch_mkdir(batch, "newdir");
oifs_batch_rename(batch, "old", "new");
oifs_batch_delete(batch, "remove");

// Commit atomically
OIFSBatchCommitResult result = {0};
uint64_t created_inodes[16];
oifs_batch_commit(batch, &result, created_inodes, 16);
// result.ops_executed, .wal_transactions, .created_count

oifs_batch_free(batch);
```

---

## 15. Custom Zstd Dictionary Management

```c
// Register a custom dictionary
int64_t dict_id = oifs_register_zstd_dict(handle, dict_buf, dict_len, 1 /* set_as_default */);

// Set default dictionary
oifs_set_default_zstd_dict(handle, dict_id);

// Train dictionary from directory contents
uint8_t out_buf[112640];
int64_t trained_len = oifs_train_zstd_dict_from_dir(handle, "directory", 100*1024, 1000,
                                                     out_buf, sizeof(out_buf));
```

---

## 16. Runtime Observability Metrics

```c
OIFSMetricsSnapshot metrics = {0};
oifs_get_metrics(handle, &metrics);
// metrics.read, .write, .metadata, .lookup, .flush, .lock_wait, .storage_sync, .ipc_rtt
// metrics.bytes_read, .bytes_written, .wal_commits, .wal_checkpoints
// metrics.inode_cache, .dir_cache, .chunk_read_cache, .decoded_blob_cache, .data_page_cache

oifs_reset_metrics(handle);
oifs_set_metrics_enabled(handle, 1);
```

---

## 17. Sparse Seeking & Extended Attributes

```c
// Seek to next data region
uint64_t offset;
int found = oifs_seek_data(handle, inode_id, start_offset, &offset);

// Seek to next hole (sparse region)
int found = oifs_seek_hole(handle, inode_id, start_offset, &offset);

// POSIX extended attributes
oifs_set_xattr(handle, "path", "user.key", value, value_len, OIFS_XATTR_CREATE);
int64_t len = oifs_get_xattr(handle, "path", "user.key", out_buf, out_cap);
oifs_remove_xattr(handle, "path", "user.key");
```

---

## 18. Daemonless Shared-Disk Multi-Process (SharedVolume / SharedImagePool)

OIFS supports daemonless multi-process access over local FS, NFSv3/v4, and Lustre using narrow byte-range `fcntl` locks.

### 18.1 SharedVolume Lifecycle

```c
OIFSSharedDiskOptions opts = {
    .coherence = OIFS_SHARED_COHERENCE_NETWORK_STRICT,
    .durability = OIFS_DURABILITY_STRICT,
    .lock_timeout_ms = 10000,
    .auto_grow_enabled = 1,
    .auto_grow_max_size_bytes = 1024 * 1024 * 1024
};

OIFSSharedVolume* vol = oifs_shared_volume_create("path.img", size, "password",
                                                   OIFS_CIPHER_AES256_GCM, &opts);
// or open existing
OIFSSharedVolume* vol = oifs_shared_volume_open("path.img", "password", 0, &opts);

// Metadata & operations
oifs_shared_volume_mkdir(vol, "dir", &out_inode);
oifs_shared_volume_rename(vol, "old", "new");
oifs_shared_volume_remove(vol, "path");
OIFSSharedStat stat = {0};
oifs_shared_volume_stat(vol, "path", &stat);

// Shared readers (thread-safe, concurrent leases)
OIFSSharedFileReader* reader = oifs_shared_volume_open_read(vol, "path");
oifs_shared_reader_read_at(reader, offset, buf, len);
oifs_shared_reader_close(reader);

// Shared writers (single-thread exclusive lease; commit consumes writer)
OIFSSharedFileWriter* writer = oifs_shared_volume_open_write(vol, "path");
oifs_shared_writer_write_all(writer, data, len);
oifs_shared_writer_commit(writer, &out_generation);
```

### 18.2 SharedImagePool (Bounded-FD Handle Pool)

```c
OIFSSharedImagePool* pool = oifs_shared_pool_new(64, &default_opts);
OIFSSharedVolume* vol = oifs_shared_pool_get_or_open(pool, "path.img", "password", 0, &opts);
// ... use vol ...
oifs_shared_pool_release(pool, vol);
oifs_shared_pool_free(pool);
```

---

## 19. Deployment Considerations

### 19.1 Library Distribution

| Artifact | Purpose |
|----------|---------|
| `liboifs.so` / `liboifs.dylib` / `oifs.dll` | Dynamic library for FFI consumers |
| `include/oifs.h` | C header (stable ABI) |
| `include/oifs.hpp` | C++17/20 RAII wrapper (header-only) |
| `oifs.pc` (pkg-config) | Optional: `pkg-config --cflags --libs oifs` |

### 19.2 Symbol Versioning & ABI Stability

- All public symbols are prefixed with `oifs_` and declared `extern "C"`
- Opaque handles (`OIFSHandle*`, `OIFSReadSession*`, `OIFSFileHandle*`, `OIFSAsyncFuture*`, `OIFSPinnedBlock*`, `OIFSWriteBatch*`, `OIFSSharedVolume*`, etc.) guarantee ABI stability
- New functions are added without removing or changing existing signatures
- Version handshake (`OIFS_CHECK_VERSION`) enforces forward-compatibility at runtime

### 19.3 Thread Safety

- `OIFSHandle` is **not** thread-safe for concurrent mutations; use external synchronization or `OIFSWriteBatch`
- `OIFSReadSession` and `OIFSFileHandle` use internal thread-agnostic rwlocks; may be closed safely from any thread in any order
- `OIFSAsyncFuture` is thread-safe for `poll`/`wait`/`free` from any thread
- Error state (`oifs_last_error`) is thread-local
- `SharedVolume` / `SharedFileReader` / `SharedFileWriter` are designed for cross-process concurrency with `fcntl` locks

### 19.4 Fork Safety

- Call `oifs_session_clear_registry()` in the child after `fork()` if the parent held open handles
- Avoid holding `OIFSHandle` across `fork()` without re-initializing; file descriptors and mmaps may be shared unexpectedly
- `SharedVolume` uses `fcntl` locks which are **not** inherited across `fork()` on Linux; re-open in child

### 19.5 Container & Sandbox Deployment

- The library has no external runtime dependencies beyond libc/libm and (on Linux) `libdl`
- `Mmap` storage mode requires `MAP_SHARED` writable mappings; ensure container allows `mmap` with `PROT_WRITE`
- `FileIo` storage mode works with read-only root filesystems
- `io_uring` backend requires kernel 5.1+ and `CAP_SYS_ADMIN` or `CAP_IO_URING` (if unprivileged `io_uring` is disabled)
- For FUSE integration, the process needs `CAP_SYS_ADMIN` or user namespace with `allow_other` in `/etc/fuse.conf`

---

## 20. Minimal Working Examples

### 20.1 C Example (Complete)

```c
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "oifs.h"

static void list_cb(const char* name, uint64_t size, uint64_t mtime, void* user_data) {
    (void)user_data;
    printf("  %s (%llu bytes)\n", name, size);
}

int main(void) {
    // 1. Version handshake
    if (OIFS_CHECK_VERSION() == OIFS_VERSION_COMPAT_ERR) {
        fprintf(stderr, "Incompatible liboifs version\n");
        return 1;
    }

    // 2. Open unencrypted image
    OIFSHandle* fs = oifs_open("demo.img", 10 * 1024 * 1024);
    if (!fs) {
        char err[256];
        oifs_last_error(NULL, err, sizeof(err));
        fprintf(stderr, "Open failed: %s\n", err);
        return 1;
    }

    // 3. Create directory and file
    oifs_mkdir(fs, "docs");
    oifs_create_file(fs, "docs/readme.txt");

    // 4. Write data
    const char* text = "Hello from C FFI!";
    oifs_write_file(fs, "docs/readme.txt", (const uint8_t*)text, strlen(text));

    // 5. Read back
    uint8_t buf[256];
    int64_t n = oifs_read_file(fs, "docs/readme.txt", buf, sizeof(buf));
    buf[n] = '\0';
    printf("Read: %s\n", buf);

    // 6. List directory
    printf("Directory listing:\n");
    oifs_ls(fs, list_cb, NULL);

    // 7. Cleanup
    oifs_close(fs);
    return 0;
}
```

**Compile**:
```bash
gcc -std=c11 -Wall -Wextra -Iinclude demo.c -Ltarget/release -loifs -ldl -o demo
```

### 20.2 C++ Example (Complete)

```cpp
#include <iostream>
#include <vector>
#include <string>
#include <memory>
#include <cassert>
#include "oifs.h"

struct OIFSDeleter {
    void operator()(OIFSHandle* h) const noexcept { if (h) oifs_close(h); }
};
using UniqueOIFS = std::unique_ptr<OIFSHandle, OIFSDeleter>;

int main() {
    // Version handshake
    assert(OIFS_CHECK_VERSION() == OIFS_VERSION_COMPAT_OK);

    // Open via RAII
    UniqueOIFS fs(oifs_open("demo_cpp.img", 20 * 1024 * 1024));
    assert(fs);

    // Write using std::vector
    std::string text = "Hello from C++ RAII!";
    std::vector<uint8_t> data(text.begin(), text.end());
    assert(oifs_write_file(fs.get(), "test.txt", data.data(), data.size()) == 0);

    // Read into vector
    std::vector<uint8_t> buf(128);
    int64_t n = oifs_read_file(fs.get(), "test.txt", buf.data(), buf.size());
    buf.resize(n);
    assert(std::string((char*)buf.data(), buf.size()) == text);

    // Lambda callback for directory listing
    std::vector<std::string> entries;
    auto cb = [](const char* name, uint64_t, uint64_t, void* ud) {
        static_cast<std::vector<std::string>*>(ud)->push_back(name);
    };
    oifs_ls(fs.get(), cb, &entries);

    std::cout << "Entries: ";
    for (auto& e : entries) std::cout << e << ' ';
    std::cout << '\n';

    return 0;  // fs auto-closed by unique_ptr
}
```

**Compile**:
```bash
g++ -std=c++17 -Wall -Wextra -Iinclude demo.cpp -Ltarget/release -loifs -ldl -o demo_cpp
```

### 20.3 C++20 Coroutine Async Example

```cpp
#include <oifs.hpp>
#include <coroutine>
#include <vector>
#include <iostream>

using namespace oifs;

#if __cplusplus >= 202002L && defined(__cpp_impl_coroutine)
// co_await support for AsyncFuture
auto read_async = [&](FileSystem& fs, uint64_t inode, uint64_t off, std::vector<uint8_t>& buf) -> int64_t {
    AsyncFuture fut(oifs_read_at_async(fs.handle(), inode, off, buf.data(), buf.size()));
    co_await fut;  // suspends if not ready (inline fast-path resumes immediately)
    co_return fut.wait();
};

int main() {
    FileSystem fs = FileSystem::open("async.img", OpenOptions{.size = 16_MiB});
    uint64_t inode = fs.create_file_with_data("data.bin", std::vector<uint8_t>(4096, 0xAA));

    std::vector<uint8_t> buf(4096);
    int64_t n = read_async(fs, inode, 0, buf).value();  // blocks until ready
    std::cout << "Read " << n << " bytes asynchronously\n";
}
#endif
```

---

## Summary of Key Entry Points

| Category | Functions |
|----------|-----------|
| **Version** | `oifs_check_version`, `oifs_version_string`, `oifs_loaded_path`, `oifs_version_major/minor/patch` |
| **Lifecycle** | `oifs_open`, `oifs_open_with_password`, `oifs_open_with_options`, `oifs_open_with_cipher`, `oifs_open_read_only`, `oifs_get_or_open`, `oifs_get_or_open_with_password`, `oifs_close`, `oifs_flush`, `oifs_set_durability_mode`, `oifs_set_file_io_cache_bytes`, `oifs_session_unregister`, `oifs_session_clear_registry` |
| **Directory** | `oifs_ls`, `oifs_ls_dir`, `oifs_mkdir` |
| **File Ops** | `oifs_create_file`, `oifs_create_or_open_file`, `oifs_delete_file`, `oifs_rename`, `oifs_read_file`, `oifs_read_at`, `oifs_write_file`, `oifs_write_file_with_policy`, `oifs_write_file_with_filters`, `oifs_truncate_file` |
| **Atomic Create** | `oifs_create_file_with_data`, `oifs_create_file_with_data_filtered` |
| **Inode Ops** | `oifs_resolve_path`, `oifs_read_at_inode`, `oifs_read_at_batch` |
| **Read Session** | `oifs_begin_read`, `oifs_end_read`, `oifs_session_open_file`, `oifs_session_open_inode`, `oifs_file_close`, `oifs_file_size`, `oifs_file_inode_id`, `oifs_file_read_at`, `oifs_file_mmap_slice`, `oifs_file_pin_slice`, `oifs_pinned_block_free` |
| **Async** | `oifs_read_at_async`, `oifs_create_file_with_data_async`, `oifs_write_file_async`, `oifs_flush_async`, `oifs_async_poll`, `oifs_async_wait`, `oifs_async_last_error`, `oifs_async_free`, `oifs_read_at_async_cb`, `oifs_create_file_with_data_async_cb` |
| **I/O Backend** | `oifs_set_io_backend`, `oifs_get_io_backend` |
| **Cross-Image** | `oifs_clone_image`, `oifs_transfer_file_to`, `oifs_splice_range_to` |
| **SIMD Filters** | `oifs_create_file_with_data_filtered`, `oifs_write_file_with_filters` |
| **Metadata** | `oifs_stat`, `oifs_exists`, `oifs_encryption_cipher` |
| **Diagnostics** | `oifs_verify_integrity`, `oifs_analyze_fragmentation`, `oifs_defragment` |
| **Auto-Grow** | `oifs_set_auto_grow`, `oifs_get_auto_grow`, `oifs_grow`, `oifs_resize`, `oifs_vacuum` |
| **Error** | `oifs_last_error` |
| **FUSE** | `oifs_fuse_dispatch_frame` |
| **Write Batch** | `oifs_batch_begin`, `oifs_batch_free`, `oifs_batch_create_file_with_data`, `oifs_batch_mkdir`, `oifs_batch_delete`, `oifs_batch_rename`, `oifs_batch_commit` |
| **Zstd Dict** | `oifs_register_zstd_dict`, `oifs_set_default_zstd_dict`, `oifs_train_zstd_dict_from_dir` |
| **Metrics** | `oifs_get_metrics`, `oifs_reset_metrics`, `oifs_set_metrics_enabled` |
| **Sparse Seek** | `oifs_seek_data`, `oifs_seek_hole` |
| **xattrs** | `oifs_set_xattr`, `oifs_get_xattr`, `oifs_list_xattrs`, `oifs_remove_xattr` |
| **Shared Volume** | `oifs_shared_volume_create`, `oifs_shared_volume_open`, `oifs_shared_volume_close`, `oifs_shared_volume_mkdir`, `oifs_shared_volume_remove`, `oifs_shared_volume_rename`, `oifs_shared_volume_stat`, `oifs_shared_volume_open_read`, `oifs_shared_volume_open_write`, `oifs_shared_volume_create_write` |
| **Shared Pool** | `oifs_shared_pool_new`, `oifs_shared_pool_free`, `oifs_shared_pool_get_or_open`, `oifs_shared_pool_release` |
| **C++ RAII** | `UniqueOIFS`, `ReadSession`, `FileReadHandle`, `AsyncFuture`, `PinnableSlice`, `FileSystem`, `Error` |

All C FFI functions are `extern "C"` with opaque handles. Every operation is panic-safe (caught at the FFI boundary) and converts errors to thread-local `last_error` state. The C++ header `oifs.hpp` provides zero-overhead RAII wrappers, type-safe enums, `std::optional`/`std::span` integration, and C++20 coroutine support.
