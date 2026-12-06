---
type: "Reference"
title: "Thread Sanitizer (TSAN) Testing"
description: "Document ThreadSanitizer-based concurrency testing: data race detection in sharded caches, IPC, session management, and async task pipeline. No tsan Cargo feature exists; run locally with nightly toolchain."
tags: ["testing", "concurrency", "tsan", "data-races", "ipc", "session"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-05T16:39:56.325Z
sources:
  - id: openwiki-source-886fbb2336c3635ef8adb3c3
    resource: repo://.github/workflows/rust.yml
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-ed8bf05e307c6278442542c2
    resource: repo://src/lib.rs
  - id: openwiki-source-c1e8d5f8bb6497980a6b4166
    resource: repo://src/session.rs
  - id: openwiki-source-120f0cc600d844dc98f88d46
    resource: repo://tests/concurrency_stress_test.rs
  - id: openwiki-source-89dfa6f9ae01afe2c6645cb0
    resource: repo://tests/rwlock_concurrency_test.rs
  - id: openwiki-source-4dd96a71b25353481dd09366
    resource: repo://tests/session_ipc_test.rs
  - id: openwiki-source-5b30823597738f668b07d33c
    resource: repo://tests/shuttle_concurrency_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-05T16:39:56.325Z" }
---

ThreadSanitizer (TSan) is a dynamic data race detector that can be used with OIFS to identify memory safety issues arising from concurrent access. The project includes specialized stress tests designed to expose data races, atomicity violations, and other concurrency-related bugs when executed under TSan's instrumentation. **There is no `tsan` Cargo feature and no CI integration for ThreadSanitizer**; tests are run locally using the nightly toolchain with `-Zsanitizer=thread`.

Unlike Shuttle's DPOR (Dynamic Partial Order Reduction) model checking which systematically explores thread interleavings, TSAN catches actual data races in the compiled binary by instrumenting memory accesses at runtime.

## Running ThreadSanitizer Locally

ThreadSanitizer requires the nightly Rust toolchain and a compatible clang installation with TSAN support. Tests are executed with the `-Zsanitizer=thread` flag. **Do not use `--features tsan`** — no such feature exists in `Cargo.toml`.

```bash
# Requires nightly toolchain and clang with TSAN support
RUSTFLAGS="-Z sanitizer=thread" cargo +nightly test --target x86_64-unknown-linux-gnu -Z build-std --features io_uring
```

Alternatively, for specific test binaries:

```bash
cargo +nightly test -Zsanitizer=thread --test concurrency_stress
cargo +nightly test -Zsanitizer=thread --test rwlock_concurrency_test
cargo +nightly test -Zsanitizer=thread --test session_ipc_test
cargo +nightly test -Zsanitizer=thread --test shuttle_concurrency_test
```

The existing Shuttle model checking and Kani formal verification provide stronger guarantees than dynamic TSAN analysis for the verified code paths, as they systematically explore thread interleavings or prove properties over all inputs.

## Key Test Files for Data Race Detection

### concurrency_stress_test.rs

The primary high-contention stress suite (`tests/concurrency_stress_test.rs`) containing scenarios that maximize thread interleaving:

1. **Multithreaded Read/Write Integrity** (`test_stress_multithread_read_write_integrity`)
   - 6 concurrent threads performing 20 iterations each of 2KB writes
   - Periodic flushing and self-verification during write operations
   - Final structural integrity check via `verify_integrity()`

2. **Concurrent Mutations with Live Fsck** (`test_stress_concurrent_mutations_with_live_fsck`)
   - Background thread continuously running fsck while worker threads create/delete files
   - Validates filesystem structural integrity during active mutations

3. **Indirect Block Expansion Under Contention** (`test_stress_large_file_indirect_block_expansion`)
   - 4 threads expanding files across direct/indirect block boundary (40KB → 80KB)
   - Tests indirect table allocation safety, pointer initialization, and block indexing

4. **Disjoint Range Writes** (`test_stress_concurrent_disjoint_slices_same_file`)
   - Multiple threads writing non-overlapping ranges to the same file concurrently
   - Validates no cross-range interference under TSan

### rwlock_concurrency_test.rs

The `rwlock_concurrency_test.rs` suite (`tests/rwlock_concurrency_test.rs`) stresses the `DiskManager`'s internal `RwLock<DiskManagerInner>` and the dedicated `sync_mutex` used for flush coordination:

| Test | Threads | Purpose |
|------|---------|---------|
| `test_concurrent_readers_scaling_and_safety` | 16 readers | Validates reader scaling and read-read concurrency under `RwLock` read guard |
| `test_mixed_readers_and_writers_safety` | 8 readers + 2 writers | Tests read-write and write-write exclusion on shared inodes |
| `test_concurrent_flush_and_readers` | 8 readers + 4 flushers | Intermixes `flush()` and `flush_async()` with concurrent readers to validate `sync_mutex` hierarchy |
| `test_out_of_lock_compression_and_encryption_concurrency` | 8 readers + 2 heavy writers | Exercises Zstd + Delta/Shuffle filters + ChaCha20 encryption pipeline while readers run |
| `test_reader_latency_under_heavy_writes` | 1 reader + 1 writer | Measures p50/p99 read latency during sustained compressed/encrypted writes |
| `test_sharded_inode_cache_sparse_readers_concurrency` | 16 readers × 1000 ops | Validates 32-shard inode cache (Second-Chance Clock) under sparse access patterns |
| `test_cache_miss_eviction_contention_benchmark` | 16 readers × 2000 ops | 3000 files > 2048 cache capacity forces continuous misses and evictions across shards |

These tests deliberately intermix synchronous (`flush()`) and asynchronous (`flush_async()`) flush operations with concurrent readers to validate correct locking hierarchy between the main `RwLock` and the `sync_mutex`.

### session_ipc_test.rs

The `session_ipc_test.rs` suite (`tests/session_ipc_test.rs`) stresses multi-process IPC concurrency and failover synchronization:

- **Multi-process transparent proxy**: Master process with background IPC server + multiple client processes
- **Concurrent client writes**: Simultaneous writes from multiple client processes through IPC
- **Master failover**: Client reconnection and failover when master exits
- **Network mode stress**: TCP transport with active ping probe for cluster deployments

### shuttle_concurrency_test.rs

While not TSAN-specific, `shuttle_concurrency_test.rs` uses Shuttle's randomized scheduler to explore thread interleavings, detecting race conditions, data corruption, and deadlocks in OIFS DiskManager. It complements TSAN by providing systematic interleaving exploration.

## Key Concurrency Surfaces Tested

### 1. IPC Challenge-Response Handshake (`src/ipc.rs:1529-1734`)

The authentication handshake in `IpcServer::run_worker` uses per-connection state (client_nonce, server_nonce, challenge) protected by thread-local variables within the worker thread. The master key and salt are captured at connection start. TSAN validates:
- No data races on connection-local authentication state
- Correct memory ordering for authenticated flag transitions
- Atomic operations on `active_peers_worker` and `peer_counter`

### 2. 32-Shard Cache Operations (`src/disk/caches.rs`)

- **ShardedDirCache**: 32 independent `RwLock<FxHashMap<u64, DirIndex>>` shards using Fibonacci hashing
- **BoundedInodeCache**: 32 shards with Second-Chance (Clock) eviction, each protected by `RwLock`
- **ChunkReadCache** / **DecodedBlobCache**: 16-shard lock-free empty-bypass caches with atomic `entry_count` fast path (using `RwLock` without poison recovery)

TSAN validates that concurrent access to different shards produces no false sharing or data races.

### 3. Async Task Group-Commit Pipeline (`src/disk.rs`)

- `pending_async_ranges`: `Mutex<PendingAsyncRanges>` for tracking async write ranges
- `sync_mutex`: `Arc<Mutex<()>>` for flush serialization hierarchy
- Group-commit workers process batched writes with proper lock ordering

TSAN validates the locking hierarchy between `sync_mutex` and the main `RwLock<DiskManagerInner>`.

### 4. Session Registry (`src/session.rs:77-390`)

- `SESSION_REGISTRY`: `OnceLock<Mutex<HashMap<PathBuf, OifsSession>>>` for process-wide session deduplication
- `FallbackMasterSlot`: `Arc<Mutex<Option<(Arc<DiskManager>, Option<Arc<IpcServer>>)>>>` for master failover
- `client`: `Arc<RwLock<Arc<IpcClient>>>` for atomic client replacement during reconnection
- `has_fallback`: `AtomicBool` for lock-free fast-path flag

TSAN validates the registry's mutex protection and the lock-free flag transitions.

### 5. Auto-Defragmentation Coordinator (`src/auto_defrag.rs`)

- Background worker holds only a `Weak<InnerLock>` reference to `DiskManagerInner`
- Every defrag pass takes the inner **write lock** (`write_unpoisoned`), serializing against all metadata mutations
- Configuration read via `lock_unpoisoned` at the start of each cycle
- Worker exits when the last `DiskManager` clone is dropped (Weak upgrade fails)

TSAN validates the lock acquisition order and the `Weak` reference lifecycle.

## Poison Recovery Helpers

The `lock_unpoisoned` / `read_unpoisoned` / `write_unpoisoned` helpers in `src/lib.rs:94-138` recover from mutex/RwLock poisoning for selected subsystems where a panic cannot leave data inconsistent:

- **ShardedDirCache**: Uses `read_unpoisoned`/`write_unpoisoned` — a panic mid-directory-index operation cannot corrupt on-disk state
- **Session registry** (`SESSION_REGISTRY`): Uses `lock_unpoisoned` — a panic during registry lookup cannot leave the HashMap inconsistent
- **Auto-defrag state** (config, stats, shutdown mutex): Uses `lock_unpoisoned` — in-memory coordination state
- **IPC client pool** (`IpcClient::pool`): Uses `lock_unpoisoned` — in-memory connection pool

The following do **NOT** use poison recovery (they propagate poison):
- **DiskManagerInner** (main `RwLock<CachePadded<DiskManagerInner>>`): A panic while holding the main lock may leave on-disk metadata inconsistent
- **ChunkReadCache** / **DecodedBlobCache**: Use plain `.read().unwrap()`/`.write().unwrap()` — these caches are in-memory and reconstructible
- **BoundedInodeCache**: Uses plain `.read().unwrap()`/`.write().unwrap()` — in-memory and reconstructible
- **sync_mutex** (`DiskManager::sync_mutex`): Uses plain `.lock().unwrap()` — pure coordination mutex guarding in-memory pending ranges

## CI Status

The GitHub Actions workflow (`.github/workflows/rust.yml`) does **not** run TSAN tests. TSAN execution is local-only due to:
- Nightly toolchain requirement
- Clang/TSAN runtime dependency
- Longer execution times under instrumentation

## Known Suppressions

No formal TSAN suppression file exists. The codebase avoids known false-positive patterns by:
- Using `CachePadded` (128-byte alignment) to prevent false sharing across CPU cores
- Using `Ordering::Relaxed` atomics for reference-counting flags where precise ordering isn't required
- Sharding locks to minimize contention windows

## Concurrency Stress Scenarios Summary

| Scenario | File | Key Components |
|----------|------|----------------|
| Multi-threaded R/W | `concurrency_stress_test.rs` | DiskManager, RwLock, indirect blocks |
| Live FSCK | `concurrency_stress_test.rs` | verify_integrity, concurrent mutations |
| Disjoint writes | `concurrency_stress_test.rs` | Block allocation, same inode |
| Reader scaling | `rwlock_concurrency_test.rs` | RwLock read guards, sharded caches |
| Mixed R/W | `rwlock_concurrency_test.rs` | RwLock write exclusion, sync_mutex |
| Flush + readers | `rwlock_concurrency_test.rs` | sync_mutex hierarchy, async flush |
| Compression + crypto | `rwlock_concurrency_test.rs` | Zstd, ChaCha20, filters pipeline |
| IPC proxy | `session_ipc_test.rs` | IpcServer, IpcClient, failover |
| Shuttle interleavings | `shuttle_concurrency_test.rs` | DiskManager, systematic scheduling |
| Auto-defrag + writers | `auto_defrag.rs` | Weak ref, write lock, lock_unpoisoned |
