---
type: "Reference"
title: "Async I/O & Read Engines"
description: "Documents the pluggable I/O engine abstraction (Mmap, Pread, IoUring), extent coalescing, async task submission, and the OIFS_IO_BACKEND selection logic. Covers inline fast-path, group-commit write pipeline, OifsAsyncTask, ReadSession, and FileReadHandle."
tags: ["architecture", "io", "async", "io-uring", "group-commit", "read-session", "file-read-handle"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Async I/O & Pluggable Engines

OIFS separates metadata operations from payload data reading. Filesystem metadata (superblocks, bitmaps, inodes, indirect pointer blocks, and directory indices) resides on the shared `MAP_SHARED` memory map for zero-copy, low-overhead access. File payloads can be large, cold, and scattered across physical blocks—reading them through the mmap means every uncached page is a synchronous page fault, one fault at a time.

The pluggable data-block read engine (`src/io_engine.rs`) decouples physical payload I/O from memory-mapped page faults, enabling applications to select between three backends: **Mmap**, **Pread**, and **IoUring**. The async write pipeline adds a dedicated group-commit thread that merges concurrent `DurabilityMode::Strict` operations behind a single `flush()` barrier.

```mermaid
flowchart TD
    subgraph ReadPath ["DiskManager::read_at / read_at_batch"]
        Guard["Acquire Read Lock (inner.read())"]
        Prepare["read_at_prepare: Block Traversal + Extent Coalescing"]
        Extents["ExtentList (Contiguous Disk + Buffer Range Merge)"]
        Select{"IoBackend Selection"}
    end

    subgraph MmapPath ["Mmap (Default)"]
        MmapRead["read_mmap: memcpy from mmap slice"]
    end

    subgraph PreadPath ["Pread"]
        PreadLoop["read_pread: file.read_exact_at per extent"]
    end

    subgraph UringPath ["IoUring (Linux 5.15+ / RHEL 9.3+)"]
        Checkout["RingPool::checkout (64-entry ring)"]
        Populate["Populate SQEs (split >1MiB extents)"]
        Submit["submit_and_wait(1)"]
        Reap["Reap CQEs, handle short reads / transient errors"]
        Checkin["RingPool::checkin (cache up to 16)"]
    end

    Guard --> Prepare --> Extents --> Select
    Select -->|Mmap| MmapRead
    Select -->|Pread| PreadLoop
    Select -->|IoUring| Checkout --> Populate --> Submit --> Reap --> Checkin

    style MmapPath fill:#e8f5e9,stroke:#2e7d32
    style PreadPath fill:#fff3e0,stroke:#ef6c00
    style UringPath fill:#e3f2fd,stroke:#1565c0
```

---

## 1. IoBackend Architecture and Selection

The `IoBackend` enum defines three distinct data-block retrieval strategies ([src/io_engine.rs#L36-L51](repo://src/io_engine.rs#L36-L51)):

| Backend | Value | Mechanism | Platforms |
| :--- | :--- | :--- | :--- |
| `IoBackend::Mmap` (Default) | 0 | `memcpy` directly from the shared memory mapping | All |
| `IoBackend::Pread` | 1 | Positional `pread(2)` syscall per coalesced extent | All Unix |
| `IoBackend::IoUring` | 2 | Batched async submission to a pooled `io_uring` ring | Linux ≥ 5.6, `io_uring` cargo feature |

All backends read through the standard OS page cache without `O_DIRECT`, ensuring that recently written dirty pages (including uncommitted mutations under `DurabilityMode::Lazy`) are immediately visible across all backends ([src/io_engine.rs#L1-L25](repo://src/io_engine.rs#L1-L25)).

Backend selection is configurable via:

- **Environment variable**: `OIFS_IO_BACKEND=mmap|pread|io_uring` (case-insensitive; aliases: `uring`, `iouring`, `io-uring`). Read once at `DiskManager` construction via `IoBackend::from_env()` ([src/io_engine.rs#L34-L35](repo://src/io_engine.rs#L34-L35)).
- **Programmatic Rust API**: `DiskManager::set_io_backend(backend)` or builder-style `DiskManager::with_io_backend(backend)` ([src/disk.rs#L1974-L1985](repo://src/disk.rs#L1974-L1985)).
- **FFI**: `oifs_set_io_backend(handle, backend_u8)` and `oifs_get_io_backend(handle)` ([src/ffi.rs#L740-L775](repo://src/ffi.rs#L740-L775)).

```rust
// Querying and configuring the backend
let dm = DiskManager::open("data.oifs", 10 * 1024 * 1024)?;
let effective = dm.set_io_backend(IoBackend::IoUring);
assert_eq!(dm.io_backend(), effective);        // effective backend after gating
assert_eq!(dm.requested_io_backend(), IoBackend::IoUring); // what was asked for
```

Requesting `IoUring` where it is unavailable never fails; `IoBackend::resolve()` transparently falls back to `Pread`, and the effective backend is reported separately from the requested one ([src/io_engine.rs#L60-L68](repo://src/io_engine.rs#L60-L68)).

### IoUring Kernel Compatibility Gating

`IoUring` is gated behind the `io_uring` cargo feature and a runtime probe ([src/io_engine.rs#L340-L380](repo://src/io_engine.rs#L340-L380)). The engine verifies:

- Linux kernel ≥ 5.15 (or RHEL 9.3+ backport `5.14.0-362+` on `.el9` kernels) unless `OIFS_ALLOW_PRE_5_15` is set.
- Kernel permits ring creation and supports `IORING_OP_READ` (via `register_probe`).

If the probe fails or the kernel is too old, `IoEngine::new()` silently falls back to `Pread` and records the effective backend as `Pread`.

---

## 2. Extent Coalescing and Batched Read Execution

### 2.1 `ExtentList` Contiguous Range Merging

Every positional read request is decomposed into a sequence of `ReadExtent` structs (disk offset + buffer offset + length). `ExtentList::push` merges adjacent transfers when both the disk range and the destination buffer range continue exactly where the previous extent ended ([src/io_engine.rs#L237-L292](repo://src/io_engine.rs#L237-L292)). A file whose data blocks were allocated contiguously therefore collapses into a single extent—yielding one `pread` syscall or one `io_uring` SQE regardless of the file's size in blocks.

The coalescing logic is overflow-safe: if `len` would wrap `usize::MAX`, the run splits instead of wrapping ([src/io_engine.rs#L1321-L1347](repo://src/io_engine.rs#L1321-L1347)).

### 2.2 Batch Read Pipeline: `DiskManager::read_at_batch`

`DiskManager::read_at_batch` accepts an array of `ReadRequest` (each with `inode_id`, `offset`, and destination `buf`), acquires the shared read lock **once**, prepares extents for every request via `read_at_prepare`, and feeds the resulting `ReadTarget` slices to `IoEngine::read_backing` ([src/disk.rs#L7685-L7738](repo://src/disk.rs#L7685-L7738)). This amortizes the `RwLock` acquisition and block-walk overhead across the entire batch, while the `IoUring` backend submits all extents concurrently on a single ring.

---

## 3. IoUring Backend: Ring Pooling and Completion Guarantees

When `IoBackend::IoUring` is effective, each `IoEngine` owns a `RingPool` that caches up to 16 idle `io_uring` instances (64 SQE entries each) ([src/io_engine.rs#L789-L829](repo://src/io_engine.rs#L789-L829)). A read invocation checks out a ring, populates SQEs for every extent (splitting any extent > 1 MiB to keep `len` within `u32`), calls `submit_and_wait(1)`, and reaps CQEs until the in-flight count drops to zero.

**Critical invariant**: The read loop **never returns while any SQE is in flight** ([src/io_engine.rs#L880-L929](repo://src/io_engine.rs#L880-L929)). If `io_uring_enter` fails hard with operations outstanding, the process aborts to avoid use-after-free of caller buffers that the kernel might still be writing into. Transient errors (`EINTR`, `EAGAIN`, `EBUSY`) re-queue the affected operation; short reads are resubmitted for the remainder.

---

## 4. ReadSession and FileReadHandle: Lock-Free Repeated Reads

### 4.1 `ReadSession` — Shared Read Lock Held Once

`DiskManager::begin_read()` returns a `ReadSession<'a>` that holds the filesystem's shared `RwLock` read guard for the session's lifetime ([src/disk.rs#L12874-L12890](repo://src/disk.rs#L12874-L12890)). All `ReadSession` methods (`lookup`, `read_inode`, `list_dir`, `read_data`, `read_at`) operate on this pre-acquired guard, eliminating per-call `RwLock` contention across concurrent reader threads ([src/disk.rs#L12891-L12972](repo://src/disk.rs#L12891-L12972)). Writers block until all active sessions are dropped; sessions should therefore be scoped to bounded read batches.

### 4.2 `FileReadHandle` — Pinned Inode with Zero-Copy Fast Paths

`ReadSession::open_file(inode_id)` validates the inode is a regular file (not a forged unencrypted file on an encrypted filesystem) and returns a `FileReadHandle<'s, 'a>` ([src/disk.rs#L12981-L13007](repo://src/disk.rs#L12981-L13007)). The handle stores the `Inode` by value, so repeated `read_at` calls skip both:

1. Outer `RwLock` acquisition (the session already holds it).
2. `BoundedInodeCache` lookups (the inode is pinned in the handle).

The handle also computes `is_raw_fast`: true when the file is uncompressed, unencrypted, non-seekable (no `INODE_FLAG_SEEKABLE_64K`), has no active filters, and the effective I/O backend is **Mmap** **or** the filesystem uses `StorageMode::FileIo` (no mmap slice available) ([src/disk.rs#L13050-L13082](repo://src/disk.rs#L13050-L13082)). When `is_raw_fast` is true, `FileReadHandle::read_at_inner` takes a single-block fast path: it resolves the physical block ID, checks `guard.is_data_block()`, and either copies from the mmap slice or calls `guard.backing.read_data_cached()` (which hits the user-space `DataPageCache` under `FileIo`) without taking any additional locks or traversing indirect blocks ([src/disk.rs#L13400-L13470](repo://src/disk.rs#L13400-L13470)).

#### Zero-Copy Slice Accessors

- `mmap_slice(offset, len)`: Returns `Option<&'s [u8]>` directly into the mmap when on `StorageMode::Mmap`, the file is raw, and the range maps to **physically contiguous** data blocks with no holes ([src/disk.rs#L13142-L13197](repo://src/disk.rs#L13142-L13197)).
- `pinned_slice(offset, len)`: Returns `Option<PinnedReadSlice<'s>>`, which is either an `Mmap` slice (arbitrary contiguous extents on `Mmap`) or a `CachedPage` variant holding an `Arc<[u8; 4096]>` pinned from `DataPageCache` for single-block (`≤ 4 KiB`, non-cross-boundary) raw reads on `FileIo` ([src/disk.rs#L13199-L13272](repo://src/disk.rs#L13199-L13272)). The `CachedPage` is COW-isolated if the underlying block is later overwritten while pinned.

---

## 5. Async Task Infrastructure: `OifsAsyncTask`

`OifsAsyncTask<T>` is a heap-free handle to an asynchronous operation ([src/disk.rs#L13379-L13571](repo://src/disk.rs#L13379-L13571)):

- **Inline Fast-Path**: `OifsAsyncTask::ready(val)` constructs an immediately completed task with zero allocation and no thread hop. Hot cache-hit reads (`Mmap`, `DataPageCache`, `ChunkReadCache`, `DecodedBlobCache`) complete this way in ~50 ns.
- **Background Pool**: `OifsAsyncTask::spawn(work)` submits `work` to a fixed-size thread pool (2–8 workers, scaled to CPU count) via `submit_async_job` ([src/disk.rs#L13583-L13622](repo://src/disk.rs#L13583-L13622)).
- **Dual Interface**: Implements `std::future::Future` for `.await` in any runtime; also exposes `is_ready()`, `try_take()`, `wait_for_completion()`, and `wait()` for synchronous polling/blocking.
- **Drop Policy**: `spawn_with_drop_policy(work, wait_on_drop=true)` makes `drop(task)` block until completion—used by FFI to prevent use-after-free when C callers pass borrowed output buffers.

The async state machine uses an `AsyncTaskState<T>` with an `AtomicBool` done flag, a `Mutex<(Option<T>, Option<Waker>)>` slot, and a `Condvar` for blocking waiters ([src/disk.rs#L13284-L13377](repo://src/disk.rs#L13284-L13377)).

### 5.1 Inline Fast-Path for Async Reads

`DiskManager::try_read_at_inline_into` probes caches under a non-blocking `try_read()` lock ([src/disk.rs#L13773-L13972](repo://src/disk.rs#L13773-L13972)). It checks, in order:

1. **Seekable 64K chunk cache** for `INODE_FLAG_SEEKABLE_64K` files.
2. **DecodedBlobCache** for compressed/encrypted/filtered files (full decoded blob ≤ 16 MiB).
3. **Raw block cache-only path**: `try_resolve_raw_block_id_cached_only` walks indirect pointers using only in-memory block-pointer cache (no disk I/O), then `try_read_data_cached_only` copies from `DataPageCache` or mmap.

If any probe succeeds, the read completes synchronously and `OifsAsyncTask::ready` is returned. Otherwise the path falls back to the background pool.

---

## 6. Group-Commit Write Pipeline

### 6.1 `submit_group_write_op` and Dedicated Worker Thread

All mutating operations that require strict durability (`DurabilityMode::Strict`) are routed through `submit_group_write_op` ([src/disk.rs#L13624-L13772](repo://src/disk.rs#L13624-L13772)). A **single dedicated thread** named `oifs-group-commit` runs an event loop:

1. **Batch accumulation**: Waits for operations on a mutex-protected queue (capacity 128). If only one operation is queued, it yields once to allow more arrivals, then drains up to 128 ops into a local `batch` vector.
2. **Deferred sync**: Enters `DeferStrictSyncGuard` (thread-local flag) so any `flush()` calls inside the batched operations become no-ops.
3. **Execute operations**: Runs each operation's closure under the deferred-sync guard, recording whether the originating `DiskManager` was in `Strict` mode.
4. **Deduplicate flush**: After the batch completes, iterates results and flushes **each distinct `DiskManager` (by `Arc` pointer) once**, even if individual operations errored (to durably persist rollbacks/partial metadata).
5. **Complete**: Drops all `DiskManager` clones, then invokes each operation's completion callback with the (possibly flush-adjusted) result.

This design merges hundreds of concurrent strict writes into a handful of `fsync`/`fdatasync` syscalls.

### 6.2 `DeferStrictSyncGuard` — Thread-Local Barrier Deferral

`DeferStrictSyncGuard` sets a thread-local `bool` on construction and restores the previous value on drop ([src/disk.rs#L13222-L13255](repo://src/disk.rs#L13222-L13255)). While the flag is true, `DiskManager::flush_for_group_commit` (called by the group-commit worker) is a no-op; individual operations' internal flush attempts are silently skipped. The guard is held for the entire batch execution window, ensuring exactly one barrier per `DiskManager` after all mutations are applied in memory.

---

## 7. FFI Async Surface

The C API exposes two complementary async patterns ([src/ffi.rs#L1565-L1995](repo://src/ffi.rs#L1565-L1995)):

### 7.1 Future/Polling API (`OIFSAsyncFuture`)

| Function | Purpose |
| :--- | :--- |
| `oifs_read_at_async(handle, inode_id, offset, buf, buf_size)` | Async positional read; inline fast-path on cache hits. |
| `oifs_create_file_with_data_async(handle, path, buf, buf_size, ...)` | Async create+write via group-commit pipeline. |
| `oifs_write_file_async(handle, path, offset, buf, buf_size, ...)` | Async write-at-offset via group-commit pipeline. |
| `oifs_flush_async(handle)` | Async flush on background pool. |
| `oifs_async_poll(fut)` | Non-blocking poll: `1`=ready, `0`=pending, `-1`=invalid. |
| `oifs_async_wait(fut)` | Block until completion; returns result or `-1`. |
| `oifs_async_last_error(fut, buf, buf_size)` | Copy error string from failed future. |
| `oifs_async_free(fut)` | Release future; blocks if background write still in progress (`wait_on_drop`). |

`OIFSAsyncFuture` wraps an `OifsAsyncTask<Result<i64, String>>` with an atomic `ready` flag, a mutex-protected state machine (`Pending` → `Waiting` → `Done`), and a `Condvar` for `oifs_async_wait`. The `wait_on_drop` barrier prevents use-after-free when a C caller passes a stack buffer to `oifs_read_at_async` and immediately calls `oifs_async_free`.

### 7.2 Callback-Based API

| Function | Callback Signature | Note |
| :--- | :--- | :--- |
| `oifs_read_at_async_cb(handle, inode_id, offset, len, cb, user_data)` | `OifsAsyncReadCallback(i64 status, *const u8 data, usize len, *mut c_void user)` | Probes inline fast-path before queuing to background pool. |
| `oifs_create_file_with_data_async_cb(handle, path, buf, buf_size, ..., cb, user_data)` | `OifsAsyncStatusCallback(i64 status, *mut c_void user)` | Submits to group-commit worker thread. |

There is **no** `oifs_write_file_async_cb` variant; write-at-offset async is only available via the future/polling API.

---

## 8. Summary of Key Types and Entry Points

| Type / Function | Location | Role |
| :--- | :--- | :--- |
| `IoBackend` | `io_engine.rs:36` | Enum of three payload read strategies. |
| `IoEngine` | `io_engine.rs:420` | Per-`DiskManager` engine instance (requested + effective backend, ring pool). |
| `ExtentList` | `io_engine.rs:237` | Coalescing vector of `ReadExtent`. |
| `ReadSession` | `disk.rs:12874` | Holds shared read lock; batched metadata + payload reads. |
| `FileReadHandle` | `disk.rs:13084` | Pinned inode; zero-copy `mmap_slice` / `pinned_slice`, single-block fast path. |
| `OifsAsyncTask` | `disk.rs:13379` | Heap-free async handle; `Future` + sync poll/wait; inline fast-path via `ready()`. |
| `submit_async_job` | `disk.rs:13583` | Fixed-size thread pool (2–8 workers) for async reads/computations. |
| `submit_group_write_op` | `disk.rs:13624` | Single group-commit worker; batches ≤128 strict writes, one flush per `DiskManager`. |
| `DeferStrictSyncGuard` | `disk.rs:13222` | Thread-local flag deferring individual `flush()` barriers during group commit. |
| `OIFSAsyncFuture` | `ffi.rs:1575` | FFI future wrapper with drop barrier, poll/wait, error retrieval. |
