---
type: "Reference"
title: "Testing & Verification"
description: "Multi-tier verification strategy: empirical unit/integration tests (70+ test suites), Bolero property/fuzz testing (16 harnesses), Shuttle DPOR concurrency testing (8 scenarios), Kani formal verification (172 proof functions, 186 total proofs including function contracts and stubs), ThreadSanitizer data-race detection, TLA+ model checking, and release_check.sh gate script."
tags: ["testing", "verification", "kani", "shuttle", "bolero", "tsan", "release-gate", "formal-verification", "tla+"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-19T13:40:22.687Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-478599bafaa2666d34684cda
    resource: repo://docs/formal_verification/README.md
  - id: openwiki-source-111508bcc7826871de86b6c4
    resource: repo://scripts/release_check.sh
  - id: openwiki-source-57692e9ab78d05d0aeba3e7c
    resource: repo://src/allocator.rs
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-69dc9c7ca45b38a30db2f06f
    resource: repo://src/bitmap.rs
  - id: openwiki-source-803edaecf1f865b4bfc742ef
    resource: repo://src/columnar.rs
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-c91c74d83af85a9fc32352c6
    resource: repo://src/disk/batch.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-7d8517379a7d69084d77cf05
    resource: repo://src/disk/resize.rs
  - id: openwiki-source-815458f7d1f1606424d91844
    resource: repo://src/disk/transfer.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-e3c399d7c7c16fff21ed2fd0
    resource: repo://src/inode_format.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-32f1512ef9415ecb8e7277f7
    resource: repo://src/keyslot.rs
  - id: openwiki-source-ede3252abcfd488b7c655b72
    resource: repo://src/kv/bloom.rs
  - id: openwiki-source-45e43739a0b21f613dc25fbe
    resource: repo://src/kv/mod.rs
  - id: openwiki-source-70826c5a0ad7cadb0e98d2b1
    resource: repo://src/kv/sst.rs
  - id: openwiki-source-439cd724b8176877ef980376
    resource: repo://src/kv/wal.rs
  - id: openwiki-source-9e092a3d74c24954a34de41a
    resource: repo://src/metrics.rs
  - id: openwiki-source-3631336be3d6ebf7c8d4dd97
    resource: repo://src/nfs.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
  - id: openwiki-source-520c905a80f094c7914b4036
    resource: repo://src/xattr.rs
  - id: openwiki-source-cf4646d1b98d2e5c392cf784
    resource: repo://src/zstd_pool.rs
  - id: openwiki-source-4dd40261c9252cfa88de26ff
    resource: repo://tests/bolero_fuzz_test.rs
  - id: openwiki-source-3a3f748bdf99b9136a141628
    resource: repo://tests/cli_test.rs
  - id: openwiki-source-120f0cc600d844dc98f88d46
    resource: repo://tests/concurrency_stress_test.rs
  - id: openwiki-source-9aac3242153060207ee25af4
    resource: repo://tests/crash_safety_test.rs
  - id: openwiki-source-bb40fa17bd09d24ebba1a72a
    resource: repo://tests/defrag_test.rs
  - id: openwiki-source-909009dd87b5cef658a4786c
    resource: repo://tests/dst_fault_injection_test.rs
  - id: openwiki-source-eef8257b6cec597b28315ce1
    resource: repo://tests/encryption_test.rs
  - id: openwiki-source-ac22c6c75748af0e3789862c
    resource: repo://tests/ffi_test.rs
  - id: openwiki-source-3c96e510942a9d6c6179a866
    resource: repo://tests/fsck_test.rs
  - id: openwiki-source-8f155826ca43aa661bad202e
    resource: repo://tests/fuse_live_mount_test.rs
  - id: openwiki-source-8ab3a63a56b627706c5b2737
    resource: repo://tests/integration_test.rs
  - id: openwiki-source-b0f9117e3c34930435de9b17
    resource: repo://tests/mcp_server_test.rs
  - id: openwiki-source-55b6a85605e444554876b719
    resource: repo://tests/nfs_live_mount_test.rs
  - id: openwiki-source-f5fc784bdd165f98d56a2074
    resource: repo://tests/perf_comparison.rs
  - id: openwiki-source-56a94f4f108fa17aad65e17d
    resource: repo://tests/resize_vacuum_autogrow_test.rs
  - id: openwiki-source-89dfa6f9ae01afe2c6645cb0
    resource: repo://tests/rwlock_concurrency_test.rs
  - id: openwiki-source-4dd96a71b25353481dd09366
    resource: repo://tests/session_ipc_test.rs
  - id: openwiki-source-5b30823597738f668b07d33c
    resource: repo://tests/shuttle_concurrency_test.rs
  - id: openwiki-source-ef6b66510a305d3804f79ba3
    resource: repo://tests/stateful_differential_fuzz_test.rs
  - id: openwiki-source-7e83af15c06c419dab8a9232
    resource: repo://tests/transfer_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-19T13:40:22.687Z" }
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
│  (Unit / Integ)  │       │ (Randomized DPOR)│       │   (Kani / TLA+)  │
├──────────────────┤       ├──────────────────┤       ├──────────────────┤
│ Concrete values  │       │ Permutes thread  │       │ Mathematical     │
│ End-to-end I/O   │       │ interleavings    │       │ proofs for ALL   │
│ FFI, CLI, MCP    │       │ Catches races &  │       │ symbolic inputs  │
│ 70+ test suites  │       │ deadlocks        │       │ 172 Kani proofs  │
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
4. **Formal Verification (AWS Kani Rust Verifier & TLA+)**: Utilizes SAT/SMT solvers (CBMC/CaDiCaL) and formal specification to mathematically prove safety invariants across all possible symbolic inputs and concurrent protocol transitions.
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

### Kani Formal Verification

<!-- openwiki: broken internal link [../formal_verification/README.md] file "../formal_verification/README.md" does not exist. Fix the href or restore the target, then delete this comment. -->
Kani proofs are embedded directly in production source modules under `#[cfg(kani)]` modules named `kani_proofs` or `verification`. They are **not** in separate test files. See [docs/formal_verification/README.md](../formal_verification/README.md) for the full proof inventory.

```bash
# Run all ~172 proof functions in parallel (8 CBMC workers)
cargo kani --lib -j 8 --output-format=terse

# Run sequential (fallback if plugin too old)
cargo kani --lib

# Run individual harnesses
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip
cargo kani --lib --harness proof_in_place_resize_bounds_sound
cargo kani --lib --harness proof_chunked_64k_offset_and_slicing_soundness
cargo kani --lib --harness proof_chunk_entry_roundtrip_all
cargo kani --lib --harness proof_block_path_roundtrip_all_indices
```

**Proof distribution by module (172 proof functions):**

| Module | Proof Count | Focus Areas |
| :--- | :--- | :--- |
| `filters.rs` | 16 | Delta/Shuffle involution, pipeline roundtrip, transpose |
| `inode.rs` | 11 | BlockPath bijection, tier boundaries, ChunkEntry isolation |
| `inode_format.rs` | 5 | v2 encode/decode bijection, CRC32C bit-flip detection |
| `superblock.rs` | 12 | Layout ordering, journaled non-overlap, validation |
| `journal.rs` | 24 | Ring cursor, CRC32C bit-flip, coalescing, state machine |
| `allocator.rs` | 5 | Allocation bounds, roundtrip, exhaustion |
| `bitmap.rs` | 10 | Set/clear/get, find_first, population count |
| `directory.rs` | 11 | Entry encode/decode, hash, iteration |
| `disk.rs` | 17 | Core disk operations, extent management |
| `disk/batch.rs` | 2 | WriteBatch chunking, range coalescing |
| `disk/caches.rs` | 1 | FileIo cache strategies |
| `disk/maintenance.rs` | 1 | Auto-defrag maintenance |
| `disk/resize.rs` | 5 | In-place resize bounds soundness |
| `disk/transfer.rs` | 9 | Transfer/splice gates, zero-copy |
| `encryption.rs` | 3 | AEAD integrity, key derivation, nonce uniqueness |
| `zstd_pool.rs` | 0 | Pool sizing, frame roundtrip (stub-verified) |
| `io_engine.rs` | 3 | Backend selection, batched read bounds |
| `auto_defrag.rs` | 1 | COW swap atomicity, rollback safety |
| `ipc.rs` | 3 | Frame encode/decode, auth challenge |
| `ffi.rs` | 3 | Handle lifecycle, null safety |
| `fuse.rs` | 3 | Protocol-level proofs |
| `nfs.rs` | 0 | Protocol-level proofs (stub-verified) |
| `storage.rs` | 8 | Storage layer invariants |
| `keyslot.rs` | 3 | Key derivation, slot encoding |
| `kv/bloom.rs` | 0 | Bloom filter merge/contains (stub-verified) |
| `kv/mod.rs` | 1 | MVCC snapshot stripe retention |
| `kv/sst.rs` | 3 | SSTable encoding/bounds |
| `kv/wal.rs` | 0 | WAL append invariants (stub-verified) |
| `metrics.rs` | 2 | Latency histogram bounds |
| `xattr.rs` | 2 | Extended attribute bounds |
| `columnar.rs` | 3 | ZoneMap pruning & parser safety |

**Total proof functions: 172**

<!-- openwiki: broken internal link [../formal_verification/README.md] file "../formal_verification/README.md" does not exist. Fix the href or restore the target, then delete this comment. -->
The [formal verification documentation](../formal_verification/README.md) reports **186 total Kani proofs** which includes:
- 172 standard proof harnesses (`fn proof_*` functions)
- 8 function contracts (pre/post conditions on public APIs)
- 5 compositional `#[kani::stub_verified]` proofs (verified stubs replacing complex dependencies)

The 5 stub-verified modules are: `zstd_pool`, `nfs`, `kv/bloom`, `kv/wal`, and `columnar` metadata window.

### ThreadSanitizer (TSAN)

**No `tsan` Cargo feature exists**. Run locally with nightly toolchain and clang TSAN support:

```bash
# Full test suite under TSAN
RUSTFLAGS="-Z sanitizer=thread" cargo +nightly test --target x86_64-unknown-linux-gnu -Z build-std --features io_uring

# Key stress tests for data race detection
cargo +nightly test -Zsanitizer=thread --test concurrency_stress_test
cargo +nightly test -Zsanitizer=thread --test rwlock_concurrency_test
cargo +nightly test -Zsanitizer=thread --test session_ipc_test
cargo +nightly test -Zsanitizer=thread --test shuttle_concurrency_test
```

**High-value TSAN targets:**
- `concurrency_stress_test.rs` — 6 threads × 20 iterations of 2KB writes + live fsck
- `rwlock_concurrency_test.rs` — 16 readers, mixed R/W, flush/read concurrency, sharded inode cache (32 shards, 2048 capacity)
- `session_ipc_test.rs` — Multi-process failover, auth, sharded cache promotion
- `shuttle_concurrency_test.rs` — DPOR scheduling under TSAN instrumentation

The existing Shuttle model checking and Kani formal verification provide stronger guarantees than dynamic TSAN analysis for the verified code paths, as they systematically explore thread interleavings or prove properties over all inputs.

### TLA+ Model Checking

The `OifsCowProtection.tla` specification verifies COW extent pointer swap linearizability under arbitrary preemptive interleavings:

```bash
# Using tlapm / tla2tools
java -cp tla2tools.jar tlc2.TLC OifsCowProtection.tla \
  -config OifsCowProtection.cfg \
  -deadlock \
  -workers 4
```

**Verified invariants:**
- `NoTornReadInvariant` — Readers observe only `OLD_DATA` or `NEW_DATA`, never garbage
- `InodePointsToValidData` — Published inode pointer always references valid data
- `NoDanglingBlockPointer` — Free bitmap blocks never referenced by active inode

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
| **6** | `cargo kani -j 8 --output-format=terse` | ~172 Kani proofs parallel | `--quick` or `--no-kani` |
| **7** | LLVM coverage (`llvm-profdata` + `llvm-cov`) | Code coverage report | `--quick` or `--no-coverage` |
| **8** | `git status --porcelain` | Clean working tree | Never |

### Key Implementation Details

- **Parallel Kani**: Uses `-j 8` with terse output; falls back to sequential if plugin too old. Controlled by `KANI_JOBS` env var (default 8).
- **Test Log Validation**: Step 4 greps test output for `FAILED` markers per verification rules.
- **Coverage Toolchain**: Prefers `rustup component add llvm-tools-preview` toolchain binaries over system LLVM.
- **Exit Codes**: Returns 0 on full success, 1 if any step fails (with summary).

---

## Test Tier Summary

| Tier | Tool | Scope | Guarantees | Location |
| :--- | :--- | :--- | :--- | :--- |
| **Empirical** | `cargo test --release` | 70+ integration suites | Concrete end-to-end correctness | `tests/*.rs` |
| **Property/Fuzz** | Bolero (`cargo bolero test`) | 16 harnesses | Roundtrip invariants, panic-freedom | `tests/bolero_fuzz_test.rs` |
| **Concurrency (DPOR)** | Shuttle (`cargo test --test shuttle`) | 8 scenarios | Race/deadlock freedom under exploration | `tests/shuttle_concurrency_test.rs` |
| **Formal (SMT)** | Kani (`cargo kani --lib`) | 172 proofs + 8 contracts + 5 stubs | ∀-quantified safety, bijectivity, layout | `src/*.rs` under `#[cfg(kani)]` |
| **Protocol** | TLA+ (TLC) | 1 spec | Linearizability of COW swap | `docs/formal_verification/OifsCowProtection.tla` |
| **Dynamic Race** | TSAN (nightly) | Stress suites | Data race detection | `tests/*_stress_test.rs`, `tests/*_ipc_test.rs` |
| **Fault Injection** | DST / VFS Crash Sim | N-th I/O, ENOSPC, torn writes | Crash consistency, replay equivalence | `tests/dst_fault_injection_test.rs`, `tests/crash_vfs_power_loss_test.rs` |

---

## Related Documentation

- [Architecture: Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md)
- [Architecture: Journal](../architecture/journal.md)
- [Testing: Crash Safety Testing](../testing/crash_safety_testing.md)
- [Testing: Integration Testing](../testing/integration_testing.md)
- [Testing: Kani Verification](../testing/kani_verification.md)
- [Testing: TSan Testing](../testing/tsan_testing.md)
