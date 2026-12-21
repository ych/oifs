# OIFS Formal Verification Suite

This directory contains formal specifications and mathematical verification artifacts for the OIFS file system.

## 1. Scope of Formal Verification in OIFS

OIFS employs a multi-tiered formal verification and model checking methodology:

| Tier | Methodology | Verification Target | Status |
| :--- | :--- | :--- | :--- |
| **Language** | **RustBelt Type Semantics (Coq)** | Data-Race Freedom under Safe Rust and `RwLock` | Proven by Rust language type system |
| **Concurrency** | **Shuttle Bounded Model Checking (DPOR)** | Randomized thread interleavings, No Torn Reads, `OpenMode` race mutual exclusion | Active (`tests/shuttle_concurrency_test.rs`) |
| **Symbolic SMT** | **AWS Kani Rust Verifier (CBMC/CaDiCaL)** | Exhaustive symbolic verification (**192 proofs**: 8 function contracts + 184 standard harnesses, including 5 compositional `#[kani::stub_verified]` proofs) across extent allocation, bit isolation, inode v3/v4/v5 CRC32C, 511-slot indirect (`OIND`) & 4088 B directory (`ODIR`) CRC32C trailers, Auto-Grow/Vacuum resize, WriteBatch chunking, range coalescing, slice clamping, transfer/splice gates, FileIo cache/sync/bitmap strategies, Keyslots, LSM-Lite KV (`Bloom`/`OIFSSST2` prefix restarts/`WAL`/MVCC snapshots), `columnar` `ZoneMap` pruning & parser safety, xattr, `SEEK_DATA`/`SEEK_HOLE`, latency histograms, DST fault injector, Block 0 extensions, WAL epoch fencing, NFSv3/FUSE protocols, shared-disk byte-range locking / lease state / pool eviction / run coalescing (`shared_lock`, `shared_pool`, `shared_volume`), and 128B cache padding | Active (CI fast subset: `.github/workflows/rust.yml` via `./scripts/kani_fast_check.sh`, 34 fast contract & core invariant harnesses; full local: `cargo kani --lib -j 8 --output-format=terse`) |
| **Deductive SMT** | **Verus (Z3)** | Unbounded inductive verification with zero `assume`, `admit`, or `external_body` across five `#![no_std]` production crates linked directly by `oifs` (**218 verified items, 0 errors**; zero spec-code drift): (1) `crates/oifs-verified-bitmap` (**91 verified items, 0 errors**) linked into `src/bitmap.rs::BitmapRef`; (2) `crates/oifs-verified-sst` (**37 verified items, 0 errors**) linked into `src/kv/sst.rs`; (3) `crates/oifs-verified-journal` (**15 verified items, 0 errors**) linked into `src/journal.rs` covering `JournalRing` wrap-around, overflow-free checkpointing, recovery scan transitions, 64-bit `tx_seq` window, and `master_epoch` fencing state machine; (4) `crates/oifs-verified-extents` (**50 verified items, 0 errors**) linked into `src/shared_volume.rs` covering zero-allocation maximal contiguous physical run coalescing, exact 3-tier indirect block planning (with unbounded equivalence to the `wire_block_pointers` loop), and ghost `Set`/`Map` 2-Phase CoW & `reclaim_orphan_blocks` invariants; (5) `crates/oifs-verified-lock` (**25 verified items, 0 errors**) linked into `src/shared_lock.rs` and `src/shared_pool.rs` covering overflow-free byte-range lock geometry disjointness/containment, the `InodeLeaseState` mutual-exclusion & refcount state machine, and Second-Chance Clock eviction safety/liveness/priority | Active (CI: `.github/workflows/rust.yml`, local: `./scripts/verus_check.sh`) |
| **Protocol** | **TLA+ Specification & TLC Model Checker** | Exhaustive finite-state protocol checking across COW extent pointer swapping (`OifsCowProtection.tla`), Block 0 `OFEN` / `WAL2` `master_epoch` split-brain & zombie-replay fencing (`MasterEpochFencing.tla`), and KV MVCC snapshot watermark / external-blob GC safety (`KvMvccGc.tla`) | Active (CI: `.github/workflows/rust.yml`, local: `./scripts/tla_check.sh`) |

