---
type: "Reference"
title: "Integration Testing"
description: "Documents end-to-end integration tests for OIFS: format migration (v1→v2), encryption round-trips, columnar storage, FUSE mount operations, NFS v3 server interoperability, and cross-image transfer/clone verification."
tags: ["integration-testing", "format-migration", "encryption", "columnar", "fuse", "nfs", "transfer", "testing"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
---

# Integration Testing

This guide describes the end-to-end integration tests that validate OIFS behavior across on-disk format transitions, encryption boundaries, columnar storage, FUSE kernel mounts, NFS v3 network protocol, and cross-image transfer operations. These tests exercise the system as a whole, ensuring components work together correctly under realistic multi-process, multi-language, and multi-version conditions.

## Test Suite Overview

| Test File | Category | Focus Area |
|-----------|----------|------------|
| `tests/format_migration_test.rs` | Format Migration | Synthesized v1 → v2 inode format migration, detection, in-place upgrade, fsck |
| `tests/encryption_test.rs` | Encryption | AES-256-GCM v3 / XChaCha20-Poly1305, password-based key derivation, wrong-password rejection, context binding |
| `tests/encrypted_context_binding_test.rs` | Encryption Context | AEAD context binding: inode, offset, generation bind ciphertext to its file |
| `tests/columnar_test.rs` | Columnar Storage | Multi-row-group EDA waveform datasets, Delta/Shuffle/BitShuffle filters, zone-map pruning, late materialization |
| `tests/fuse_test.rs` | FUSE Mount | Real kernel FUSE ABI v7.28 (Linux/macOS dual layouts), POSIX lifecycle, read-only, encryption, 1000-file FD reuse, READDIR pagination |
| `tests/nfs_test.rs` | NFS v3 Server | Pure-Rust ONC RPC v2, XDR, MOUNT v3, all 18 NFSv3 procedures, pagination >220 entries, read-only immutability, stale handles |
| `tests/transfer_test.rs` | Transfer/Splice | Whole-image CoW clone, 3-tier cross-image transfer (reflink → copy_file_range → raw block copy), sub-range splice/move with punch-hole/collapse |

---

## Format Migration Tests

**File**: `tests/format_migration_test.rs`

### Purpose

Validates the v1 → v2 inode on-disk format migration path. The v1 format (pre-`format_version` superblock field) stores inodes as packed `bincode` records. The v2 format uses fixed-layout records with explicit `record_version` and generation fields. These tests synthesize genuine v1 images by rewriting v2 images (via `downgrade_to_v1` helper), then assert that:

- v1 images are detected via `is_legacy_inode_format()`
- Mutations persist correctly across reopen in v1 layout
- v1 images pass `fsck` (integrity verification)
- Migration is explicit (not automatic): v1 images stay v1 unless migrated by user tool
- Interrupted migration leaves a readable mixed-format image that can resume

### Key Test Cases

| Test | Description |
|------|-------------|
| `test_v1_image_is_detected_and_stays_usable` | Opens downgraded image, verifies legacy detection, reads/writes stay in v1 |
| `test_v1_image_survives_reopen` | Mutates v1 image, drops handle, reopens — all changes persist in v1 layout |
| `test_v1_image_passes_fsck` | `verify_integrity()` returns clean on v1 image |
| `test_v1_records_are_not_readable_as_v2` | Guards decoder selection: v1 record decoded as v2 must not silently produce correct values |
| `test_v2_records_carry_version_and_zeroed_reserved_space` | Verifies v2 on-disk record version stamp and reserved zero padding |
| `test_migration_upgrades_v1_image_in_place` | Calls `migrate()`, verifies `from_version=legacy`, `to_version=fixed`, inodes rewritten, fsck clean after remount |
| `test_migration_is_idempotent` | Second `migrate()` call returns `already_current=true`, zero inodes rewritten |
| `test_migration_on_current_image_is_noop` | Fresh v2 image reports `already_current` |
| `test_interrupted_migration_cursor_keeps_image_readable` | Simulates crash at cursor=5: mixed v1/v2 image mounts, all reads decode correctly; resume completes migration |
| `test_v1_image_cannot_be_journaled` | Downgraded v1 image reports no journal (predates journaling); migration checkpoints journal before format switch |

### Migration Mechanics

- **Detection**: `SuperBlock::is_legacy_inode_format()` reads `format_version == 0` (legacy sentinel)
- **Explicit migration**: User calls `DiskManager::migrate()` — never automatic on mount
- **Cursor-based resume**: `migration_cursor` tracks progress; mixed v1/v2 images read correctly because cursor tells decoder which side of the boundary each inode is on
- **Journal checkpoint**: Before switching `format_version`, migration flushes journal to avoid replaying `WriteInode` ops that would write v2 records into v1 slots

---

## Encryption Tests

**File**: `tests/encryption_test.rs`
**File**: `tests/encrypted_context_binding_test.rs`

### Purpose

Covers the encryption subsystem end-to-end: cipher selection, password-based key derivation, wrong-password rejection at mount, AEAD context binding (inode + offset + generation), and on-disk encryption verification.

### Cipher Suite

| Cipher Constant | Algorithm | Use Case |
|-----------------|-----------|----------|
| `ENCRYPTION_SCHEME_AES256_GCM_V3` (2) | XAES-256-GCM + AES-256-GCM-SIV | Default for new images |
| `EncryptionCipher::Aes256Gcm` | AES-256-GCM (via FFI `oifs_create_encrypted_with_cipher`) | Explicit cipher selection |
| `EncryptionCipher::XChaCha20Poly1305` | XChaCha20-Poly1305 | Alternative cipher |

### Key Derivation & Per-Image Salt

- **Argon2id** with configurable params (default: `m=64 KiB, t=1, p=1`)
- **Per-image salt** (16 bytes) stored in superblock `encryption_salt`
- **Per-inode nonce** (24 bytes) stored in inode `encryption_nonce` — unique per file
- **Header MAC**: Superblock stores authenticated header for immediate wrong-password rejection

### Key Test Cases

| Test | Description |
|------|-------------|
| `test_create_encrypted_filesystem` | Verifies superblock `encrypted=true`, non-zero salt, default v3 scheme |
| `test_encrypted_write_read_roundtrip` | Write → read decrypts correctly; inode marked `encrypted`, nonce non-zero |
| `test_wrong_password_fails` | `open_with_password` and `open_read_only_with_password` reject with `DecryptionFailed` |
| `test_encryption_with_compression` | Encrypted + compressed write/read preserves data; inode shows both flags |
| `test_multiple_files_unique_nonces` | 5 files created → all 24-byte nonces distinct |
| `test_cannot_open_encrypted_without_password` | Regular `open()` returns `PasswordRequired` |
| `test_data_is_actually_encrypted_on_disk` | Raw disk image searched — plaintext and filename absent; decrypts correctly with password |
| `test_unencrypted_filesystem_still_works` | Plain image: `encrypted=false`, normal read/write, inode not encrypted |
| `test_encrypted_compressed_append` | Append to compressed+encrypted file works |
| `test_encrypted_image_rejects_unencrypted_inode_injection` | Attacker clears inode `encrypted` byte + writes plaintext + recomputes CRC → `read_data`/`read_at` reject with `DecryptionFailed` |
| `test_encrypted_image_rejects_plaintext_directory_entry_injection` | Plaintext dir entry appended to root block → `lookup`/`delete_file`/`list_dir` all reject |
| `test_password_rejected_when_superblock_encrypted_flag_downgraded` | Flipping `encrypted` byte alone → `CorruptedSuperblock`; flipping `encrypted` + `encryption_version=0` → `DecryptionFailed` |

### Context Binding (from `encrypted_context_binding_test.rs`)

AEAD additional authenticated data (AAD) binds ciphertext to:
- **Inode number** — prevents block swap between files
- **Block offset** — prevents block reorder within file
- **Generation** — prevents replay of old block versions after truncate/rewrite

Tests verify that tampering with any binding element causes `DecryptionFailed` on read.

---

## Columnar Storage Tests

**File**: `tests/columnar_test.rs`

### Purpose

Validates the columnar storage format for analytical workloads (EDA transient waveforms). Tests cover multi-row-group datasets, SIMD filter encodings (Delta, Shuffle, BitShuffle), zone-map predicate pruning, late materialization, and corruption detection.

### Schema & Encodings Tested

| Column | Type | Encoding |
|--------|------|----------|
| `time_ps` | I64 | None |
| `net_id` | U32 | None |
| `voltage_mv` | F64 | None |
| `current_ua` | F32 | None |
| `flags` | I32 | BitShuffle (typesize=3) |
| `edge` | U64 | None |

### Key Test Cases

| Test | Description |
|------|-------------|
| `test_eda_waveform_columnar_roundtrip_compression_and_storage_modes` | 4 row groups × 1024 rows across `Mmap`/`FileIo` × plain/encrypted; verifies >2× compression, zone-map pruning (3/4 row groups skipped), late materialization |
| `test_columnar_float_edge_cases_and_late_materialization_skip` | NaN, ±Inf, -0.0 handling: `Eq(NaN)` matches nothing, `Eq(0.0)` matches -0.0; zone maps correctly skip all-NaN row groups; late materialization reads only needed chunks |
| `test_columnar_1bit_corruption_rejection` | Single-bit flips in header, footer, metadata, chunk payload → `ColumnarError::CorruptChecksum` |

### Zone Maps & Predicate Pushdown

- Per-row-group `ZoneMap` tracks `min`/`max`/`has_nan`/`has_non_nan` per column
- Compound predicates (`And`/`Or`) evaluated against zone maps before chunk I/O
- Late materialization: only projected columns read after row mask computed

---

## FUSE Mount Tests

**File**: `tests/fuse_test.rs`

### Purpose

Exercises the full FUSE kernel ABI v7.28 implementation over real kernel mounts (macFUSE on macOS, `fuse` on Linux). Tests cover POSIX lifecycle operations, dual Linux (88B) / macOS (104B) ABI layouts, 1000-file single-FD property, READDIR pagination, read-only enforcement, and Unix socketpair session protocol.

### Storage Mode Matrix

| Storage Mode | Journaling | Encryption | Test Coverage |
|--------------|------------|------------|---------------|
| `Mmap` | No | No | ✅ |
| `FileIo` | No | No | ✅ |
| `Mmap` | Yes | No | ✅ |
| `FileIo` | Yes | No | ✅ |
| `Mmap` | No | Yes | ✅ |
| `FileIo` | No | Yes | ✅ |

### FUSE Operations Covered

| Operation | Test Coverage |
|-----------|---------------|
| `LOOKUP`, `GETATTR`, `SETATTR` (size/mtime) | ✅ |
| `CREATE`, `OPEN`, `READ`, `WRITE`, `FLUSH`, `FSYNC`, `RELEASE` | ✅ |
| `MKDIR`, `RMDIR`, `OPENDIR`, `READDIR`, `RELEASEDIR` | ✅ |
| `UNLINK`, `RENAME` (atomic cross-dir) | ✅ |
| `O_TRUNC` via `OPEN`, `O_APPEND` writes | ✅ |
| `STATFS` (bavail=0 on read-only) | ✅ |
| `GETXATTR` / `SETXATTR` (Linux 8B / macOS 16B) | ✅ |
| `ACCESS` (R_OK/W_OK) | ✅ |
| `INIT` / `DESTROY` / `FORGET` / `BATCH_FORGET` | ✅ |

### Key Test Cases

| Test | Description |
|------|-------------|
| `test_fuse_lifecycle_mmap_and_file_io_plain_journaled_encrypted` | Full VFS lifecycle across all 6 storage mode combos |
| `test_fuse_1000_open_files_zero_extra_os_fds` | 1000 FUSE handles → 1 container OS FD; no FD leak |
| `test_fuse_readdir_pagination_multiblock_and_alignment` | 260 entries across multi-block dirs; 8-byte dirent alignment; `.`/`..` included |
| `test_fuse_setattr_trunc_append_unlink_rmdir_statfs` | `FATTR_SIZE` shrink/grow, `O_TRUNC`, `O_APPEND`, `ENOTEMPTY`, `statfs` ffree delta |
| `test_fuse_read_only_erofs_and_immutability` | Read-only mount (via `DiskManager::open_read_only` or `FuseMountOptions::read_only`): every mutating op returns `EROFS`; byte-for-byte image immutability verified |
| `test_fuse_live_unix_socketpair_session` | `serve_stream()` over `UnixStream::pair()`: INIT, CREATE, WRITE, FLUSH, FSYNC, READ, GETATTR, OPENDIR, READDIR, RELEASEDIR, FORGET, BATCH_FORGET, DESTROY |
| `test_fuse_dual_linux_and_macos_abi_layouts` | `FuseAttr` 88B (Linux) vs 104B (macOS) serialization; `FuseEntryOut` 56B vs 72B; `GETATTR` replies via `dispatch_frame_for_platform` |
| `test_fuse_macos_metadata_storm_xattr_nfc_and_os_mount_options` | macOS metadata filter (`.DS_Store`, `._*`, `.Spotlight-V100` → `ENOENT`); NFD→NFC normalization (Latin, Kana, Hangul); xattr Linux `ENODATA` / macOS `ENOATTR`; `XATTR_CREATE` → `EEXIST`; default `uid`/`gid` = effective process |

### macOS-Specific Behaviors

- `normalize_filename_nfc`: ASCII fast-path, Latin (café), Japanese Kana (が/パ), Korean Hangul (한/글)
- `is_macos_metadata_filename`: Rejects `.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`
- `FuseMountOptions::reject_macos_metadata` / `normalize_nfc` default `true`
- `volname`, `allow_other` mount options passed through

---

## NFS v3 Server Tests

**File**: `tests/nfs_test.rs`

### Purpose

Exercises the pure-Rust NFS v3 server (`src/nfs.rs`) over TCP: ONC RPC v2 record marking, XDR encoding/decoding, MOUNT v3, all 18 NFS v3 procedures, multi-page `READDIR`/`READDIRPLUS` pagination (>220 entries), read-only byte-for-byte immutability, storage mode parity, and malformed frame fuzzing.

### Protocol Coverage

| Layer | Procedures Tested |
|-------|-------------------|
| MOUNT v3 | `NULL`, `MNT`, `EXPORT`, `DUMP`, `UMNT`, `UMNTALL` |
| NFS v3 (all 18) | `NULL`, `GETATTR`, `SETATTR`, `LOOKUP`, `ACCESS`, `READLINK` (NOTSUPP), `READ`, `WRITE`, `CREATE`, `MKDIR`, `SYMLINK` (NOTSUPP), `MKNOD` (NOTSUPP), `REMOVE`, `RMDIR`, `RENAME`, `LINK` (NOTSUPP), `READDIR`, `READDIRPLUS`, `FSSTAT`, `FSINFO`, `PATHCONF`, `COMMIT` |

### Key Test Cases

| Test | Description |
|------|-------------|
| `test_nfs_mount_and_all_v3_procedures_over_tcp` | Full procedure matrix: MOUNT bad path → `NOENT`; MKDIR + CREATE (GUARDED/EXCLUSIVE/UNCHECKED); WRITE UNSTABLE + COMMIT + READ; SETATTR truncate; LOOKUP Unicode NFD→NFC; macOS metadata filter; RENAME cross-dir; REMOVE/RMDIR error mapping; unsupported → `NOTSUPP`; stale handle → `STALE`; UMNT/UMNTALL |
| `test_nfs_readdir_and_readdirplus_pagination_over_220_entries` | READDIR 512-byte budget → >5 pages; READDIRPLUS 1024-byte maxcount → >15 pages; both collect 222 entries (`.` + `..` + 220 files); fileid never 0 |
| `test_nfs_read_only_enforces_rofs_and_byte_immutability` | `NfsMountOptions::read_only=true`: LOOKUP/READ succeed; CREATE/MKDIR/WRITE/SETATTR/REMOVE/RMDIR/RENAME → `ROFS`; raw disk image byte-for-byte identical after session |
| `test_nfs_parity_mmap_fileio_journaled_encrypted` | Same procedure matrix across `Mmap`/`FileIo` × plain/journaled/encrypted |
| `test_nfs_malformed_frame_fuzzing` | Truncated RPC record, oversized frame (>`NFS_MAX_FRAME_LEN`), bad XID, bad RPC version, bad program/version → clean disconnect, no panic |

### Client Interoperability

- **Linux**: `mount -t nfs -o vers=3,proto=tcp 127.0.0.1:/ /mnt`
- **macOS**: `mount_nfs -o vers=3,resvport 127.0.0.1:/ /mnt`
- Zero kernel extensions or third-party drivers required — pure user-space server

---

## Cross-Image Transfer & Clone Tests

**File**: `tests/transfer_test.rs`

### Purpose

Validates whole-image CoW cloning, 3-tier cross-image file transfer, and sub-range splice/move operations across all storage mode combinations, encryption boundaries, and fragmentation scenarios.

### Transfer Tier Lattice (Monotonic Fallback)

```
Reflink (tier 0) 
    → CopyFileRange (tier 1) 
        → RawBlockCopy (tier 2) 
            → LogicalReencode (tier 3, always works)
```

`combine_transfer_tier(a, b)` returns the higher (worse) tier — commutative, associative, idempotent.

### Clone Methods

| Platform | Method | Syscall |
|----------|--------|---------|
| macOS | `CloneMethod::ApfsClonefile` | `clonefile(2)` O(1) CoW |
| Linux | `CloneMethod::IoctlClone` / `Reflink` | `FICLONE` / `FICLONERANGE` |

### Splice Trim Modes

| Mode | Behavior |
|------|----------|
| `Keep` | Destination size unchanged; range overwritten |
| `PunchHole` | Range zeroed, blocks freed (`FALLOC_FL_PUNCH_HOLE` / `FALLOC_FL_KEEP_SIZE`) |
| `CollapseRange` | Range removed, trailing data shifted left (`FALLOC_FL_COLLAPSE_RANGE`) |

### Key Test Cases

| Test | Description |
|------|-------------|
| `test_clone_image_cow_fork_independence` | `clone_image()` → mutate fork → source unchanged; both pass fsck |
| `test_transfer_file_matrix_plain_zstd_filtered_seekable_and_sparse` | 8 storage mode combos × 6 file types (raw, zstd stream, Delta+Shuffle, BitShuffle, Seekable 64K, sparse 8MiB logical/8KiB physical); all use non-LogicalReencode tier; sparse holes skipped; filter flags preserved; seekable `read_at` works |
| `test_transfer_encrypted_boundary_all_directions_and_read_only` | Enc→Plain, Plain→Enc, Enc→Enc all force `LogicalReencode`; read-only source copy succeeds/move fails; read-only dest rejects; read-only source byte-for-byte immutable |
| `test_transfer_fragmented_destination_greedy_extent_splitting` | Dest fragmented into 2-block holes; 32-block src file split into >1 extent via greedy allocator |
| `test_transfer_same_image_move_and_copy` | Same-image copy → new inode; same-image move → O(1) metadata rename, same inode ID, `extents_transferred=0` |
| `test_cli_clone_and_transfer_smoke` | `oifs clone`, `oifs transfer` (copy/json/splice/move/overwrite) CLI integration |
| `test_splice_raw_sandwich_head_body_tail_punch_hole_and_collapse` | Unaligned splice (head 3096 + body 7×4K + tail 2000) → `logical_rmw_bytes>0`, `body_fast_path_bytes≥28K`; `PunchHole` frees 6 blocks, zeros range, keeps size; `CollapseRange` frees 5 blocks (4 data + 1 indirect), shifts trailing |
| `test_splice_seekable_64k_collapse_filter_guard_stream_and_encrypted_fallback` | Seekable 64K matching filters + `CollapseRange` → `logical_rmw_bytes=0`, fast path; mode mismatch → `LogicalReencode`; stream-compressed source → `LogicalReencode`; encrypted boundary → `LogicalReencode`; read-only source + trim → `ReadOnly` |
| `test_transfer_concurrent_ab_ba_deadlock_regression` | 4 threads A→B + 4 threads B→A concurrent transfers (16 files each, mixed compression) — no deadlock |

### Splice Fast Path Conditions (`can_splice_fast_path`)

Returns `Some(chunk_size)` when:
- Both inodes regular files
- Neither encrypted
- Both same compression mode:
  - Both raw uncompressed → `4096`
  - Both Seekable 64K with identical `filter_typesize`, `filter_delta`, `filter_shuffle`, `filter_bitshuffle` → `65536`
- Returns `None` otherwise (forces `LogicalReencode`)

---

## Test Matrix Summary

The integration test suite exercises the following cross-product:

| Dimension | Values |
|-----------|--------|
| **Storage Mode** | `Mmap`, `FileIo` |
| **Journaling** | Enabled, Disabled |
| **Encryption** | None, AES-256-GCM v3, XChaCha20-Poly1305 |
| **Compression** | Never, Always, Seekable 64K |
| **Filters** | None, Delta+Shuffle, BitShuffle |
| **Filesystem Access** | FUSE mount, NFS v3 mount, Direct API, CLI |

Key invariants verified across all combinations:
- **Round-trip integrity**: Write → read → compare equal
- **Fsck cleanliness**: `verify_integrity().is_clean == true`
- **Crash safety**: Interrupted operations leave recoverable state
- **Encryption boundaries**: Cross-image transfers re-encrypt (`LogicalReencode`)
- **Sparse preservation**: Holes not materialized
- **Filter/metadata preservation**: Compression flags, filter configs, Seekable chunk layout maintained
