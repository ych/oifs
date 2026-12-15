---
type: "Reference"
title: "Integration Testing"
description: "Documents end-to-end integration tests for OIFS: FUSE live mount, NFS live mount, FFI C/C++ interop, multi-process IPC security, async/FFI, and cross-image operations."
tags: ["integration-testing", "fuse", "nfs", "ffi", "ipc", "async", "testing"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-e0c73e47d42a2fa215e6ce2a
    resource: repo://tests/backward_compatibility_test.rs
  - id: openwiki-source-c7b570b88a7253380c45b32b
    resource: repo://tests/cli_concurrent_process_test.rs
  - id: openwiki-source-47988a98cde0cc94b958f663
    resource: repo://tests/cpp_api_test.rs
  - id: openwiki-source-eef8257b6cec597b28315ce1
    resource: repo://tests/encryption_test.rs
  - id: openwiki-source-bbb9785c826d2923a01e6e09
    resource: repo://tests/ffi_c_cpp_test.rs
  - id: openwiki-source-7fe669ead60779a7c563d1ad
    resource: repo://tests/ffi_extended_test.rs
  - id: openwiki-source-ca0472ea7f5780d5442c7c15
    resource: repo://tests/format_migration_test.rs
  - id: openwiki-source-8f155826ca43aa661bad202e
    resource: repo://tests/fuse_live_mount_test.rs
  - id: openwiki-source-0b8862607b7dc9346dfa4a03
    resource: repo://tests/large_image_bitmap_test.rs
  - id: openwiki-source-b0f9117e3c34930435de9b17
    resource: repo://tests/mcp_server_test.rs
  - id: openwiki-source-cb9a877a2a968da6a562a2e9
    resource: repo://tests/network_single_file_sync_test.rs
  - id: openwiki-source-55b6a85605e444554876b719
    resource: repo://tests/nfs_live_mount_test.rs
  - id: openwiki-source-2debce5c958aa531a23e7cf0
    resource: repo://tests/protocol_ffi_stability_regressions_test.rs
  - id: openwiki-source-062b39959ca0fdbd6e68e96b
    resource: repo://tests/read_only_mode_test.rs
  - id: openwiki-source-56a94f4f108fa17aad65e17d
    resource: repo://tests/resize_vacuum_autogrow_test.rs
  - id: openwiki-source-403ff6f20e4743988c888cbe
    resource: repo://tests/seekable_chunked_test.rs
  - id: openwiki-source-22317959343cdea93ba97182
    resource: repo://tests/session_edge_cases_test.rs
  - id: openwiki-source-b5b5312a7c6e6c03463068e6
    resource: repo://tests/signal_storm_test.rs
  - id: openwiki-source-7e83af15c06c419dab8a9232
    resource: repo://tests/transfer_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

# Integration Testing

This guide describes the end-to-end integration tests that validate the OIFS file system's behavior across process boundaries, network transports, language bindings, and on-disk format transitions. These tests exercise the system as a whole, ensuring components work together correctly under realistic multi-process, multi-language, and multi-version conditions.

## Test Suite Overview

| Test File | Category | Focus Area |
|-----------|----------|------------|
| `tests/ffi_c_cpp_test.rs` | FFI/C++ Interop | Native C (C11) and C++ (C++17/20) compiler integration against `liboifs` |
| `tests/ffi_extended_test.rs` | FFI Extended | Batch API, encryption ciphers, auto-grow, resize, vacuum, zstd dictionary via FFI |
| `tests/ffi_version_test.rs` | FFI Version | Version handshake policy (`OIFS_CHECK_VERSION`, `oifs_check_version`) |
| `tests/cpp_api_test.rs` | C++ API | Modern C++17/20 `include/oifs.hpp` API: `PinnableSlice`, `ReadSession`, async futures |
| `tests/fuse_live_mount_test.rs` | FUSE Live Mount | Real kernel FUSE mount (macFUSE/Linux) with POSIX lifecycle, read-only, encryption, benchmarks |
| `tests/nfs_live_mount_test.rs` | NFS Live Mount | OS `mount_nfs` against pure-Rust NFSv3 server (zero kext/third-party drivers) |
| `tests/ipc_security_test.rs` | IPC Security | Challenge-response authentication, socket/secret permissions, bounds on unauthenticated peers |
| `tests/async_and_ffi_test.rs` | Async & FFI | Zero-copy mmap slices, async read fast/slow paths, group commit, C FFI session lifecycle, UAF safety |
| `tests/cli_concurrent_process_test.rs` | Multi-Process CLI | Concurrent `oifs` CLI processes using Local IPC (Unix Domain Sockets) |
| `tests/nfs_test.rs` | NFS Protocol | ONC RPC v2, XDR, MOUNT v3, all 18 NFSv3 procedures, pagination, fuzzing |
| `tests/session_edge_cases_test.rs` | Session Edge Cases | IPC boundary conditions, corrupted rendezvous self-healing, high concurrency, remote fsck/defrag, mode interleaving |
| `tests/mcp_server_test.rs` | MCP Server | JSON-RPC over stdio, tool schemas, initialize/tools_list, hostile name escaping |
| `tests/network_single_file_sync_test.rs` | Network Mode | Multi-node concurrent slice writes to single file via `OifsSession::open_network` |
| `tests/backward_compatibility_test.rs` | Backward Compat | Opening pre-format-bump v1 images (bincode inodes, no format_version) |
| `tests/format_migration_test.rs` | Format Migration | Synthesized v1 → v2 inode format migration, detection, in-place upgrade, fsck |
| `tests/large_image_bitmap_test.rs` | Large Images | Multi-block data bitmaps beyond 128 MiB, allocator/fsck/defrag consistency |
| `tests/encryption_test.rs` | Encryption | AES-256-GCM v3 / XChaCha20-Poly1305, password-based key derivation, wrong-password rejection |
| `tests/encrypted_context_binding_test.rs` | Encryption Context | AEAD context binding: inode, offset, generation bind ciphertext to its file |
| `tests/resize_vacuum_autogrow_test.rs` | Resize/Vacuum/Autogrow | In-place grow/shrink, copy-on-write fallback, vacuum with headroom, auto-grow policies |
| `tests/transfer_test.rs` | Transfer/Splice | Whole-image CoW clone, 3-tier cross-image transfer, sub-range splice/move |
| `tests/seekable_chunked_test.rs` | Seekable Chunked | 64 KiB chunked compression, `read_at` across chunk boundaries, flag propagation |
| `tests/session_and_cache_test.rs` | Session & Cache | `create_file_with_data` matrix, filter configs, durability modes, storage modes |
| `tests/signal_storm_test.rs` | Signal Storm | High-frequency POSIX signals without `SA_RESTART`, `EINTR` resilience on syscalls |
| `tests/read_only_mode_test.rs` | Read-Only Mode | `F_RDLCK`, `PROT_READ`, 0444 images, encrypted read-only, mutation gate rejection |
| `tests/protocol_ffi_stability_regressions_test.rs` | Protocol/FFI Stability | IPC pre-auth frame limits, NFS record parsing, FUSE error mapping, superblock checks |

---

## FFI C/C++ Interop

**File**: `tests/ffi_c_cpp_test.rs`

**Purpose**: Validates that `include/oifs.h` compiles cleanly under strict warnings (`-Wall -Wextra -Wpedantic -Werror`) in both C11 and C++17, and that the full lifecycle works end-to-end through the dynamic library. Also tests C++20 modern features.

### Compilation & Test Harness

The test dynamically locates `liboifs.{so,dylib,dll}` in `target/debug` or `target/release`, builds it with `cargo build --lib` if missing, and selects `clang`/`gcc` or `clang++`/`g++` from PATH. Compiler detection falls back gracefully (test is skipped if no compiler found).

Platform-specific library load paths are set at execution time:
- macOS: `DYLD_LIBRARY_PATH`
- Linux/others: `LD_LIBRARY_PATH`
- Windows: `PATH`

### Test: `test_native_c_e2e` (C11)

**C Workflow Verified**:

1. **Version handshake**: `OIFS_CHECK_VERSION()` macro and `oifs_version_*` functions (major=1, minor=10, patch=0, string="1.10.0").
2. **Loaded library path**: `oifs_loaded_path()` returns non-empty absolute path to the dynamic library.
3. **I/O backend API**: `oifs_get_io_backend`, `oifs_set_io_backend` roundtrip (Mmap ↔ Pread).
4. **Directory & file CRUD**: `oifs_mkdir`, `oifs_create_file`, `oifs_write_file`, `oifs_read_file`.
5. **Offset reads**: `oifs_read_at` for chunked access (e.g., offset 5, read 4 bytes).
6. **Directory listing callback**: `oifs_ls` with user context struct (`struct ListContext { int file_count; uint64_t total_bytes; }`).
7. **File deletion & error diagnostics**: `oifs_delete_file`, `oifs_last_error`.
8. **Encrypted image workflow**: `oifs_open_with_password`, read with good/bad passwords (wrong password causes read to return -1 / handle to be NULL at mount).
9. **Session handle reuse**: `oifs_get_or_open` shares underlying `DiskManager`.

### Test: `test_native_cpp_e2e` (C++17)

**Modern C++ Features Verified**:

1. **RAII smart pointer**: `std::unique_ptr<OIFSHandle, OIFSDeleter>` with custom deleter calling `oifs_close`.
2. **`std::vector<uint8_t>` I/O buffer integration**: Write and read-back into vectors.
3. **Lambda callback capture**: `oifs_ls` with C++ lambda capturing `std::vector<DirEntry>` by reference.
4. **Multi-threaded concurrency**: 8 `std::thread` workers, each performing 10 write+read cycles (80 files total), all sharing the same `OIFSHandle*`. Verifies final `oifs_ls` returns ≥81 entries.

### Test: `test_native_cpp20_e2e` (C++20)

**Additional C++20 Features Verified** (compiled with `-std=c++20` when supported):

1. **`std::span<const uint8_t>` / `std::span<uint8_t>`** for zero-copy buffer views; compile-time `ContiguousByteRange` concept validates compatibility.
2. **Designated initializers**: `Stats stats{.count = 0, .total_bytes = 0}` in callback context.
3. **`std::jthread`** (when `__cpp_lib_jthread` available): Automatic RAII join on scope exit for 6 worker threads.
4. Same concurrency model as C++17 test.

### Version Compatibility Policy

The `OIFS_CHECK_VERSION()` macro and `oifs_check_version()` implement a **"block older, allow newer"** policy:

- **OK (0)**: Exact version match — clean proceed.
- **WARN (1)**: Loaded library is newer than header — allowed, warning emitted.
- **ERR (-1)**: Loaded library is older than header — blocked, abort.

This is exercised in `tests/ffi_version_test.rs` which checks exact, older-minor, older-major, and older-patch scenarios.

---

## FFI Extended Test

**File**: `tests/ffi_extended_test.rs`

**Purpose**: Exercises additional FFI APIs not covered by the C/C++ compiler tests: batch operations, encryption cipher selection, auto-grow configuration, resize/vacuum, zstd dictionary registration.

**Verified APIs**:
- `oifs_batch_begin`, `oifs_batch_create_file_with_data`, `oifs_batch_mkdir`, `oifs_batch_rename`, `oifs_batch_delete`, `oifs_batch_commit`, `oifs_batch_free`
- `oifs_open_with_cipher` with `OIFS_CIPHER_AES256_GCM`, `OIFS_CIPHER_XCHACHA20_POLY1305`, `OIFS_CIPHER_DEFAULT`
- `oifs_set_auto_grow` / `oifs_get_auto_grow` with `OIFSAutoGrowConfig`
- `oifs_grow` / `oifs_resize` with `OIFS_RESIZE_METHOD_IN_PLACE`
- `oifs_vacuum` with `OIFSVacuumOptions` / `OIFSVacuumStats`
- `oifs_register_zstd_dict`, `oifs_registered_zstd_dict_ids`, `oifs_set_default_zstd_dict`, `oifs_clear_zstd_dicts`, `oifs_train_zstd_dict`, `oifs_train_zstd_dict_from_dir`
- `oifs_write_file_with_policy` with `OIFS_WRITE_POLICY_RAW`, `OIFS_WRITE_POLICY_SEEKABLE_64K`, `OIFS_WRITE_POLICY_DEFAULT`
- `oifs_read_at_batch` for vectored I/O

**Key behaviors verified**:
- **Batch atomicity**: Mixed create/mkdir/rename/delete operations commit atomically; double-commit fails cleanly; invalid operation in batch rolls back entire transaction.
- **Auto-grow**: Enabled with `growth_factor=1.5`, `min_increment=2 MiB`, `max_size=16 MiB`; triggered on write past EOF.
- **Resize**: In-place grow within bitmap boundary; shrink with copy-on-write fallback when data exists beyond target.
- **Vacuum**: Compacts sparse images with `min_headroom_bytes`, `headroom_percent`, `min_image_bytes`, `allow_relayout` options.
- **Zstd dictionary**: Training from sample slices and from directory corpus; registration, default selection, unregistration, clearing.
- **Write policies**: Raw (no compression), Seekable 64K (chunked), Default (auto).
- **Read-only gate**: All mutating operations fail with error on read-only handles.

---

## C++ API Test (`include/oifs.hpp`)

**File**: `tests/cpp_api_test.rs`

**Purpose**: Validates the modern C++17/20 header-only API (`include/oifs.hpp`) compiles and runs under both `-std=c++17` and `-std=c++20`.

**Key Capabilities Tested**:

1. **`oifs::PinnableSlice` true zero-copy** on `StorageMode::Mmap` (`slice.is_pinned() == true`, pointer stability across repeated reads, zero memcpy) and automatic 1-copy fallback (`slice.is_pinned() == false`) on `StorageMode::FileIo`, compressed (`Stream` / `Seekable64K`), and encrypted files.
2. **Out-of-order destruction safety**: destroying `oifs::ReadSession` before `oifs::FileReadHandle` and before a pinned `oifs::PinnableSlice` without use-after-free.
3. **Scatter-gather & async**: `read_at_batch`, `oifs::AsyncFuture` (inline fast-path & cold path for `read_at_async`, `create_file_with_data_async` Group Commit, `write_file_async`, `flush_async`, early destruction drop-barrier UAF safety), C++ template lambda callback helpers (`read_at_async_cb`, `create_file_with_data_async_cb`).
4. **Read-Only Mode**: `F_RDLCK`, `PROT_READ`, 0444 images, encrypted read-only, exhaustive mutation gate (`create_file`, `mkdir`, `write_file`, `delete_file`, `rename`, `truncate`, `set_auto_grow` all return `oifs::Error`).
5. **RAII move semantics**: move-construction/assignment of `FileReadHandle`, `ReadSession`, `PinnableSlice` reuse across pinned and fallback reads.
6. **Boundary/error cases**: 0-byte, exact-EOF, past-EOF, misaligned `as_span`, wrong password, `truncate_file`, `mkdir`, `delete_file`, `ls`.
7. **Multi-process × multi-thread stress**: 4 OS child processes × 4 threads (16 threads total) concurrent `open_read_only` (`F_RDLCK`) across Mmap/FileIo on plain + encrypted journaled images; RW `F_WRLCK` contention fails with `oifs::Error` while `F_RDLCK` held. 4 reader + 4 writer threads (sync + Async Group Commit under `DurabilityMode::Strict` + callback creates) concurrently on Mmap+WAL and FileIo+WAL, verified after read-only reopen.
8. **Micro-benchmark**: Legacy C `oifs_read_at` vs C++ `FileReadHandle::read_at` vs C++ zero-copy `PinnableSlice`.

---

## FUSE Live Mount

**File**: `tests/fuse_live_mount_test.rs`

**Purpose**: Mounts real OIFS `.img` files onto temporary mountpoints through the host OS kernel FUSE stack (`macFUSE` on macOS, `fusermount3`/FUSE on Linux) and exercises genuine POSIX syscalls via `std::fs`.

**Marked `#[ignore]`** so headless CI environments without FUSE remain green. Run explicitly:
```bash
cargo test --release --test fuse_live_mount_test -- --ignored --nocapture --test-threads=1
```

**Requirements**: macFUSE/osxfuse on macOS, `/dev/fuse` on Linux.

**Key Tests**:
- `test_live_fuse_mount_full_posix_lifecycle_and_benchmarks`: Create, write, read, append, seek-write, truncate, mkdir, readdir, rename, unlink, stat, chmod, chown, utimens, xattr, sync, readlink, symlink, hardlink, mmap coherence, 100-thread concurrent mixed workload.
- `test_live_fuse_read_only_mount_immutability`: `--read-only` mount rejects all mutations at kernel level (`EROFS`/`EPERM`).
- `test_live_fuse_encrypted_image_mount`: AES-256-GCM encrypted image mounts and serves decrypted data.
- `test_live_fuse_concurrent_readers_writers`: Stress test with multiple threads.

**RAII Guard**: `LiveMountGuard` spawns mount on background thread, waits for `st_dev` change to confirm kernel mount active, guarantees unmount + thread join on `Drop` even if test panics.

---

## NFS Live Mount

**File**: `tests/nfs_live_mount_test.rs`

**Purpose**: Live OS kernel `mount_nfs` end-to-end tests for OIFS pure-Rust local NFSv3 server. Zero third-party drivers / zero kext / zero reboot required on macOS.

**Marked `#[ignore]`** for CI runners without mount privileges.

**Key Test**: `test_live_nfs_mount_full_posix_lifecycle_and_fsck`:
- Post-mount MNT probe on loopback port fails with `MNT3ERR_ACCES` once sealed.
- Full POSIX lifecycle: create, write, read, append, seek-write, truncate.
- Readdir with `stat` on each entry.
- NFSv3 `READDIRPLUS` returns attributes with entries.
- `fsck` on mounted image (via server) reports clean.
- Unmount + server stop cleans up.

**Server**: `OifsNfsServer::bind` with `NfsMountOptions` (`read_only`, `require_auth_sys`). `mount_os_nfs` helper invokes platform `mount_nfs` (macOS `mount -t nfs`, Linux `mount -t nfs -o vers=3`).

---

## MCP Server Test

**File**: `tests/mcp_server_test.rs`

**Purpose**: Validates the `oifs_mcp` binary (Model Context Protocol server) implementing JSON-RPC 2.0 over stdio with tool schema advertisement.

### Verified Behaviors

1. **CLI Help & Arguments**: `--help` output lists all flags (`--size`, `--journal`, `--no-mmap`, `--read-only`, `--auto-grow`, `--dict`). Invalid `--size` values rejected.

2. **MCP Initialize & Tools List** (`test_mcp_stdio_initialize_and_tools_list`):
   - JSON-RPC 2.0 `initialize` with `protocolVersion: "2024-11-05"`.
   - Server responds with capabilities including `tools` list.
   - `notifications/initialized` notification acknowledged.
   - `tools/list` returns advertised tool schemas.

3. **Hostile Name JSON Escaping** (`test_mcp_tool_response_escapes_hostile_names`):
   - File names containing quotes (`"`), backslashes (`\`), and control characters.
   - Every server output line must parse as valid JSON.
   - Nested tool payload JSON (inside `result.content[0].text`) must also parse as valid JSON.
   - Test creates file `inject\"},\"evil\":1,\"x.json` and verifies listing embeds it correctly escaped.

4. **Batch Operations & Advanced Tools** (`test_mcp_v161_tools_batch_resize_vacuum_dict_and_read_only`):
   - `write_batch` atomic rollback: first failing op rolls back entire batch.
   - `rename_path`, `stat_path`, `configure_auto_grow`, `resize_image` (grow_only).
   - `train_zstd_dict` from corpus dir with activation.
   - `load_zstd_dict`, `set_default_zstd_dict`.
   - `vacuum_image` with headroom parameters.
   - `verify_integrity` returns `is_clean`, `corrupted_inodes`.
   - `status` exposes read_only, encrypted, encryption_version, cipher, auto_grow_enabled, default_zstd_dict_id.
   - `--read-only --auto-grow` fails at CLI validation.
   - Read-only session: reads succeed, mutations return `{"ok": false, ...}`.

5. **Pagination & Anti-Token Drain** (`test_mcp_anti_token_drain_pagination_read_and_list`):
   - `read_file` default cap trims at valid UTF-8 codepoint boundary, provides `offset=` continuation hint.
   - Explicit `offset` + `max_bytes` returns exact slice without synthetic footer.
   - `list_dir` with `offset`/`limit` returns paginated JSONL + footer (`has_more`, `returned`, `total_entries`, `next_offset`).

---

## Encryption Test

**File**: `tests/encryption_test.rs`

**Coverage**:
- AES-256-GCM v3 (default) and XChaCha20-Poly1305 cipher selection (`--cipher` CLI flag or `create_encrypted_with_cipher`).
- Password-based key derivation with per-image salt and per-inode nonce.
- `create_encrypted` → superblock `encrypted=true`, non-zero salt, correct version.
- Write/read roundtrip with compression modes.
- Wrong password fails at mount with `DiskManagerError::DecryptionFailed` (header MAC verification rejects immediately).
- Reopen with correct password succeeds, data decrypts correctly.
- Inode `encrypted` flag and non-zero `encryption_nonce` set.
- Partial writes to encrypted files maintain integrity.
- Superblock header MAC blocks version downgrade and tampering: flipping `encryption_version` with intact header MAC causes immediate `DecryptionFailed` on both RW and RO mount.
- CLI `--cipher xchacha20-poly1305` creates v2 image; default `--encrypt` chooses aes256-gcm (v3).

**Context Binding** (in `tests/encrypted_context_binding_test.rs`):
- AEAD binds ciphertext to its inode via associated data including inode number, offset, and generation.
- Swapping two encrypted files' ciphertext blocks is detected because AEAD authentication fails when ciphertext moves to a different inode.
- Plaintext never appears on raw disk image.

---

## Resize / Vacuum / Autogrow Test

**File**: `tests/resize_vacuum_autogrow_test.rs`

**Coverage**:
- **In-place grow/shrink matrix**: Across `StorageMode::Mmap`/`FileIo`, journaled/non-journaled, encrypted/plain.
- Grow within same 128 MiB bitmap boundary → `ResizeMethod::InPlace` O(1).
- Shrink after deleting tail data → `InPlace` when no data beyond new size.
- **Copy-on-write fallback**: When data exists beyond shrink target, data is copied to lower blocks before truncate (`ResizeMethod::CopyOnWrite`).
- **Vacuum**: `VacuumOptions` with `min_headroom_bytes`, `headroom_percent`, `min_image_bytes`. Compacts sparse images, returns `VacuumStats` (`bytes_before`, `bytes_after`, `blocks_freed`, `method`).
- **Autogrow**: `AutoGrowConfig` with `enabled`, `max_size_bytes`, `grow_increment_percent`, `headroom_percent`. Triggered on write past EOF, respects `max_size_bytes`.
- **Zstd dictionary training**: `train_dictionary` from corpus samples, saved to file, loaded and activated via `load_zstd_dict`/`set_default_zstd_dict`.

---

## Transfer / Splice Test

**File**: `tests/transfer_test.rs`

**Coverage**:
- **Whole-image CoW clone** (`clone_image`): `CloneMethod::Reflink` (Linux `FICLONE`, macOS `clonefile`), `CloneMethod::Copy` fallback.
- **3-tier cross-image fast file transfer** (`transfer_file_to`):
  1. Reflink whole file (preserves chunk table).
  2. Reflink per-extent + sparse write for holes.
  3. Regular read/write copy.
  Returns `TransferMethod` enum + `bytes_copied`.
- **Sub-range splice/move** (`splice_range_to`):
  - `SpliceOptions` with `trim_mode` (`None`, `TrimSource`, `TrimDest`, `TrimBoth`).
  - Logical run planning with `plan_splice_partition` (coalesces contiguous logical blocks).
  - Chunk table rebase with `rebase_chunk_entry`, `shift_table_collapse`.
  - Zero-copy on reflink-supported devices, copy fallback otherwise.
- **Helper unit tests**: `should_use_raw_fast_path`, `classify_reflink_errno` + device pair cache, `combine_transfer_tier` lattice, `canonical_file_id`, `can_splice_fast_path`, `coalesce_logical_runs`, `push_logical_block_run`, `punch_table_slot`, `slot_reads_as_zero`.

---

## Seekable Chunked Test

**File**: `tests/seekable_chunked_test.rs`

**Coverage**:
- 64 KiB chunk size (`CHUNK_SIZE_64K`) with `CompressionMode::Seekable { chunk_size, level }`.
- `INODE_FLAG_SEEKABLE_64K` flag propagated on inode.
- Compressed size < uncompressed size verified.
- `read_at` across chunk boundaries: chunk 0 head, cross boundary (offset 65530, len 20), chunk 2 start.
- Multi-threaded concurrent writes with seekable compression (8 threads, 8 KiB each).
- Defrag with `DefragMode::SeekableRecompress` preserves seekable flag and reduces compressed size.
- Compatibility with encryption (AES-256-GCM + seekable).
- FFI API `oifs_write_file_with_policy` with `OIFS_WRITE_POLICY_SEEKABLE_64K` and `oifs_read_at`.

---

## Session & Cache Test

**File**: `tests/session_and_cache_test.rs`

**Coverage**:
- `create_file_with_data` matrix: empty, sub-block, exact 4 KiB, 4 KiB+1, exact 8 KiB, 128 KiB.
- Duplicate filename → `AlreadyExists` error without overwriting.
- Compression modes: `Always` (zstd), `Auto`, `Seekable`, `Never`.
- Filter configs: delta + shuffle (typesize 4), bitshuffle.
- Durability modes: `Lazy`, `Strict` (WAL + group commit).
- Storage modes: `Mmap`, `FileIo`.
- Journaled vs non-journaled combinations.

---

## Session Edge Cases Test

**File**: `tests/session_edge_cases_test.rs`

**Coverage**:
- **Empty/zero-byte files across IPC**: Create, read, write empty slice, verify via master.
- **Deep nested directory tree**: 5-level hierarchy (`lvl1/lvl2/lvl3/lvl4/lvl5`) with file at leaf, path resolution across IPC.
- **Corrupted rendezvous self-healing**: Malformed `~/.oifs/rendezvous` file triggers fresh master election.
- **High concurrency**: 32 threads concurrent operations on shared session.
- **Remote fsck/defrag**: Client triggers server-side `fsck` and `defrag` via IPC.
- **Mode interleaving**: Mixed read-only and read-write sessions on same image.

---

## Signal Storm Test

**File**: `tests/signal_storm_test.rs`

**Purpose**: High-frequency POSIX signal storm & `EINTR` resilience. Simulates OIFS inside a host process subject to frequent asynchronous signals (`SIGALRM`, `SIGPROF`, `SIGVTALRM`, `SIGUSR1`, `SIGUSR2`) installed **without** `SA_RESTART`, so interruptible kernel syscalls (`poll`, `accept`, `connect`, `msync`, `fdatasync`, `fsync`, `fcntl`, `fstat`, `recvmsg`, `sendmsg`, `pread`, `pwrite`, `clonefile`/`FICLONE`, `copy_file_range`) actually observe `EINTR`.

**Mechanism**:
- Process-wide serialization lock for signal dispositions and `setitimer` timers.
- Interval timers (`ITIMER_REAL`, `ITIMER_PROF`, `ITIMER_VIRTUAL`) + background thread firing `SIGUSR1`/`SIGUSR2`.
- RAII harness installs non-restarting handlers (`sa_flags = 0`).
- Tests cover: FUSE mount/unmount under storm, NFS server under storm, IPC client/server under storm, disk I/O (mmap, file_io, journaled) under storm, transfer/splice under storm.

---

## Read-Only Mode Test

**File**: `tests/read_only_mode_test.rs`

**Coverage**:
- **File permission 0444**: `open_read_only` succeeds, mutations rejected.
- **`F_RDLCK` advisory lock**: Read-only open acquires shared lock; concurrent RW open (`F_WRLCK`) fails with `Error`.
- **`PROT_READ` mmap**: Mmap storage with read-only mapping.
- **Encrypted read-only**: Password-protected image opened read-only.
- **Exhaustive mutation gate**: `create_file`, `mkdir`, `write_file`, `delete_file`, `rename`, `truncate_file`, `set_auto_grow`, `resize`, `vacuum`, `train_zstd_dict`, `load_zstd_dict`, `set_default_zstd_dict`, `clear_zstd_dicts` all return `DiskManagerError::ReadOnly` / `oifs::Error`.
- **CLI `--read-only`**: `oifs` CLI and `oifs_mcp` enforce read-only at process level.
- **Durability mode**: Read-only forces `DurabilityMode::Lazy` (no WAL writes).
- **Image byte-for-byte immutability**: After dropping read-only `DiskManager`, image on disk is 100% identical to before.
- **Dirty WAL rejection**: Read-only mount refuses images with unrecovered journal transactions without modifying a single byte; RW recovery then allows RO mount.

**Multi-process lock matrix**: Parent holds `F_RDLCK` while child processes also hold `F_RDLCK` (Mmap + FileIo); writer attempting `F_WRLCK` fails with `Locking`; writer holding `F_WRLCK` blocks readers' `F_RDLCK`; release restores access.

---

## Protocol / FFI Stability Regressions

**File**: `tests/protocol_ffi_stability_regressions_test.rs`

**Coverage**:
- **IPC pre-auth frame limit**: `PRE_AUTH_MAX_FRAME_BYTES` rejects oversized frames before allocation (`InvalidData` error).
- **NFS RPC record parsing**: Rejects zero-length non-final fragments and >64 fragments (`InvalidData`).
- **FUSE error mapping**: `disk_error_to_errno` maps `DiskManagerError` variants to correct `errno` (`EISDIR`, `ENOENT`, `EINVAL`, `EPERM`, `EROFS`, `ENOSPC`, `EIO`).
- **macOS RENAME2 flags**: `FUSE_RENAME_NOREPLACE`, `FUSE_RENAME2`, `MACOS_RENAME_EXCL` constants.
- **SuperBlock validation**: CRC check, format version bounds, root inode validity.

---

## Test Fixtures & Helpers

### Image Builders

- `tempfile::TempDir` / `tempfile::tempdir()`: Creates temporary directories for test images.
- `DiskManager::open_with_options(path, size, password, journaled, storage_mode)`: Opens or creates images with specific configuration.
- `DiskManager::create_encrypted(path, size, password)`: Creates encrypted image with AES-256-GCM v3.
- `DiskManager::create_encrypted_with_cipher(path, size, password, journaled, storage_mode, cipher)`: Creates image with specific cipher (AES-256-GCM v3 or XChaCha20-Poly1305 v2).
- `DiskManager::open_read_only(path)` / `open_read_only_with_password(path, password)`: Opens read-only with `F_RDLCK`.

### Mount Helpers

- **FUSE**: `LiveMountGuard` RAII wrapper in `tests/fuse_live_mount_test.rs` — spawns `oifs mount` subprocess, waits for `st_dev` change to confirm kernel mount, guarantees unmount on `Drop`.
- **NFS**: `mount_os_nfs(port, mountpoint, read_only)` in `tests/nfs_live_mount_test.rs` — invokes platform `mount_nfs` (macOS: `mount -t nfs localhost:/ /mnt`, Linux: `mount -t nfs -o vers=3 localhost:/ /mnt`).
- **MCP**: `send_mcp_requests(args, requests)` in `tests/mcp_server_test.rs` — spawns `oifs_mcp` subprocess, sends JSON-RPC lines over stdin, reads stdout line-by-line, parses each as JSON.

### Concurrency Patterns

- **Cross-process**: `std::process::Command` spawning `oifs` CLI or `oifs_mcp` with temp image paths.
- **In-process threads**: `std::thread` / `std::jthread` sharing `DiskManager` or `OIFSHandle*` (FFI) or `oifs::FileSystem` (C++).
- **Signal storm**: `nix::sys::signal` handlers without `SA_RESTART` + `setitimer` interval timers.

### Verification Utilities

- `verify_integrity()`: Returns `IntegrityReport { is_clean, corrupted_inodes, ... }`.
- `analyze_fragmentation()`: Returns `FragmentationReport { used_blocks, free_blocks, fragmentation_ratio, ... }`.
- `fsck(path)`: Full filesystem consistency check.
- `oifs::disk::DiskManager::train_zstd_dict(samples, max_dict_bytes)`: Trains dictionary from sample slices.