---

## 2. TLA+ Specifications (TLC Model Checker)

OIFS maintains **three** TLA+ protocol specifications (with matching `.cfg` files) under `docs/formal_verification/`:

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

### Running the TLC Model Checker

TLC runs automatically in GitHub Actions (`.github/workflows/rust.yml`, `tla` job using SHA256-pinned `tla2tools.jar` v1.8.0). To run locally (requires Java and `tla2tools.jar`):

```bash
./scripts/tla_check.sh
TLA2TOOLS_JAR=/path/to/tla2tools.jar ./scripts/tla_check.sh
```

---

## 3. Kani SMT Proofs in Rust

OIFS maintains **192 AWS Kani harnesses** (8 function contracts + 184 standard harnesses, including 5 compositional `#[kani::stub_verified]` proofs) across its core engine (`superblock`, `inode`, `inode_format`, `bitmap`, `allocator`, `directory`, `disk`, `disk::resize`, `disk::batch`, `disk::caches`, `disk::transfer`, `disk::maintenance`, `journal`, `storage`, `keyslot`, `kv::bloom`, `kv::sst`, `kv::wal`, `kv::mod`, `columnar`, `xattr`, `metrics`, `encryption`, `filters`, `zstd_pool`, `io_engine`, `auto_defrag`, `ipc`, `ffi`, `fuse`, `nfs`, `shared_lock`, `shared_pool`, and `shared_volume`).

To execute the Kani symbolic execution proofs:

A 34-harness fast subset (9 fast contract/compositional proofs + 25 core format, security, protocol, and shared-disk invariants) runs automatically in GitHub Actions (`.github/workflows/rust.yml`, `kani-fast` job pinned to Kani `0.68.0`). Four heavy CRC32C / bounded-loop contracts (100–200s each) are excluded from the PR-blocking `fast` mode and kept in `contracts-all` (bitmap scanning is also unboundedly verified in CI via Verus `crates/oifs-verified-bitmap`).

```bash
# Run the CI fast contract & core invariant subset (34 harnesses, --no-default-features)
./scripts/kani_fast_check.sh fast

# Run only the 9 fast contract & compositional harnesses
./scripts/kani_fast_check.sh contracts-only

# Run all 13 contract & compositional harnesses (incl. 4 heavy CRC32C / bitmap contracts)
./scripts/kani_fast_check.sh contracts-all

# Run all 192 proofs in parallel
cargo kani --lib -j 8 --output-format=terse

# Run individual harnesses
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip
cargo kani --lib --harness proof_in_place_resize_bounds_sound
cargo kani --lib --harness proof_chunked_64k_offset_and_slicing_soundness
cargo kani --lib --harness proof_chunk_entry_roundtrip_all
```

---

## 4. Verification Coverage & TCB Matrix

This section states what each verification layer **does** and **does not** establish, so the
strength of the claims can be judged without reading every harness.

### 4.1 Coverage by technique

