---
type: "Reference"
title: "ThreadSanitizer & Concurrency Testing"
description: "Documents ThreadSanitizer-based data race detection in sharded caches, IPC, session management, and async task execution. Shuttle model checking for logic races. CI runs TSan via sanitizers-tsan job; local runs use nightly toolchain with -Zsanitizer=thread. No tsan Cargo feature."
tags: ["testing", "concurrency", "tsan", "data-races", "ipc", "session", "shuttle"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-886fbb2336c3635ef8adb3c3
    resource: repo://.github/workflows/rust.yml
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-749eb095d8ee24b1563f1e8d
    resource: repo://scripts/sanitizer_check.sh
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
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

ThreadSanitizer (TSan) is a dynamic data race detector used with OIFS to identify memory safety issues arising from concurrent access. The project includes specialized stress tests designed to expose data races, atomicity violations, and other concurrency-related bugs when executed under TSan's instrumentation. **There is no `tsan` Cargo feature**; CI runs TSan via the `sanitizers-tsan` GitHub Actions job, and local runs use the nightly toolchain with `-Zsanitizer=thread`.

Unlike Shuttle's DPOR (Dynamic Partial Order Reduction) model checking which systematically explores thread interleavings of pure-Rust logic, TSAN catches actual data races in the compiled binary by instrumenting memory accesses at runtime — including FFI boundaries, I/O syscalls, and OS interactions.

## Running ThreadSanitizer

### CI Integration (sanitizers-tsan job)

The GitHub Actions workflow (`.github/workflows/rust.yml`) includes a dedicated `sanitizers-tsan` job that runs on `ubuntu-latest`:

```yaml
sanitizers-tsan:
  name: Sanitizers (Concurrency TSan)
  runs-on: ubuntu-latest
  steps:
    - uses: actions/checkout@v5
    - name: Install nightly-2026-08-21 with rust-src
      run: |
        rustup toolchain install nightly-2026-08-21 --profile minimal --component rust-src
        rustup override set nightly-2026-08-21
    - name: Run TSan concurrency suites
      run: ./scripts/sanitizer_check.sh tsan
```

This job installs a pinned nightly toolchain with the `rust-src` component (required for `-Zsanitizer=thread`) and executes the `tsan` mode of `scripts/sanitizer_check.sh`.

### Local Execution

ThreadSanitizer requires the nightly Rust toolchain with the `rust-src` component and a compatible clang installation with TSAN support. Tests are executed with the `-Zsanitizer=thread` flag. **Do not use `--features tsan`** — no such feature exists in `Cargo.toml`.

```bash
# 1. Install nightly with sanitizer support
rustup toolchain install nightly --component rust-src

# 2. Ensure clang with TSAN is available (Ubuntu/Debian)
sudo apt-get install clang llvm

# 3. Run the full TSAN suite via the verification script
./scripts/sanitizer_check.sh tsan
```

Alternatively, run individual test binaries:

```bash
# Requires nightly toolchain with rust-src and clang TSAN support
RUSTFLAGS="-Z sanitizer=thread" cargo +nightly test -Zbuild-std --target x86_64-unknown-linux-gnu \
  --test rwlock_concurrency_test \
  --test concurrent_same_file_test \
  --test fuse_test \
  --test zstd_context_pool_test \
  --test session_and_cache_test \
  --test cache_coherence_and_simd_filter_test \
  --test shared_pool_test \
  --test seekable_chunked_concurrency_test \
  --test shared_volume_test
```

The `TSAN_SKIP_MULTIPROCESS=1` environment variable can be set to skip multiprocess tests in `shared_volume_test`:

```bash
TSAN_SKIP_MULTIPROCESS=1 ./scripts/sanitizer_check.sh tsan
```

## TSAN Test Suites (from sanitizer_check.sh)

The `scripts/sanitizer_check.sh` `tsan` mode runs the following test binaries, selected to maximize coverage of concurrent lock-free caches, FUSE operations, worker pools, session management, and shared-volume IPC:

| Test Binary | Focus Area |
|-------------|------------|
| `rwlock_concurrency_test` | `DiskManager`'s `RwLock<DiskManagerInner>` and `sync_mutex` hierarchy under mixed read/write/flush workloads |
| `concurrent_same_file_test` | Concurrent reads/writes to the same file across multiple threads |
| `fuse_test` | FUSE filesystem operations under concurrent access |
| `zstd_context_pool_test` | Thread-safe Zstd compression context pool |
| `session_and_cache_test` | Session management and cache coherence |
| `cache_coherence_and_simd_filter_test` | SIMD filter pipeline and cache coherence |
| `shared_pool_test` | Shared connection/worker pool concurrency |
| `seekable_chunked_concurrency_test` | Seekable 64K chunked file concurrent access |
| `shared_volume_test` | Multi-process shared volume IPC (with `TSAN_SKIP_MULTIPROCESS=1` to skip multiprocess tests) |

These differ from the Shuttle model checking suite (`shuttle_concurrency_test.rs`) and the general stress tests (`concurrency_stress_test.rs`, `session_ipc_test.rs`), which are run in the standard CI `build` job without sanitizer instrumentation.

## Key Test Files for Data Race Detection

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

The `session_ipc_test.rs` suite (`tests/session_ipc_test.rs`) stresses multi-process IPC concurrency and transparent failover with tests for:
- Concurrent client writes (`test_multi_process_transparent_proxy_and_concurrency`)
- Event notification delivery under load (`test_event_notification_on_master`)
- Stale socket recovery (`test_stale_socket_recovery`)
- Encrypted authentication handshake races (`test_encrypted_auth_handshake_race`)
- Network mode proxy behavior (`test_network_mode_proxy_through_master`)
- Stale rendezvous recovery (`test_stale_rendezvous_recovery`)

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

## Shuttle Model Checking (shuttle_concurrency_test.rs)

Shuttle provides **controlled concurrency testing** via DPOR (Dynamic Partial Order Reduction), systematically exploring thread interleavings of pure-Rust logic. This is complementary to TSAN: Shuttle explores logic races in deterministic scheduler space; TSAN detects memory races in actual native execution.

The suite (`tests/shuttle_concurrency_test.rs`) contains 8 scenarios, each run under `shuttle::Runner` with `RandomScheduler` and a 1 MiB stack (to accommodate DiskManager + Zstd frames exceeding Shuttle's 60 KiB default):

1. **Concurrent file creation** (`test_shuttle_concurrent_file_creation`) — 3 threads create files in same directory; verifies directory block allocation, inode allocation, and lookup consistency
2. **Concurrent reader/writer on same file** (`test_shuttle_concurrent_reader_writer`) — Writer performs two sequential writes; reader must observe only valid intermediate states (0, 512, or 1024 bytes), never torn data
3. **Concurrent create/delete race** (`test_shuttle_concurrent_create_delete`) — Create and delete of same filename race; verifies post-race filesystem health
4. **Overlapping offset writes** (`test_shuttle_overlapping_offset_writes`) — 3 threads write overlapping regions (0–1024, 512–1536, 1024–2048); checks non-overlapping portions are pure, overlapping portions are one writer's value, no uninitialized/torn bytes
5. **Concurrent compression & decompression** (`test_shuttle_concurrent_compression_and_decompression_race`) — Writer compresses 16KB payload; concurrent reader must see either 0 bytes or full valid decompressed output, never corrupted zstd frames
6. **Nested directory creation & traversal** (`test_shuttle_nested_directory_and_path_resolution_race`) — 2 threads create nested dirs + files, 3rd thread resolves paths concurrently; final state must resolve correctly
7. **Concurrent same-filename creation** (`test_shuttle_concurrent_same_filename_creation`) — 3 threads race to create identical filename; exactly one succeeds (others get `AlreadyExists`); double-checked locking prevents duplicate directory entries; fsck clean
8. **Sharded dir cache + indirect read_at** (`test_shuttle_sharded_dir_cache_multi_dir_and_read_at`) — Multiple directories with >8 entries (triggers out-of-lock `build_dir_index` promotion), concurrent negative/positive lookups, delete across parent/target shards, and indirect-tier `read_at` with holes; validates no deadlocks or stale data

## Concurrency Hotspots Instrumented for TSAN

### Sharded Payload Caches (src/disk/caches.rs)

Two lock-free, 16-shard caches with atomic `entry_count` fast bypass:

- **ChunkReadCache** — Seekable 64K file sub-chunk decompression cache. Key: `(inode_id, chunk_idx, raw_entry, valid_len)`. Shard index via Fibonacci hashing `(inode_id * 0x9E3779B97F4A7C15 + chunk_idx * 0x517CC1B727220A95) >> 60`. Per-shard `RwLock<VecDeque<...>>` with `CachePadded` to avoid false sharing. `entry_count` (`AtomicUsize`) allows zero-lock fast path when empty.
- **DecodedBlobCache** — Positional `read_at` on non-seekable compressed/encrypted files. Key: `(inode_id, size, compressed_size, first_block, nonce)`. 2 entries/shard max, 16 MiB/entry, 32 MiB global cap. Global cap enforced without ever holding two shard locks simultaneously.

Both use `lock_unpoisoned` / `read_unpoisoned` / `write_unpoisoned` helpers to recover from mutex/RwLock poisoning.

### Sharded Directory Index (src/disk/caches.rs)

- **ShardedDirCache** — 32 shards, Fibonacci hash `0x517CC1B727220A95` on `dir_inode_id`. Each shard: `RwLock<FxHashMap<u64, DirIndex>>` with `CachePadded`. Cold indexing (on first lookup >8 entries) builds index **outside** the shard lock, then installs atomically. `invalidate_inode` and `clear` use `write_unpoisoned` for poison recovery.

### Bounded Inode Cache (src/disk/caches.rs)

- **BoundedInodeCache** — Lock-free `SeqLock` front-end over 32-shard Second-Chance Clock eviction. Readers optimistic via sequence counter; writers exclusive. **Not** poison-recovery protected (uses plain `.lock().unwrap()`).

### IPC Client Failover & Connection Pool (src/ipc.rs, src/session.rs)

- **`has_fallback: AtomicBool`** (Acquire/Release) — Lock-free steady-state check in `OifsSession::Remote::send_request`. Only acquires `dm_fallback` mutex if fallback was previously activated.
- **`dm_fallback: Mutex<Option<(DiskManager, IpcServer)>>`** — Pins promoted local `DiskManager` + `IpcServer` on master handover so other secondary clients can connect to the new master.
- **`CheckedOutStream` RAII guard** (`src/ipc.rs:2180-2210`) — Protocol-synchronization invariant: while an RPC is in flight, the stream lives exclusively inside this guard (outside `ClientPoolState::idle`). If `write_framed`, `read_framed`, or an unwinding panic aborts mid-exchange, `return_to_pool` is never called and `Drop` closes the desynchronized socket and decrements `total_streams`. Only a clean request+response frame pair returns the socket to `idle`.
- **`PendingStreamSlot` RAII guard** — Ensures stream slot accounting stays consistent if handshake fails before `CheckedOutStream` takes ownership.

### Auto-Defragmentation Daemon (src/auto_defrag.rs, src/disk/maintenance.rs)

- Takes `DiskManagerInner` write lock for every pass, serializing against all metadata mutations.
- Uses `Weak<InnerLock>` (not `Weak<DiskManager>`) so it cannot keep the manager alive.
- Reads config under `lock_unpoisoned` at the start of each cycle.

### Sync Mutex Hierarchy (src/disk.rs)

- Main state protected by `RwLock<DiskManagerInner>`.
- Dedicated `sync_mutex: Mutex<()>` for `flush()` / `flush_async()` coordination.
- Lock ordering: **always acquire `sync_mutex` before `RwLock` write guard** (or only `sync_mutex` for pure metadata sync). Readers take only `RwLock` read guard.

### Poison Recovery Helpers (src/lib.rs)

The `lock_unpoisoned` / `read_unpoisoned` / `write_unpoisoned` helpers in `src/lib.rs` recover from mutex/RwLock poisoning for:
- **ShardedDirCache** (all operations)
- **ChunkReadCache** and **DecodedBlobCache** (all operations)
- **Auto-defrag coordinator** (config, stats, shutdown state)
- **IPC client pool** (session registry, connection state)
- **Session registry** (event receiver)

**NOT** used for:
- **DiskManagerInner** (main `RwLock`) — uses plain `.write().unwrap()` / `.read().unwrap()` and propagates poison
- **BoundedInodeCache** — uses plain `.lock().unwrap()` and propagates poison

## CI Configuration

The GitHub Actions workflow (`.github/workflows/rust.yml`) runs:
- `build` job: `cargo build --features mcp --verbose`, `cargo test --features mcp --verbose`, verified sub-crate tests, rustdoc, doctests, examples
- `verus` job: Verus formal verification
- `tla` job: TLA+ model checking (TLC)
- `kani-fast` job: Kani fast contract subset
- `sanitizers-asan` job: Rust FFI ASan + LSan, native C/C++ FFI ASan + LSan + UBSan
- **`sanitizers-tsan` job: ThreadSanitizer concurrency suites (see above)**
- `security-audit` job: `cargo-audit`

The `Cargo.toml` defines features `default = ["cli", "io_uring"]`, `cli`, `mcp`, `io_uring`, `blosc2` — no `tsan` feature.

## TSAN Suppressions

No project-specific TSAN suppression file exists. False positives (if any) should be addressed by:
1. Fixing the underlying data race
2. Using stronger atomic orderings or lock hierarchy
3. Adding `#[cfg(not(sanitizer = "thread"))]` guards only for known-benign platform-specific races (e.g., glibc allocator internals)

## Verification Layer Summary

| Layer | Scope | Guarantees |
|-------|-------|------------|
| **Kani** | Annotated pure-Rust functions (bitmap, SST, journal, extents, lock) | Exhaustive proof over all inputs; function contracts, loop invariants |
| **Shuttle** | Pure-Rust `DiskManager` logic | Systematic DPOR interleaving exploration; logic races, deadlocks |
| **TSAN** | Full binary (Rust + FFI + I/O + OS) | Dynamic data race detection in actual native execution |
| **Stress Tests** | Native threads, high contention | Probabilistic race exposure; integration-level correctness |

Shuttle and Kani provide stronger guarantees for their respective verified code paths, as they systematically explore thread interleavings or prove properties over all inputs. TSAN complements them by catching races in the full compiled binary including FFI boundaries and OS interactions that neither Shuttle nor Kani can execute.
