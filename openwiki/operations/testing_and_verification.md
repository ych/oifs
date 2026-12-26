---
type: "Reference"
title: "Testing & Verification"
description: "Multi-tier verification strategy: empirical unit/integration tests (70+ test suites), Bolero property/fuzz testing (16 harnesses), Shuttle DPOR concurrency testing (8 scenarios), Kani formal verification (192 proof harnesses including 8 function contracts and 5 stub-verified proofs), Verus deductive verification (218 items across 5 no_std crates), TLA+ model checking (3 specifications), ThreadSanitizer data-race detection, and release_check.sh gate script."
tags: ["testing", "verification", "kani", "shuttle", "bolero", "tsan", "release-gate", "formal-verification", "tla+", "verus"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-886fbb2336c3635ef8adb3c3
    resource: repo://.github/workflows/rust.yml
  - id: openwiki-source-478599bafaa2666d34684cda
    resource: repo://docs/formal_verification/README.md
  - id: openwiki-source-5fbfefedc1fd0b1f24256a68
    resource: repo://scripts/kani_fast_check.sh
  - id: openwiki-source-111508bcc7826871de86b6c4
    resource: repo://scripts/release_check.sh
  - id: openwiki-source-749eb095d8ee24b1563f1e8d
    resource: repo://scripts/sanitizer_check.sh
  - id: openwiki-source-69dc9c7ca45b38a30db2f06f
    resource: repo://src/bitmap.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
  - id: openwiki-source-4dd40261c9252cfa88de26ff
    resource: repo://tests/bolero_fuzz_test.rs
  - id: openwiki-source-9aac3242153060207ee25af4
    resource: repo://tests/crash_safety_test.rs
  - id: openwiki-source-8ab3a63a56b627706c5b2737
    resource: repo://tests/integration_test.rs
  - id: openwiki-source-5b30823597738f668b07d33c
    resource: repo://tests/shuttle_concurrency_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Testing & Verification

OIFS employs a multi-tiered verification strategy designed to ensure absolute data durability, thread safety, and algorithmic correctness across the entire input space:

```
┌─────────────────────────────────────────────────────────────────────────┐
│                        Quality Assurance Strategy                        │
└────────────────────────────────────┬────────────────────────────────────┘
                                     │
        ┌────────────────────────────┼────────────────────────────┐
        ▼                            ▼                            ▼
┌──────────────────┐       ┌──────────────────┐       ┌──────────────────┐
│  Empirical Tests │       │  Shuttle Testing │       │   Formal Proofs  │
│  (Unit / Integ)  │       │ (Randomized DPOR)│       │   (Kani/Verus/TLA)│
├──────────────────┤       ├──────────────────┤       ├──────────────────┤
│ Concrete values  │       │ Permutes thread  │       │ Mathematical     │
│ End-to-end I/O   │       │ interleavings    │       │ proofs for ALL   │
│ FFI, CLI, MCP    │       │ Catches races &  │       │ symbolic inputs  │
│ 70+ test suites  │       │ deadlocks        │       │ 192 Kani proofs  │
└──────────────────┘       └──────────────────┘       └──────────────────┘
        ▲                            ▲                            ▲
        │                            │                            │
        └────────────────────────────┼────────────────────────────┘
                                     ▼
                        ┌──────────────────────────┐
                        │  Property / Fuzz Tests   │
                        │        (Bolero)          │
                        ├──────────────────────────┤
                        │ Arbitrary input gen      │
                        │ Roundtrip invariants     │
                        │ 16 harnesses             │
                        └──────────────────────────┘
```

1. **Empirical Test Suites (`tests/`)**: 70+ test files validate end-to-end integration, CLI operations, FFI memory safety, pluggable I/O engines, cross-platform endianness, encryption, defragmentation, fsck, MCP server integration, crash safety, network mode, FUSE, format migration, fault injection, stateful differential fuzzing, and more.
2. **Controlled Concurrency Exploration (Shuttle)**: Uses DPOR (Dynamic Partial Order Reduction) to systematically explore thread interleavings, exposing heisenbugs, race conditions, and deadlocks.
3. **Property-Based Fuzzing (Bolero)**: Generates arbitrary inputs to verify roundtrip invariants, panic-freedom, and semantic equivalence across parsers, codecs, and state machines.
4. **Formal Verification (AWS Kani Rust Verifier, Verus, TLA+)**: Utilizes SAT/SMT solvers (CBMC/CaDiCaL, Z3) and formal specification to mathematically prove safety invariants across all possible symbolic inputs and concurrent protocol transitions.
5. **ThreadSanitizer (TSAN)**: Dynamic data race detection for sharded caches, IPC, session management, and async pipelines (local nightly-only execution).
6. **Benchmarks**: Ad-hoc performance tests for directory scaling, journal overhead, flush latency, and implementation comparisons.
7. **Fault Injection**: Systematic N-th I/O, ENOSPC, and torn-write fault injection with crash trace replay and authoritative reference model validation.

---

## Test Suite Structure

The `tests/` directory organizes test cases across specialized functional domains:

| Test File | Verification Scope | Key Invariants Checked |
| :--- | :--- | :--- |
| `tests/integration_test.rs` | Core File & Dir Operations | Inode creation, direct/indirect writes, truncation, reads |
| `tests/read_at_test.rs` | Zero-Copy Random Slices | Direct mmap slice copies, EOF bounds, encrypted/compressed reads |
| `tests/seekable_chunked_concurrency_test.rs` | Seekable 64K Multithreading | 16-thread sliced reads, parallel partitioned chunk writes, COW extent swaps |
| `tests/concurrent_same_file_test.rs` | POSIX OpenMode Concurrency | 16-thread simultaneous `create_file` (exactly 1 wins, 15 get `EEXIST`) |
| `tests/io_engine_test.rs` | Pluggable I/O Engine (P3.2) | Backend selection (Mmap, Pread, io_uring), batched reads, extent coalescing |
| `tests/rwlock_concurrency_test.rs` | Concurrent Read Scaling | 16 parallel reader threads without lock contention |
| `tests/endianness_and_portability_test.rs` | Endian Invariance | Involution $T(T(x)) = x$, Big/Little-Endian integer parity |
| `tests/filter_test.rs` | Pre-Compression Filters | Roundtrip fidelity for Delta, ByteShuffle, BitShuffle |
| `tests/encryption_test.rs` | Cryptography Subsystem | XChaCha20-Poly1305 AEAD integrity, SIV filename encryption |
| `tests/fsck_test.rs` | Consistency Scanner | Detection of orphan inodes, leaked blocks, and cross-links |
| `tests/fsck_extended_test.rs` | Extended FSCK | Orphan, leaked, missing, cross-linked block detection |
| `tests/defrag_test.rs` | Online Defragmentation | 3-step atomic rename, metadata preservation, rollback safety |
| `tests/defrag_seekable_chunk_test.rs` | Seekable Defrag | COW extent swap crash safety |
| `tests/cli_test.rs` | Command-Line Interface | Argument parsing, password prompts, `--json` format |
| `tests/cli_all_commands_test.rs` | Full CLI Coverage | All subcommands, edge cases |
| `tests/cli_concurrent_process_test.rs` | Multi-Process CLI | IPC mode, master election, concurrent puts/gets |
| `tests/cli_extended_test.rs` | Extended CLI | Additional flags, error paths |
| `tests/cli_mkdir_test.rs` | mkdir CLI | Directory creation via CLI |
| `tests/cli_recursive_test.rs` | Recursive Operations | Recursive delete, copy |
| `tests/cli_rm_test.rs` | rm CLI | File/directory removal |
| `tests/ffi_test.rs` | C Shared Library ABI | Handle lifecycle, callback directory streaming, backend switching |
| `tests/ffi_c_cpp_test.rs` | C/C++ Compiler Integration | Strict `-Wall -Wextra -Wpedantic -Werror`, C11 & C++17/20 |
| `tests/ffi_delete_test.rs` | FFI Delete | Delete file via FFI |
| `tests/ffi_extended_test.rs` | Extended FFI | Additional FFI APIs |
| `tests/ffi_robustness_test.rs` | FFI Robustness | Null pointers, oversized buffers, use-after-close |
| `tests/ffi_version_test.rs` | FFI Version | Version handshake, library path reporting |
| `tests/mcp_server_test.rs` | MCP Server | JSON-RPC over stdio, tool schemas, initialize/tools_list |
| `tests/fuse_live_mount_test.rs` | FUSE Live Mount | Real kernel FUSE mount (macFUSE/Linux) with full POSIX lifecycle |
| `tests/nfs_live_mount_test.rs` | NFS Live Mount | OS `mount_nfs` against pure-Rust NFSv3 server |
| `tests/ipc_security_test.rs` | IPC Security | Challenge-response auth, socket/secret permissions |
| `tests/async_and_ffi_test.rs` | Async & FFI | Zero-copy mmap slices, async read, group commit, C FFI session lifecycle |
| `tests/network_single_file_sync_test.rs` | Network Mode | Multi-node concurrent slice writes via `OifsSession::open_network` |
| `tests/backward_compatibility_test.rs` | Backward Compat | Opening pre-format-bump v1 images |
| `tests/format_migration_test.rs` | Format Migration | Synthesized v1 → v2 inode format migration, in-place upgrade |
| `tests/large_image_bitmap_test.rs` | Large Images | Multi-block data bitmaps beyond 128 MiB |
| `tests/crash_safety_test.rs` | Crash Safety | Explicit flush, implicit drop flush, range-based sync |
| `tests/crash_vfs_power_loss_test.rs` | Power-Loss Simulation | VFS-level crash injection and WAL replay |
| `tests/journal_test.rs` | Journal/WAL | Ring buffer, checkpoint, recovery, coalescing |
| `tests/bolero_fuzz_test.rs` | Property/Fuzz Testing | 16 harnesses for roundtrip invariants, panic-freedom |
| `tests/shuttle_concurrency_test.rs` | DPOR Concurrency | 8 scenarios for races, deadlocks, torn reads |
| `tests/concurrency_stress_test.rs` | High-Contention Stress | Multi-threaded R/W, live fsck, indirect expansion |
| `tests/session_ipc_test.rs` | Session/IPC Concurrency | Multi-process failover, auth, sharded cache promotion |
| `tests/resize_vacuum_autogrow_test.rs` | Resize/Auto-Grow | In-place grow, vacuum compaction, bounds |
| `tests/transfer_test.rs` | Transfer/Splice | Zero-copy file-to-file, cross-image, splice gates |
| `tests/perf_comparison.rs` | Performance Comparison | Implementation comparison benchmarks |
| `tests/perf_regressions_test.rs` | Perf Regression | Automated regression detection |
| `tests/dst_fault_injection_test.rs` | Fault Injection | N-th I/O, ENOSPC, torn writes with replay verification |
| `tests/stateful_differential_fuzz_test.rs` | Differential Fuzzing | fsx-style stateful model-based oracle |
| `tests/bitflip_corrupt_image_fuzz_test.rs` | Bitflip Corruption | Corrupted image recovery, CRC32C validation |
| `tests/cache_coherence_and_simd_filter_test.rs` | SIMD/Cache | Filter pipeline, cache coherence |

> **Note**: Run `cargo test --list` for the full suite list (70+ test files). The table above covers representative categories; additional test files cover zstd context pooling, filter recommendation, block pointer bounds, signal handling, session edge cases, columnar storage, and more.

---

## Running Tests

### Standard Empirical Tests

```bash
# All integration tests (release mode, ~70+ test suites)
cargo test --release

# Specific test file
cargo test --release --test integration_test

# With io_uring backend (Linux only)
cargo test --release --features io_uring

# Filter by name pattern
cargo test --release -- concurrent
```

The `tests/` directory uses dev-dependencies from `Cargo.toml`:
- `tempfile = "3.8"` — ephemeral filesystem images
- `shuttle = "0.9"` — DPOR concurrency testing
- `bolero = "0.13"` — property-based fuzzing
- `rand = "0.8"` — random test data generation
- `argon2 = { version = "0.5", features = ["alloc", "password-hash"] }` — password hashing in tests

### Bolero Property-Based Fuzzing

Bolero harnesses live in `tests/bolero_fuzz_test.rs` (16 harnesses). Under plain `cargo test`, each harness runs a bounded number of generated inputs. For continuous fuzzing with libFuzzer/AFL/honggfuzz/Kani backend:

```bash
# Run all Bolero harnesses as standard tests
cargo test --test bolero_fuzz_test

# Continuous fuzzing with libFuzzer (requires bolero CLI)
cargo bolero test --test bolero_fuzz_test blockpath_roundtrip
cargo bolero test --test bolero_fuzz_test superblock_validate_never_panics
cargo bolero test --test bolero_fuzz_test inode_format_decode_never_panics_and_roundtrips

# List available harnesses
cargo bolero test --list
```

**Representative harnesses:**
- `blockpath_roundtrip` — `BlockPath::from_logical` / `to_logical` bijection across all 262,144 indices
- `chunk_entry_roundtrip` — `ChunkEntry` bitfield serialization roundtrip
- `superblock_validate_never_panics` — `SuperBlock::validate` panic-freedom on arbitrary bytes
- `superblock_new_layout_is_consistent` — Geometry consistency for all block counts
- `inode_format_decode_never_panics_and_roundtrips` — v2 encode/decode bijection
- `bitmap_matches_naive_model` — `Bitmap::set_range`/`clear_range`/`find_first_free_from`/`find_contiguous_free_from` vs naive model
- `directory_block_parsers_never_panic` — Directory block parsing panic-freedom
- `directory_names_serialization_roundtrip` — `DirectoryEntry` serialize/deserialize
- `filter_pipeline_roundtrip` — `FilterConfig` pipeline encode/decode involution
- `ipc_read_framed_never_panics` — IPC frame decode panic-freedom
- `ipc_frame_roundtrip` — IPC frame encode/decode bijection
- `crc32c_matches_bytewise_reference` — CRC32C matches bytewise reference implementation
- `journal_decoders_never_panic` — Journal state/frame decode panic-freedom
- `journal_recover_terminates_on_arbitrary_ring` — Recovery termination on arbitrary noise
- `journal_coalesce_and_frame_preserve_semantics` — `coalesce_ops` and frame roundtrip preserve semantics
- `read_at_batch_indirect_and_sparse_matches_reference` — `read_at` across direct/indirect/double-indirect with holes vs reference buffer

### Shuttle DPOR Concurrency Testing

Shuttle tests live in `tests/shuttle_concurrency_test.rs` (8 scenarios). They use `shuttle::check_random` with 40–50 scheduler iterations per test to explore thread interleavings:

```bash
# Run all Shuttle tests
cargo test --test shuttle_concurrency_test

# Run specific scenario
cargo test --test shuttle_concurrency_test test_shuttle_concurrent_file_creation
cargo test --test shuttle_concurrency_test test_shuttle_concurrent_reader_writer
cargo test --test shuttle_concurrency_test test_shuttle_overlapping_offset_writes
cargo test --test shuttle_concurrency_test test_shuttle_concurrent_same_filename_creation
cargo test --test shuttle_concurrency_test test_shuttle_sharded_dir_cache_multi_dir_and_read_at
```

**Scenarios:**
1. **Concurrent file creation** — 3 threads create files, verify all 3 persist with correct content
2. **Concurrent reader/writer** — Writer writes 2×512B; reader must observe 0B, 512B, or 1024B (never torn)
3. **Concurrent create/delete** — Create/delete race on same name; system must stay healthy
4. **Overlapping offset writes** — 3 threads write overlapping 1KB regions; exclusive ranges pure, overlaps consistent
5. **Compression/decompression race** — Concurrent compressed write + read; decompression sees 0B or full payload
6. **Nested directory/path resolution** — Concurrent `create_directory` + `resolve_path`; no deadlock/corruption
7. **Same filename creation** — 3 threads create identical name; exactly 1 succeeds, fsck clean
8. **Sharded dir cache + read_at** — Out-of-lock index promotion, indirect reads with holes, concurrent negative lookups

---

## Formal Verification

### Kani SMT Proofs

<!-- openwiki: broken internal link [../formal_verification/README.md] file "../formal_verification/README.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Kani proofs are embedded directly in production source modules under `#[cfg(kani)]` modules named `kani_proofs` or `verification`. They are **not** in separate test files. See [docs/formal_verification/README.md](../formal_verification/README.md) for the full proof inventory.

```bash
# Run all 192 harnesses in parallel (8 CBMC workers)
cargo kani --lib -j 8 --output-format=terse

# Run the CI fast subset (34 harnesses: 9 contracts/compositional + 25 core invariants)
./scripts/kani_fast_check.sh fast

# Run only the 9 fast contract & compositional harnesses
./scripts/kani_fast_check.sh contracts-only

# Run all 13 contract & compositional harnesses (incl. 4 heavy CRC32C / bitmap contracts)
./scripts/kani_fast_check.sh contracts-all

# Run individual harnesses
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip
cargo kani --lib --harness proof_in_place_resize_bounds_sound
cargo kani --lib --harness proof_chunked_64k_offset_and_slicing_soundness
cargo kani --lib --harness proof_chunk_entry_roundtrip_all
```

**Proof distribution (192 total harnesses):**

| Category | Count | Description |
| :--- | :--- | :--- |
| **Function contracts** (`proof_for_contract`) | 8 | Pre/post conditions on public APIs with unbounded symbolic inputs |
| **Compositional stub proofs** (`#[kani::stub_verified]`) | 5 | Verified stubs replacing complex dependencies (zstd_pool, nfs, kv/bloom, kv/wal, columnar metadata window) |
| **Standard bounded harnesses** | 179 | CBMC-bounded proofs covering core format, security, protocol, and shared-disk invariants |

**CI Integration**: The `kani-fast` GitHub Actions job (pinned to Kani 0.68.0) runs the 34-harness fast subset via `./scripts/kani_fast_check.sh fast`. Four heavy CRC32C / bounded-loop contracts (100–200s each) are excluded from the PR-blocking `fast` mode and kept in `contracts-all` (bitmap scanning is also unboundedly verified in CI via Verus `crates/oifs-verified-bitmap`).

### Verus Deductive Verification

Five `#![no_std]` production crates linked directly by `oifs` provide unbounded inductive verification with **zero `assume`, `admit`, or `external_body`** escape hatches (218 verified items, 0 errors):

| Crate | Verified Items | Linked Into | Coverage |
| :--- | :--- | :--- | :--- |
| `crates/oifs-verified-bitmap` | 91 | `src/bitmap.rs::BitmapRef` | Unbounded slice lengths, entry counts, `u64` cursors; `find_next_free_bounded` (8 B symbolic, `unwind(10)`) |
| `crates/oifs-verified-sst` | 37 | `src/kv/sst.rs` | Restart intervals, key lengths, prefix restarts, `OIFSSST2` footer decode |
| `crates/oifs-verified-journal` | 15 | `src/journal.rs` | `JournalRing` wrap-around, overflow-free checkpointing, recovery scan, `tx_seq` window, `master_epoch` fencing state machine |
| `crates/oifs-verified-extents` | 50 | `src/shared_volume.rs` | Zero-allocation maximal contiguous physical run coalescing, exact 3-tier indirect block planning, ghost `Set`/`Map` 2-Phase CoW & `reclaim_orphan_blocks` invariants |
| `crates/oifs-verified-lock` | 25 | `src/shared_lock.rs`, `src/shared_pool.rs` | Byte-range lock geometry disjointness/containment, `InodeLeaseState` mutual-exclusion & refcount state machine, Second-Chance Clock eviction safety/liveness/priority |

```bash
# Run all Verus proofs (also in `.github/workflows/rust.yml` verus job)
./scripts/verus_check.sh

# Run unit tests for verified crates
cargo test -p oifs-verified-bitmap -p oifs-verified-sst -p oifs-verified-journal -p oifs-verified-extents -p oifs-verified-lock
```

### TLA+ Protocol Model Checking

Three TLA+ specifications (with matching `.cfg` files) under `docs/formal_verification/` are model-checked by TLC exhaustively on finite state spaces:

1. **`OifsCowProtection.tla` / `.cfg`** (Copy-on-Write extent replacement & reader isolation):
   - **`NoTornReadInvariant`**: Readers strictly observe either `OLD_DATA` or `NEW_DATA`, never unwritten garbage or torn blocks.
   - **`InodePointsToValidData`**: At any instant, the published Inode pointer points exclusively to valid data.
   - **`NoDanglingBlockPointer`**: Free blocks in the bitmap are never referenced by an active Inode pointer.

2. **`MasterEpochFencing.tla` / `.cfg`** (Block 0 `OFEN` fencing & `WAL2` zombie-replay protection):
   - **`NoZombieReplayInvariant`**: Crash recovery (`recover_with_min_epoch`) never replays stale `WAL2` frames with `0 < epoch < recoveryMinEpoch`.
   - **`UniqueActiveEpochOwner`**: At most one non-fenced writer owns any given epoch.
   - **`FencedWritersStayStale`**: A permanently fenced writer strictly lags `durableEpoch`.
   - **`AppliedEpochBounded`**: Applied metadata epoch never exceeds `durableEpoch`.

3. **`KvMvccGc.tla` / `.cfg`** (Embedded KV MVCC snapshot visibility & external-blob GC):
   - **`SnapshotVisibilityPreserved`**: Every active `KvSnapshot` always observes the exact version it pinned at creation time, including across concurrent two-phase `direct_flush` (transient `prev_last_seq` watermark) and compaction.
   - **`NoPrematureBlobGc`**: External blobs referenced by active snapshots are never deleted before all snapshots referencing them are dropped.
   - **`NoDanglingStoredBlob`**: Every stored entry in MemTable or SSTs points to a live blob.
   - **`LatestVersionPreserved`**: The newest committed version is always readable and backed by a live blob.

```bash
# Run all TLC model checks (also in `.github/workflows/rust.yml` tla job)
./scripts/tla_check.sh
# Or with explicit JAR path
TLA2TOOLS_JAR=/path/to/tla2tools.jar ./scripts/tla_check.sh
```

---

## ThreadSanitizer (TSAN)

**No `tsan` Cargo feature exists**. Run locally with nightly toolchain and clang TSAN support (requires `rust-src` component):

```bash
# Full test suite under TSAN (Linux target)
RUSTFLAGS="-Z sanitizer=thread" cargo +nightly test --target x86_64-unknown-linux-gnu -Z build-std --features io_uring

# Key stress tests for data race detection (mirrors `.github/workflows/rust.yml` sanitizers-tsan job)
cargo +nightly test -Zsanitizer=thread --test rwlock_concurrency_test
cargo +nightly test -Zsanitizer=thread --test concurrent_same_file_test
cargo +nightly test -Zsanitizer=thread --test fuse_test
cargo +nightly test -Zsanitizer=thread --test zstd_context_pool_test
cargo +nightly test -Zsanitizer=thread --test session_and_cache_test
cargo +nightly test -Zsanitizer=thread --test cache_coherence_and_simd_filter_test
cargo +nightly test -Zsanitizer=thread --test shared_pool_test

# Multi-process tests (optional skip via TSAN_SKIP_MULTIPROCESS=1)
cargo +nightly test -Zsanitizer=thread --test seekable_chunked_concurrency_test
cargo +nightly test -Zsanitizer=thread --test shared_volume_test
```

**High-value TSAN targets (from `scripts/sanitizer_check.sh`):**
- `rwlock_concurrency_test.rs` — 16 readers, mixed R/W, flush/read concurrency, sharded inode cache (32 shards, 2048 capacity)
- `concurrency_stress_test.rs` — 6 threads × 20 iterations of 2KB writes + live fsck
- `session_ipc_test.rs` — Multi-process failover, auth, sharded cache promotion
- `shuttle_concurrency_test.rs` — DPOR scheduling under TSAN instrumentation

The existing Shuttle model checking and Kani/Verus formal verification provide stronger guarantees than dynamic TSAN analysis for the verified code paths, as they systematically explore thread interleavings or prove properties over all inputs.

---

## Miri Undefined-Behaviour Detection

```bash
# Core subset (default x86_64-apple-darwin target for SSE2 interpretability)
./scripts/miri_check.sh

# On Linux host
MIRI_TARGET=x86_64-unknown-linux-gnu ./scripts/miri_check.sh
```

Miri covers pure in-memory `unsafe` code: SIMD filters (SSE2 kernels + scalar tails), hardware CRC32C dispatch, `SendRwLock`, worker-pool task hand-off (`par_for_index`), bitmap/inode/inode_format/xattr/directory/superblock/KV parsers. It cannot execute FFI/syscalls (Zstd, `mmap`, `fcntl`, FUSE/NFS sockets, `io_uring`). aarch64 NEON kernels are not interpretable.

---

## Fault Injection Infrastructure

OIFS includes a sophisticated fault injection framework in `tests/dst_fault_injection_test.rs` and `tests/crash_vfs_power_loss_test.rs`:

### Systematic N-th I/O Fault Injection
- Injects `IoError` or `NoSpace` (ENOSPC) on the N-th write/sync operation
- Tests inline WAL creates, large ordered-mode writes, `WriteBatch` atomic commits, rename-overwrite with xattrs, Seekable 64K + truncate + defragment
- Verifies recovered filesystem state matches either pre- or post-commit atomic state via exhaustive prefix replay

### Power-Loss Trace Replay
- Records every exact `pwrite(2)`, `set_len(2)`, `sync_data(2)` barrier under `StorageMode::FileIo + DurabilityMode::Strict`
- Replays exhaustive prefix cuts (`0..=N`), adversarial intra-barrier write reordering, random subset drops
- Injects 512-byte torn-sector and 32-byte torn WAL ring header truncations across all Strict WAL operations
- Tests both plaintext and encrypted images (Argon2id key derivation validated)

### Deterministic Simulation Testing (DST)
- Seeded pseudo-random workloads against in-memory reference model (`ModelFs`)
- Verifies full payload parity, directory hierarchy parity, random `read_at` slices
- Cross-mode `Mmap` ↔ `FileIo` reopens, `verify_integrity()` consistency checks
- Tail-latency attribution (`lock_wait`, `storage_sync`, `ipc_rtt`)

---

## Sanitizers (ASan / LSan / UBSan)

```bash
# Rust FFI suites (ASan + LSan + UBSan)
./scripts/sanitizer_check.sh asan

# Native C11 / C++17 / C++20 FFI boundary
./scripts/sanitizer_check.sh cpp-asan

# All sanitizer modes
./scripts/sanitizer_check.sh all
```

Covers `src/ffi.rs` (260 `unsafe` occurrences), `include/oifs.h`, `include/oifs.hpp`, and C/C++ test binaries under `-fsanitize=address,undefined`. Linux CI enables LSan (`detect_leaks=1`); macOS arm64 disables LSan (`detect_leaks=0`).

---

## Release Gate: `scripts/release_check.sh`

The pre-release verification script runs an 8-step gate. It is the authoritative CI-equivalent for local validation.

```bash
# Full release check (all stages, ~10–15 min)
./scripts/release_check.sh

# Fast check: skip Kani, Shuttle, Coverage (~2–3 min)
./scripts/release_check.sh --quick

# Skip only Kani formal proofs
./scripts/release_check.sh --no-kani

# Skip only coverage report
./scripts/release_check.sh --no-coverage

# Help
./scripts/release_check.sh --help
```

### Step-by-Step Breakdown

| Step | Command | Purpose | Skip Condition |
| :--- | :--- | :--- | :--- |
| **1** | `cargo fmt --check` | Code formatting | Never |
| **2** | `cargo clippy --lib --bins -- -D warnings` | Zero-warning lint | Never |
| **3** | `cargo build --release --all-targets --features mcp` | Release compilation | Never |
| **4** | `cargo test --release` | Full empirical test run | Never |
| **5** | `cargo test --test shuttle_concurrency_test` | Shuttle DPOR concurrency | `--quick` (implied) |
| **6** | `cargo kani -j 8 --output-format=terse` | ~192 Kani proofs parallel | `--quick` or `--no-kani` |
| **7** | LLVM coverage (`llvm-profdata` + `llvm-cov`) | Code coverage report | `--quick` or `--no-coverage` |
| **8** | `git status --porcelain` | Clean working tree | Never |

### Key Implementation Details

- **Parallel Kani**: Uses `-j 8` with terse output; falls back to sequential if plugin too old. Controlled by `KANI_JOBS` env var (default 8).
- **Test Log Validation**: Step 4 greps test output for `FAILED` markers per verification rules.
- **Coverage Toolchain**: Prefers `rustup component add llvm-tools-preview` toolchain binaries over system LLVM.
- **Exit Codes**: Returns 0 on full success, 1 if any step fails (with summary).

---

## CI Workflows (`.github/workflows/rust.yml`)

| Job | Purpose | Key Configuration |
| :--- | :--- | :--- |
| `build` | Compile + all tests | `cargo build --features mcp`, `cargo test --features mcp`, verified sub-crate tests |
| `verus` | Unbounded deductive proofs | Rust 1.100.1, Verus 0.2026.12.13.c2ee748, `./scripts/verus_check.sh` |
| `tla` | TLC model checking | `tla2tools.jar` v1.8.0 (SHA256-pinned), `./scripts/tla_check.sh` |
| `kani-fast` | Fast Kani subset (34 harnesses) | Kani 0.68.0, `./scripts/kani_fast_check.sh fast` |
| `sanitizers-asan` | Rust FFI + C/C++ FFI ASan/LSan/UBSan | nightly-2026-08-21, `./scripts/sanitizer_check.sh asan`, `cpp-asan` |
| `sanitizers-tsan` | Concurrency TSan | nightly-2026-08-21 + rust-src, `./scripts/sanitizer_check.sh tsan` |
| `security-audit` | cargo-audit | `cargo audit` |

---

## Test Tier Summary

| Tier | Tool | Scope | Guarantees | Location |
| :--- | :--- | :--- | :--- | :--- |
| **Empirical** | `cargo test --release` | 70+ integration suites | Concrete end-to-end correctness | `tests/*.rs` |
| **Property/Fuzz** | Bolero (`cargo bolero test`) | 16 harnesses | Roundtrip invariants, panic-freedom | `tests/bolero_fuzz_test.rs` |
| **Concurrency (DPOR)** | Shuttle (`cargo test --test shuttle`) | 8 scenarios | Race/deadlock freedom under exploration | `tests/shuttle_concurrency_test.rs` |
| **Formal (SMT)** | Kani (`cargo kani --lib`) | 192 harnesses (8 contracts + 5 stubs + 179 bounded) | ∀-quantified safety, bijectivity, layout | `src/*.rs` under `#[cfg(kani)]` |
| **Formal (Deductive)** | Verus (`./scripts/verus_check.sh`) | 218 verified items across 5 crates | Unbounded induction, zero escape hatches | `crates/oifs-verified-*/src/lib.rs` |
| **Protocol** | TLA+ TLC (`./scripts/tla_check.sh`) | 3 specs | Linearizability of COW swap, epoch fencing, MVCC GC | `docs/formal_verification/*.tla` |
| **Dynamic Race** | TSAN (nightly) | Stress suites | Data race detection | `tests/*_stress_test.rs`, `tests/*_ipc_test.rs` |
| **UB Detection** | Miri (`./scripts/miri_check.sh`) | Pure in-memory unsafe | Aliasing, alignment, OOB, uninit reads | `src/*.rs` (no FFI/syscalls) |
| **Fault Injection** | DST / VFS Crash Sim | N-th I/O, ENOSPC, torn writes | Crash consistency, replay equivalence | `tests/dst_fault_injection_test.rs`, `tests/crash_vfs_power_loss_test.rs` |

---

## Related Documentation

- [Crash Safety Testing](../testing/crash_safety_testing.md)
- [Integration Testing](../testing/integration_testing.md)
- [Kani Verification](../testing/kani_verification.md)
- [TSAN Testing](../testing/tsan_testing.md)
<!-- openwiki: broken internal link [../formal_verification/README.md] file "../formal_verification/README.md" does not exist. Fix the href or restore the target, then delete this comment. -->
- [Formal Verification README](../formal_verification/README.md)