| Technique | Strength | Scope in OIFS | Known limits |
| :--- | :--- | :--- | :--- |
| **Verus deductive proofs** (`crates/oifs-verified-bitmap`, `crates/oifs-verified-sst`, `crates/oifs-verified-journal`, `crates/oifs-verified-extents`, `crates/oifs-verified-lock`, `scripts/verus_check.sh`) | Unbounded induction over arbitrary slice lengths, entry counts, restart intervals, key lengths, `u64` ring cursors, `tx_seq`, epochs, physical block IDs, pointers-per-block (`1..=4096`), lock ranges, `u32` reader counts, and ghost `Set`/`Map` CoW states; zero `assume`/`admit`/`external_body` | Five production `#![no_std]` sub-crates linked directly by `oifs` (also tested under Cargo, Kani, and Miri): (1) `oifs-verified-bitmap` called by `BitmapRef` (91 verified items); (2) `oifs-verified-sst` called by `src/kv/sst.rs` (37 verified items); (3) `oifs-verified-journal` (zero `alloc`) called by `src/journal.rs` for `ring_used`, overflow-free `ring_checkpoint_tail`, `plan_ring_append`, recovery scan steps, `tx_seq_is_valid_in_ring`, and `master_epoch` fencing (15 verified items); (4) `oifs-verified-extents` (zero `alloc`) called by `src/shared_volume.rs` for `try_for_each_phys_run` (`next_phys_run`), `estimate_indirect_blocks_needed` (`plan_indirect_blocks`, `simulate_wire_indirect_count`), and `cow_protocol` 2-Phase CoW & orphan-reclamation lemmas (50 verified items); (5) `oifs-verified-lock` (zero `alloc`) called by `src/shared_lock.rs` and `src/shared_pool.rs` for `ByteRange` geometry disjointness/containment, `InodeLeaseState` transitions, and Second-Chance Clock eviction `second_chance_decision` / `find_second_chance_victim` (25 verified items) | All five crates are directly linked for the listed paths; raw byte-level `search_v2_block_inner` decoding in `src/kv/sst.rs` still delegates only header/record bounds and comparator to `oifs-verified-sst` |
| **Kani function contracts** (`proof_for_contract` + `stub_verified`) | Unbounded in the symbolic inputs of the function (all `2^N` byte arrays / all `u64`) | 8 contracts: `BlockPath::{from,to}_logical_with_ptrs`, `ChunkEntry::new`, `ColumnarHeader/Footer::decode_raw`, `SstFooter::decode_raw`, `should_replay_frame_epoch`, `BitmapRef::find_next_free_bounded` (8 B symbolic bitmap, `unwind(10)`); 5 compositional caller proofs. All 9 fast contracts/compositional proofs run in CI (`scripts/kani_fast_check.sh fast`); all 13 run under `contracts-all` | Only functions with a contract; callers trust the contract once it verifies |
| **Kani standard harnesses** | Bounded (CBMC unwinding) | 184 harnesses; sizes are deliberately small (e.g. 64 B directory block, 96 B `OIFSSST2` block, 2-element `ZoneMap`, rings `<= 2^20`, 4-block run coalescing). 25 fast core format/security/protocol/shared-disk smoke harnesses run in CI (`scripts/kani_fast_check.sh fast`) | A property holds up to the stated bound; the real 4 KiB scale relies on the bound argument, Verus proofs, unit/integration tests and fuzzing |
| **Sanitizers (ASan / LSan / UBSan / TSan)** (`scripts/sanitizer_check.sh`) | Dynamic memory-safety, leak, UB, and data-race detection across native execution (incl. C/C++ FFI and OS syscalls) | Rust FFI suites (`ffi_*`, `async_and_ffi_test`, `protocol_ffi_stability_regressions_test`), native C11/C++17/C++20 suites (`ffi_c_cpp_test`, `cpp_api_test`) under `-fsanitize=address,undefined`, and concurrency suites (`rwlock_concurrency_test`, `concurrent_same_file_test`, `seekable_chunked_concurrency_test`, `fuse_test`, `zstd_context_pool_test`, `session_and_cache_test`, `cache_coherence_and_simd_filter_test`, `shared_volume_test`, `shared_pool_test`) under TSan | Active (CI: `.github/workflows/rust.yml`, local: `./scripts/sanitizer_check.sh`); macOS arm64 disables LSan (`detect_leaks=0`), Linux CI enables LSan (`detect_leaks=1`) |
| **Miri** (`scripts/miri_check.sh`) | Dynamic UB detection (aliasing, alignment, out-of-bounds, uninitialised reads, data races in the interpreted schedule) on concrete inputs | SIMD filters (SSE2 kernels + scalar tails, aligned/unaligned windows), hardware CRC32C dispatch, `SendRwLock`, worker-pool task hand-off (`par_for_index`), bitmap/inode/inode_format/xattr/directory/superblock/KV parsers | No FFI/syscalls; aarch64 NEON kernels not interpretable (see 4.3); only inputs actually executed |
| **Shuttle (DPOR)** | Randomised/bounded schedule exploration | `RwLock`, `OpenMode` races (`tests/shuttle_concurrency_test.rs`) | Not exhaustive |
| **Bolero / DST / differential fuzz** | Statistical | Parsers, crash-image mutation, fault injection | No completeness guarantee |
| **TLA+ (TLC)** (`docs/formal_verification/*.tla`, `scripts/tla_check.sh`) | Exhaustive on the finite model | `OifsCowProtection.tla` (COW pointer swap), `MasterEpochFencing.tla` (`OFEN` / `WAL2` epoch fencing & zombie replay), `KvMvccGc.tla` (`KvSnapshot` watermark & external-blob GC) | Abstract protocol model, not compiled Rust code (code-level invariants are covered by Verus/Kani) |

