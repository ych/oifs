---
type: "Reference"
title: "Async I/O & Read Engines"
description: "Documents the pluggable I/O engine abstraction (Mmap, Pread, IoUring), extent coalescing, async task submission, and the OIFS_IO_BACKEND selection logic. Covers inline fast-path, group-commit write pipeline, OifsAsyncTask, ReadSession, and FileReadHandle."
tags: ["architecture", "io", "async", "io-uring", "group-commit", "read-session", "file-read-handle"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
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

## 2. ExtentList Block Coalescing

Non-contiguous files incur high syscall or SQE overhead if dispatched one 4 KiB block at a time. OIFS solves this through `ExtentList`, which merges contiguous physical disk runs **and** destination buffer offsets on `push` ([src/io_engine.rs#L232-L287](repo://src/io_engine.rs#L232-L287)):

```rust
pub fn push(&mut self, disk_offset: u64, buf_offset: usize, len: usize) {
    if len == 0 { return; }
    if let Some(last) = self.extents.last_mut()
        && last.disk_offset.checked_add(last.len as u64) == Some(disk_offset)
        && last.buf_offset.checked_add(last.len) == Some(buf_offset)
        && let Some(new_len) = last.len.checked_add(len)
    {
        last.len = new_len;
        return;
    }
    self.extents.push(ReadExtent {
        disk_offset,
        buf_offset,
        len,
    });
}
```

A file whose blocks were allocated contiguously therefore collapses into a single `ReadExtent`, i.e. a single `pread` / single SQE regardless of its size in blocks. `ExtentList::push` safely handles `usize` overflow by splitting rather than wrapping.

---

## 3. Read Path Flow

### 3.1 `read_at_prepare`: Block Traversal & Extent Planning

`read_at_prepare` traverses the inode's block tree (direct, single/double/triple indirect) to resolve logical file offsets to physical block IDs. For **raw uncompressed files** it either:

- **Mmap fast-path**: When the effective backend is `Mmap` and an mmap slice is available, contiguous physical blocks are coalesced into a `pending_mmap_run` and copied via `memcpy` immediately.
- **Extent emission**: When `extents` is `Some` (batch path or `Pread`/`IoUring` backend), it appends `ReadExtent` entries to the caller's `ExtentList`. Sparse holes are zero-filled inline.

Compressed, encrypted, seekable-chunked, or filtered files are served from the `DecodedBlobCache` (≤16 MiB entries) or fall back to full-file decompression/decryption without extent planning ([src/disk.rs#L7430-L7520](repo://src/disk.rs#L7430-L7520)).

### 3.2 `read_at_batch`: Single Lock, Single Engine Submission

`DiskManager::read_at_batch` acquires **one** shared read lock, calls `read_at_prepare` for every request to build per-request `ExtentList`s, then hands the combined `ReadTarget` array to `IoEngine::read_backing` ([src/disk.rs#L7325-L7390](repo://src/disk.rs#L7325-L7390)):

```rust
pub fn read_at_batch(
    &self,
    requests: &mut [ReadRequest<'_>],
) -> Vec<Result<usize, DiskManagerError>> {
    let guard = self.inner.read().unwrap();
    let direct = guard.io_engine.effective() == IoBackend::Mmap
        && guard.backing.as_mmap_slice().is_some();

    let mut results = Vec::with_capacity(requests.len());
    let mut plans: Vec<ExtentList> = Vec::with_capacity(requests.len());
    for req in requests.iter_mut() {
        let mut extents = ExtentList::new();
        let sink = if direct { None } else { Some(&mut extents) };
        let res = Self::read_at_prepare(&guard, req.inode_id, req.offset, req.buf, sink);
        if res.is_err() { extents.clear(); }
        results.push(res);
        plans.push(extents);
    }

    let mut targets: Vec<ReadTarget<'_>> = requests
        .iter_mut()
        .zip(plans.iter())
        .filter(|(_, plan)| !plan.is_empty())
        .map(|(req, plan)| ReadTarget { buf: &mut *req.buf, extents: plan.as_slice() })
        .collect();
    if targets.is_empty() { return results; }

    if let Err(e) = guard.io_engine.read_backing(&guard.file, &guard.backing, &mut targets) {
        for (res, plan) in results.iter_mut().zip(plans.iter()) {
            if !plan.is_empty() {
                *res = Err(DiskManagerError::Io(std::io::Error::new(e.kind(), e.to_string())));
            }
        }
    }
    results
}
```

When `IoBackend::IoUring` is active, **every extent of every request** is in flight at once, so cold reads scattered across many files are serviced concurrently by the device instead of one blocking page fault at a time.

### 3.3 IoEngine Backend Implementations

#### Mmap Backend
Simple `memcpy` from the shared mmap slice per `ReadExtent` ([src/io_engine.rs#L925-L930](repo://src/io_engine.rs#L925-L930)).

#### Pread Backend
Iterates extents and calls `storage::file_read_exact_at` (positional `pread`) per extent ([src/io_engine.rs#L932-L938](repo://src/io_engine.rs#L932-L938)).

#### IoUring Backend (RingPool + async pipeline)
Per-`IoEngine` `RingPool` holds up to 16 idle 64-entry rings ([src/io_engine.rs#L1070-L1110](repo://src/io_engine.rs#L1070-L1110)). Each batch:

1. **`checkout()`** a ring (or create new).
2. **Build `RawReadOp`** array splitting extents >1 MiB to fit `u32` SQE length.
3. **Submit SQEs** in a loop, `submit_and_wait(1)` per batch of ≤64 in-flight.
4. **Reap CQEs**: handle short reads by resubmitting the remainder; transient errors (`EINTR`, `EAGAIN`, `EBUSY`) retry the op; hard failures abort the process (buffer safety).
5. **`checkin()`** the ring.

The `read_backing_cached_async` path integrates the user-space `DataPageCache`: targets ≤64 KiB probe the cache per 4 KiB block first; cold aligned blocks are deduplicated within the batch, submitted together, then copied into targets and inserted into the cache only after successful completion ([src/io_engine.rs#L720-L850](repo://src/io_engine.rs#L720-L850)).

---

## 4. ReadSession: Amortized Read Lock

`DiskManager::begin_read()` returns a `ReadSession` that holds the filesystem's shared read lock (`RwLockReadGuard`) once for its entire lifetime ([src/disk.rs#L12172-L12188](repo://src/disk.rs#L12172-L12188)):

```rust
pub struct ReadSession<'a> {
    guard: crate::sync::SendRwLockReadGuard<'a, CachePadded<DiskManagerInner>>,
}
```

Batching lookups, inode stats, directory listings, and positional reads through a `ReadSession` eliminates per-call `RwLock` atomic reader-count contention across concurrent reader threads. Because a `ReadSession` holds a shared read lock, concurrent writers wait until all active `ReadSession`s are dropped. Keep sessions scoped to bounded read batches.

`ReadSession` methods (`lookup`, `read_inode`, `list_dir`, `read_data`, `read_at`) operate without re-acquiring the outer lock.

---

## 5. FileReadHandle: Pinned Inode Fast Path

`ReadSession::open_file(inode_id)` validates that the inode is a regular file, not a forged unencrypted file on an encrypted filesystem, and computes an `is_raw_fast` flag ([src/disk.rs#L12279-L12305](repo://src/disk.rs#L12279-L12305)):

```rust
pub fn open_file(&self, inode_id: u64) -> Result<FileReadHandle<'_, 'a>, DiskManagerError> {
    let inode = DiskManager::read_inode_internal(&self.guard, inode_id)?;
    if inode.mode != crate::inode::FileType::File { ... }
    let is_raw_fast = inode.compressed_size == 0
        && !inode.encrypted
        && !self.guard.superblock.encrypted
        && (inode.flags & INODE_FLAG_SEEKABLE_64K) == 0
        && !inode.filter_delta && !inode.filter_shuffle && !inode.filter_bitshuffle
        && (self.guard.io_engine.effective() == IoBackend::Mmap
            || self.guard.backing.as_mmap_slice().is_none());
    Ok(FileReadHandle { session: self, inode_id, inode, is_raw_fast })
}
```

`FileReadHandle` pins a validated regular file inode, so repeated `read_at` calls skip both outer `RwLock` acquisition and `BoundedInodeCache` lookups.

### Single-Block Fast Path (`read_at_inner`)

For `is_raw_fast` files where the read stays within a single 4 KiB block, `read_at_inner` resolves the physical block once and copies directly from either the mmap slice or the `DataPageCache` via `backing.read_data_cached`—no extent planning, no engine dispatch ([src/disk.rs#L12520-L12570](repo://src/disk.rs#L12520-L12570)).

### Zero-Copy `mmap_slice`

`FileReadHandle::mmap_slice` returns a direct `&'s [u8]` into the mmap when ([src/disk.rs#L12440-L12495](repo://src/disk.rs#L12440-L12495)):
1. Filesystem uses `StorageMode::Mmap` (`backing.as_mmap_slice().is_some()`).
2. File is raw (uncompressed, unencrypted, non-seekable, no filters).
3. Requested range is physically contiguous with no sparse holes (validated by walking the block tree and checking `phys_blk + delta` matches).

Returns `Ok(Some(slice))` on success, `Ok(None)` when the caller should fall back to `read_at`.

### Zero-Copy `pinned_slice`

`FileReadHandle::pinned_slice` returns a `PinnedReadSlice` enum ([src/disk.rs#L12400-L12420](repo://src/disk.rs#L12400-L12420)):
- **`Mmap(&'s [u8])`**: Contiguous raw extents of any size under `StorageMode::Mmap`.
- **`CachedPage { page: Arc<[u8; 4096]>, offset, len }`**: Single-block (≤4 KiB, non-cross-boundary) raw reads under `StorageMode::FileIo`, backed by an `Arc`-pinned page from `DataPageCache` (isolated by COW if overwritten while pinned).

Returns `Ok(None)` when zero-copy pinning does not apply (multi-block `FileIo`, cross-block boundaries, disabled cache, transformed files, or sparse holes).

---

## 6. OifsAsyncTask: Async Task Handle

`OifsAsyncTask<T>` is the unified handle for all asynchronous OIFS operations. It implements `std::future::Future` for zero-dependency `.await` in any Rust async runtime (`tokio`, `smol`, `futures::executor::block_on`), while also supporting synchronous polling and blocking wait ([src/disk.rs#L13377-L13537](repo://src/disk.rs#L13377-L13537)):

```rust
pub struct OifsAsyncTask<T> {
    inline_ready: Option<T>,              // Inline fast-path result
    state: Option<Arc<AsyncTaskState<T>>>, // Background task state
    wait_on_drop: bool,
}
```

### Inline Fast-Path

Hot cache-hit and `Mmap` reads complete immediately via `OifsAsyncTask::ready(val)` with **zero heap allocation or thread hop** (~50 ns). `read_at_async`, `read_data_async`, `read_at_batch_async`, `create_file_with_data_async`, `write_data_async`, and `flush_async_task` use this when the operation can be satisfied from in-memory caches.

The inline path is attempted under a non-blocking `try_read()` lock:
- For `read_at_async` / `read_data_async`: checks `DecodedBlobCache`, `ChunkReadCache`, `DataPageCache`, and direct `Mmap` ranges ([src/disk.rs#L13999-L14020](repo://src/disk.rs#L13999-L14020)).
- For `create_file_with_data_async` / `write_data_async`: only when target filesystem is `DurabilityMode::Lazy` (no flush needed) and data is small enough to be applied inline.

### Background Pool

When the inline path cannot satisfy the request (cold read, write requiring flush), `OifsAsyncTask::spawn(work)` submits `work` to a persistent async read/compute thread pool (`oifs-async-0..N`, sized to `clamp(cpus, 2, 8)`). The task state uses a `Mutex` + `Condvar` + `AtomicBool` for completion signaling and waker support ([src/disk.rs#L13466-L13490](repo://src/disk.rs#L13466-L13490)).

### Drop Policy

`wait_on_drop=true` (used by FFI async futures via `spawn_with_drop_policy`) blocks the dropping thread until completion, preventing use-after-free of borrowed buffers. Default is `false` for Rust API callers who are expected to `.await` or `.wait()`.

---

## 7. Group-Commit Write Pipeline

Under `DurabilityMode::Strict`, concurrent async writes (`create_file_with_data_async`, `write_data_async`) share a single physical `flush()` barrier per batch via a dedicated **group-commit thread** (`oifs-group-commit`) ([src/disk.rs#L13621-L13720](repo://src/disk.rs#L13621-L13720)):

1. **Submission**: `submit_group_write_op` enqueues `GroupWriteOp { dm, run, complete }` onto a shared `VecDeque` protected by a `Mutex` + `Condvar`.
2. **Batching**: The worker thread drains up to 128 ops, yielding once (`thread::yield_now()`) if only one op is present to allow more to arrive.
3. **Deferred Strict Sync**: A thread-local `DeferStrictSyncGuard` disables per-op `flush()` calls while applying operations in memory.
4. **Execution**: Each op's `run` closure executes under the shared `DeferStrictSyncGuard`, capturing whether its `DiskManager` was in `Strict` mode.
5. **Deduplicated Flush**: After the batch, the worker deduplicates `Strict` `DiskManager` instances by `Arc` pointer and calls `flush_for_group_commit()` **once per unique filesystem**.
6. **Completion**: Results are delivered to each op's `complete` callback, injecting any flush error into successful ops.

```rust
// Flush is called once per unique DiskManager in Strict mode
let flush_err = dm.flush_for_group_commit(); // Calls flush_internal(false)
```

`flush_for_group_commit` skips the pre-flush WAL-only `msync` on `Mmap` (unlike regular `flush`), retiring the WAL snapshot after `backing.flush()` makes payload + WAL + metadata durable together ([src/disk.rs#L9972-L10020](repo://src/disk.rs#L9972-L10020)).

The group-commit thread is spawned lazily on first `submit_group_write_op` call and persists for the process lifetime.

---

## 8. Configuration Summary

| Setting | Mechanism | Default |
| :--- | :--- | :--- |
| I/O Backend | `OIFS_IO_BACKEND=mmap\|pread\|io_uring` (env) | `mmap` |
| I/O Backend (Rust) | `DiskManager::set_io_backend()` / `with_io_backend()` | `mmap` |
| I/O Backend (FFI) | `oifs_set_io_backend(handle, 0\|1\|2)` | `mmap` |
| IoUring Kernel Gate | `OIFS_ALLOW_PRE_5_15=1` (env) | Enforced ≥5.15 / RHEL 9.3+ |
| Max IoUring SQE Size | `MAX_OP_BYTES = 1 MiB` (compile-time) | 1 MiB |
| DataPageCache Threshold | `MAX_CACHED_EXTENT = 64 KiB` | 64 KiB |
| Ring Pool Entries | `RING_ENTRIES = 64` | 64 |
| Idle Ring Cache | `MAX_IDLE_RINGS = 16` | 16 |
| Group-Commit Batch Size | 128 ops max per batch | 128 |
| Group-Commit Thread | `oifs-group-commit` (spawned on first submit) | Lazy |
| Async Pool Workers | `clamp(available_parallelism, 2, 8)` | 2–8 threads |

---

## 9. Related Pages

- [Concurrency & Session Model](../architecture/concurrency_and_session.md) — `RwLock` hierarchy, `ReadSession`/`WriteTransaction` lifetimes, FFI bridging
- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md) — Durability modes, WAL, group commit, `flush()` internals
- [Storage Engines](../architecture/storage_engines.md) — `ImageBacking`, `StorageMode::Mmap` vs `FileIo`, `DataPageCache`