### 4.2 Trusted Computing Base (assumed, not proven)

| Component | Assumption | Mitigation / evidence |
| :--- | :--- | :--- |
| `rustc` / LLVM codegen, `std` | Correct compilation and standard-library soundness | Pinned nightly for Kani/Miri; release workflow builds on stable |
| OS syscalls (`pread`/`pwrite`/`preadv`, `mmap`, `fcntl` OFD locks / `flock`, `fsync`, `ioctl FICLONE*`, `copy_file_range`, `clonefile`) | Kernel honours POSIX/Linux/Darwin semantics; `fsync` really persists | `crash_sim` fault injection, DST, WAL ordered-mode tests; Miri **cannot** run these |
| `mmap` backing | No other process truncates/mutates the file while mapped | Exclusive/shared per-OFD lock; `FileIo` mode exists as a zero-`mmap` fallback |
| Hardware (CPU AES/PMULL/CRC32C, SIMD) | Instructions are correct | Software fallbacks are tested; runtime feature detection |
| Crypto and compression crates (`aes-gcm`, `aes-gcm-siv`, `chacha20poly1305`, `argon2`, `blake2`, `zstd`/`zstd-sys`) | Correct, constant-time where claimed | Pinned in `Cargo.lock`; OIFS proves only how it *uses* them (nonce/AAD binding, size bounds) |
| FUSE kernel module / `mount_nfs` | Peer follows protocol | Frame parsers are panic-free (Kani) and bounds-checked |
| C/C++ callers of `include/oifs.h` | Honour documented pointer/length/lifetime contracts | Arc-pinned handles, UAF drop barriers, null/length checks at the FFI boundary |

### 4.3 `unsafe` inventory and checking status

Counts are textual occurrences of `unsafe` in the file (`rg -c unsafe src/`), so they include
`unsafe fn`, `unsafe impl`, blocks and comments; they are an audit-size indicator, not an exact
block count.

| File | `unsafe` | What it is | Checked by |
| :--- | ---: | :--- | :--- |
| `src/ffi.rs` | 260 | C ABI: raw pointer/slice construction, `Box`/`Arc` into/from raw | Null/length validation at each entry; **ASan + LSan (Linux) + UBSan** across Rust FFI & C11/C++17/C++20 suites (`scripts/sanitizer_check.sh`); not Miri (needs cdylib + C caller) |
| `src/filters.rs` | 36 | NEON/SSE2 kernels, raw-slice reinterpretation, `SyncSlots` | Miri (x86_64/SSE2 + scalar), property tests, Kani filter harnesses; **NEON kernels: tests only** |
| `src/fuse.rs` | 32 | `libc` `socketpair` / `SCM_RIGHTS` `CMSG_*`, `pre_exec`, `geteuid`/`sysconf` | Frame parser Kani + `dispatch_frame` tests + **TSan** (`fuse_test`); syscalls not Miri-able |
| `src/bin/oifs.rs` | 16 | CLI `libc` calls (`localtime_r`, daemonize pipe/`fcntl`/`dup`, `termios` password prompt) | CLI integration tests; outside the library TCB |
| `src/disk.rs` | 11 | `fcntl`/`flock` locking; `SyncSlots` (`UnsafeCell` slots written by disjoint indices) | Locking tests; **`SyncSlots` checked by Miri** (`disk::sync_slots_tests`, strict provenance + scoped & `par_for_index` tests) |
| `src/sync.rs` | 11 | `SendRwLock` (`UnsafeCell` + `Send`/`Sync` impls, guard transmute) | **Miri** + **TSan** + Shuttle + `rwlock_concurrency_test` |
| `src/disk/transfer.rs` | 10 | `fstat`, `ioctl`, `copy_file_range`, `fclonefileat` | Transfer tests incl. fallback tiers; syscalls not Miri-able |
| `src/io_engine.rs` | 9 | `from_raw_parts_mut`, `io_uring` submit, `mmap` | Extent-merge Kani; Linux CI for `io_uring`; mmap reads not Miri-able |
| `src/storage.rs` | 8 | `mmap`/`munmap`, `preadv`, `Arc::new_zeroed` | Storage tests + `crash_sim`; Miri cannot run `mmap` |
| `src/shared_lock.rs` | 9 | `libc` `fcntl` byte-range locks (`F_OFD_SETLK` / `F_SETLK`), `fstatfs` FS detection | `shared_volume_test` + `shared_pool_test` + **TSan** + 4 Kani proofs; syscalls not Miri-able |
| `src/zstd_pool.rs` | 7 | Type-erased task pointer (`TaskPtr`) for the scoped worker pool | **Miri** (`par_for_index` tests) + **TSan** (`zstd_context_pool_test`) + Kani wake-up liveness |
| `src/ipc.rs` | 5 | `geteuid`, `getpeereid`/peer credentials, `poll` | IPC frame tests; syscalls |
| `src/disk/chunked.rs` | 4 | Disjoint `from_raw_parts_mut` into a shared output buffer for parallel chunk decode | Seekable concurrency tests; Kani chunk-offset proofs; **Miri gap** (needs Zstd FFI) |
| `src/journal.rs` | 4 | `crc32c_update_{aarch64,sse42}` intrinsics | **Miri** (x86_64) + known-vector test; aarch64 path tests only |
| `src/nfs.rs`, `src/columnar.rs`, `src/disk/batch.rs` | 2 / 1 / 1 | `geteuid`/`poll` (nfs); raw-slice parallel writes (columnar, batch) | Module tests; `columnar`/`batch` involve Zstd FFI (**Miri gap**) |

### 4.4 Known gaps

1. **aarch64 NEON filter and CRC kernels** cannot be executed by Miri (`llvm.aarch64.neon.*`
   is unsupported). They are covered by native tests and by the scalar/SSE2 equivalents that
   Miri does check, but not by UB detection on aarch64 itself.
2. **Raw-pointer parallel decode in `disk/chunked.rs`, `columnar.rs`, `disk/batch.rs`** depends on
   the Zstd C library, which Miri cannot run. A future change could abstract the codec behind a
   trait so these paths can be driven with a stub codec under Miri.
3. **`src/ffi.rs` (260 occurrences)** is now covered by ASan + LSan (Linux CI) + UBSan through the
   Rust FFI and C11/C++17/C++20 test binaries (`scripts/sanitizer_check.sh`), though not by Miri.
4. **Syscall-level behaviour** (locks, `mmap`, `fsync`) is in the TCB (4.2).

### 4.5 Reproducing

```bash
# Fast Kani contract & core invariant subset (also run in `.github/workflows/rust.yml`)
./scripts/kani_fast_check.sh fast
./scripts/kani_fast_check.sh contracts-only
./scripts/kani_fast_check.sh contracts-all

# All Kani contracts and bounded proofs (192 harnesses)
cargo kani --lib -j 8 --output-format=terse

# Unbounded Verus proofs (also run in `.github/workflows/rust.yml`;
# locally needs Verus installed under ~/.local/opt/verus or VERUS_BIN)
./scripts/verus_check.sh
cargo test -p oifs-verified-bitmap -p oifs-verified-sst -p oifs-verified-journal -p oifs-verified-extents -p oifs-verified-lock

# TLA+ protocol model checks (also run in `.github/workflows/rust.yml`;
# locally needs Java + tla2tools.jar)
./scripts/tla_check.sh

# Sanitizers (also run in `.github/workflows/rust.yml`;
# needs nightly + `rust-src` for `tsan`)
./scripts/sanitizer_check.sh asan
./scripts/sanitizer_check.sh cpp-asan
./scripts/sanitizer_check.sh tsan

# UB checks (installs nothing; needs `rustup component add miri`)
./scripts/miri_check.sh
MIRI_TARGET=x86_64-unknown-linux-gnu ./scripts/miri_check.sh   # on a Linux host
```

> Miri on an Apple-silicon host must use an x86_64 target (default in the script) so the
> SSE2 kernels are interpretable; the first run builds a Miri sysroot and needs network access.
