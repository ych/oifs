<!-- OPENWIKI:START -->

## OpenWiki

This repository has a generated `openwiki/` evidence index. It is optional just-in-time context, not required startup reading.

- Do not enumerate, preload, or search wikis at task start. Use retrieval when the user asks for it, when unfamiliar architecture or dependency behavior materially affects the task, or when source inspection leaves an important uncertainty. Stop once the question is grounded.
- When those conditions apply and OpenWiki retrieval tools are available, use `openwiki_search` for just-in-time context and `openwiki_read` for the relevant complete sections. If search returns `workspace_required`, ask which listed workspace to use and retry with its ID.
- Use `openwiki_list_workspaces` or `openwiki_list_wikis` when workspace membership itself needs to be discovered.
- If the retrieval tools are unavailable, read `openwiki/quickstart.md` and follow its links to the relevant pages.
- Treat source code and tests as authoritative. A brief's unknowns and review items are verification gaps, not automatic requirements.
- Prefer the narrowest quiet validation that proves the changed behavior. Preserve complete failure output.

Use the repository's documented maintenance process to refresh generated pages after source changes. Check its configuration and completed runs before relying on automatic updates. Do not hand-edit generated OpenWiki pages unless explicitly asked; prefer updating source code/docs and letting OpenWiki regenerate.

<!-- OPENWIKI:END -->

# OIFS (O's Inode File System) — Agent Quickstart & Architecture Guide

Welcome, Agent! This guide provides the architectural mental model, codebase map, core invariants, and workflows needed to work productively on OIFS without regressions.

---

## 1. What is OIFS?

**OIFS** is a high-performance, single-file containerized Unix-like inode filesystem written in Rust (Edition 2024 / Rust 1.85+). It packs an entire filesystem—inodes, multi-block directories, raw/compressed data blocks, encryption, and pre-compression filter pipelines—into a single `.img` container file backed by either memory mapping (`StorageMode::Mmap`, default) or pure positional `pread`/`pwrite` file I/O (`StorageMode::FileIo`, zero `mmap`).

### Key Highlights
- **Dual Image Storage Engine (`StorageMode::Mmap` & `StorageMode::FileIo`)**: Defaults to zero-copy `memmap2::MmapMut` (`48–51 GB/s` cached reads), with an opt-in 100% `mmap`-free positional `pread`/`pwrite` engine (`DiskManager::open_file_io*`, `DiskManager::open_with_storage_mode`, `--no-mmap`, `OIFS_STORAGE_MODE=pread`) backed by write-through bitmap/WAL mirrors, a 16-shard `Arc`-backed 4 MiB metadata block cache, and a configurable 64-shard 32 MiB Second-Chance Clock user-space data page cache (`OIFS_FILE_IO_CACHE_MB`, `DiskManager::set_file_io_cache_bytes`, capped at 4 GiB with `> 64 KiB` streaming scan bypass).
- **Read-Only Mode (`F_RDLCK` Shared Locks & Zero-Write `PROT_READ` Mounts)**: `DiskManager::open_read_only`, `open_read_only_with_password`, and `open_read_only_with_storage_mode` open `0444` images with `O_RDONLY`, acquire a shared `fcntl(F_SETLK, F_RDLCK)` lock (allowing concurrent multi-process read-only mounts while mutually excluding `F_WRLCK` writers), map `PROT_READ` (`ImageBacking::MmapReadOnly`) with full 0-copy `FileReadHandle::mmap_slice()` support or read-only `FileIo`, verify WAL cleanliness with zero disk writes (refusing unrecovered dirty journals), reject every mutating API with `DiskManagerError::ReadOnly`, and suppress flushes on `Drop` for 100% byte-for-byte immutability. Exposed via C FFI (`oifs_open_read_only`, `oifs_is_read_only`), Modern C++ (`oifs::FileSystem::open_read_only`, `is_read_only`), and CLI (`--read-only`, with `cat`/`info`/`stat` read subcommands).
- **Pure-Rust Cross-Platform FUSE Kernel Protocol (ABI v7.28) & VFS Engine (`src/fuse.rs`)**: Zero-external-C-dependency FUSE ABI v7.28 wire parser, panic-free binary frame dispatcher (`OifsFuseFs::dispatch_frame`, `dispatch_frame_for_platform`), stateful single-FD open-handle table (`FuseHandleTable`, multiplexing 1,000+ open FUSE handles over the single `.img` OS FD), atomic packet device runner (`serve_fuse_fd`), stream runner (`serve_stream`), `FUSE_RENAME`/`FUSE_RENAME2` support, dynamic `max_write` negotiation (`1 MiB` default with Linux `FUSE_MAX_PAGES` / `max_pages_limit` / page-size detection & macOS `-o iosize`), and native kernel mount support for both Linux (`fusermount3`/`fusermount` + `SCM_RIGHTS` & direct `/dev/fuse` fallback, 88-byte `FuseAttr`) and macOS (`macFUSE 5.x` `SCM_RIGHTS` handshake, 104-byte `FuseAttr` with `crtime`/`flags`, 16-byte rename/xattr headers, Finder metadata storm rejection, `-ENOTSUP` xattr replies, UTF-8 NFD→NFC filename normalization, and OS-filtered mount options). Exposed via CLI (`oifs mount <mountpoint> [--backend auto|nfs|fuse] [--port <u16>] [--foreground] [--allow-other]`), C FFI (`oifs_fuse_dispatch_frame`), and Modern C++ (`oifs::FileSystem::fuse_dispatch_frame`).
- **Pure-Rust Local Loopback NFSv3 Server (`src/nfs.rs`)**: Zero-dependency, kext-free, reboot-free OS mounting via built-in `mount_nfs` (macOS default for `--backend auto`) or `mount -t nfs` (unprivileged Linux). Implements bounded, panic-free ONC RPC v2 TCP record marking (RFC 5531), XDR codec (RFC 4506), MOUNT v3 (program `100005`), and all 18 NFS v3 procedures (program `100003`, including atomic `RENAME`, paginated `READDIR`/`READDIRPLUS`, UTF-8 NFD→NFC normalization, macOS Finder metadata filtering, and strict `NFS3ERR_ROFS` read-only immutability) multiplexed over a single `127.0.0.1:0` loopback TCP port with stateless 16-byte file handles and 3 Kani proofs.
- **Atomic POSIX `rename` & 3-Tier Cross-Image Fast Transfer / Sub-Range Splice / CoW Clone (`src/disk/transfer.rs`)**: `DiskManager::rename` provides single-WAL-transaction metadata-only moves with SIV filename re-encryption and cycle prevention. `DiskManager::clone_image` provides O(1) whole-image CoW forks (APFS `clonefile(2)` / Linux `FICLONE`). `DiskManager::transfer_file_to` and `DiskManager::splice_range_to` implement a 3-tier automatic fallback pipeline (`FICLONERANGE` → `copy_file_range(2)` → raw compressed block copy) with encryption/AAD fast-path gating, `(src_dev, dst_dev)` negative reflink cache, WAL ordered-mode `fdatasync`, Seekable 64K `ChunkEntry` rebasing, sparse zero-subtree skipping, `Head/Body/Tail` sandwich partitioning, and `SpliceTrimMode::{Keep, PunchHole, CollapseRange}` (Copy-Commit-Then-Trim + O(remaining) pointer shift). Exposed via CLI (`oifs clone`, `oifs transfer`), C FFI, and Modern C++.
- **Daemonless Shared-Disk Multi-Process (`src/shared_lock.rs`, `src/shared_volume.rs`, `src/shared_pool.rs`)**: Direct multi-process and multi-threaded access over Local FS, NFSv3/v4, and Lustre with zero sidecar files. Narrows `fcntl` byte-range locks (`F_OFD_SETLK` / `F_SETLK`) to 256-byte inode slots (Level 1) and the bitmap/WAL region (Level 2), coalesces same-process readers in a 64-shard `InodeLeaseTable`, retains canonical lock descriptors per `(st_dev, st_ino)` in `ProcessVolumeRegistry`, walks paths optimistically via CRC32C+`generation`, streams payloads `> 64 KiB` via lock-free 2-Phase CoW (backed by Verus-verified `oifs-verified-extents`) with orphan reclamation, and bounds open FDs across 1,000+ images via the 64-shard Second-Chance Clock `SharedImagePool`.
- **Multi-Process Concurrency (IPC — Maintenance Mode)**: Master-Proxy architecture using OS-level file locking (`fcntl`). The first process is Master; concurrent secondary processes connect as Proxies over Unix Domain Sockets or Network TCP. Kept in maintenance mode while new multi-process work targets daemonless shared-disk (`SharedVolume` / `SharedImagePool`).
- **Pluggable I/O Engine, Shared Read Sessions & Zero-Copy / Async API**: `Mmap` (zero-copy direct slice with contiguous extent coalescing), `Pread` (contiguous extent batching), and `IoUring` (Linux async submission rings with thread-safe pooling, optional `io-uring` feature). `DiskManager::begin_read` returns a `ReadSession` (and `ReadSession::open_file` returns a pinned `FileReadHandle` with `mmap_slice()` true zero-copy views on contiguous raw `Mmap` files). `OifsAsyncTask<T>` implements `std::future::Future` with a non-blocking Inline Fast-Path (`Mmap`, `DataPageCache`, `ChunkReadCache`, `DecodedBlobCache` hits return `Ready` immediately with zero thread hop), a persistent background read/decode worker pool, and a Group-Commit async write pipeline coalescing concurrent `DurabilityMode::Strict` writes into a single `flush()` barrier.
- **Configurable Durability & Single-Transaction File Creation**: `Lazy` (fastest, OS writeback / process crash safe), `RangeAsync` (batched dirty-range coalescing drained asynchronously outside write locks), `Strict` (synchronous `msync`/`sync_data` with single-syscall WAL header+frame coalescing and JBD2-style deferred in-place metadata checkpointing), and `LegacyWholeMmapAsync`. `DiskManager::create_file_with_data` (and `create_file_with_data_with_filters`) combines file creation and initial payload write into a single lock acquisition and single WAL transaction, data-journaling small payloads (`<= 8 KiB`) directly inside the WAL commit under `Strict` mode (1 sync barrier instead of 3).
- **Pre-compression Filters**: Built-in SIMD-accelerated Delta, Byte Shuffle, BitShuffle (delta-swap ILP 8x8 transposition), and TruncPrecision followed by Zstandard (with optional `blosc2` feature).
- **Encryption**: Selectable cipher suites (`EncryptionCipher::Aes256Gcm` v3 default, or `EncryptionCipher::XChaCha20Poly1305` v2 via `--cipher` / FFI / C++ / MCP) with OWASP / RFC 9106 hardened Argon2id KDF (`64 MiB`, `t=3`, `p=4`) and BLAKE2b-512 domain-separated subkeys. Default **v3** uses single-pass hardware-accelerated C2SP `XAES-256-GCM` (24-byte nonce, AArch64 `aes_armv8` + `polyval_armv8` / x86_64 AES-NI + PCLMULQDQ) for payloads and RFC 8452 `AES-256-GCM-SIV` (`parent_inode` bound in nonce & AAD) for deterministic `_e_...` filenames; **v2/v1** `XChaCha20-Poly1305` images remain 100% readable/writable with automatic scheme detection on reopen.
- **Encrypted Image Integrity & Anti-Downgrade**: Encrypted images sign the SuperBlock header via `SuperBlock::header_mac` (keyed BLAKE2b-256 verified at mount time for `v3` and new `v2` images to block cipher-version, salt, and format downgrades) and automatically mount legacy `v1` encryption read-only to prevent write-side AAD downgrades; pre-MAC legacy headers with encrypted root entries also authenticate at mount time. Encrypted images reject unencrypted regular files (`!inode.encrypted`) on all read paths (`read_data`, `read_at`, seekable 64K) and reject plaintext directory entries in `lookup`, `create`, `list_dir`, and `delete_file`. Providing a password or key for an unencrypted/downgraded image returns `DiskManagerError::NotEncrypted`; `open_with_password` / `open_with_key` on a new path creates an encrypted image.
- **C FFI & Header-Only Modern C++17/C++20 Native API (`include/oifs.h`, `include/oifs.hpp`)**: 3-state runtime version & path verification (`oifs_check_version`, `oifs_loaded_path`: 0=OK, 1=WARN, -1=ERR), Arc-pinned `OIFSReadSession`/`OIFSFileHandle` (out-of-order destruction safe), `oifs_file_mmap_slice`, `oifs_read_at_batch`, `OIFSAsyncFuture` (with `wait_on_drop` UAF drop barrier), callback APIs, atomic `oifs_rename`, cross-image `oifs_clone_image`/`oifs_transfer_file_to`/`oifs_splice_range_to`, `oifs_ls_dir`/`oifs_stat`/`oifs_exists`, SIMD `OIFSFilterConfig` writes, and online maintenance (`oifs_verify_integrity`/`oifs_analyze_fragmentation`/`oifs_defragment`); wrapped by `include/oifs.hpp` (`oifs::FileSystem`, `oifs::ReadSession`, `oifs::FileReadHandle`, RocksDB-style 0-copy/1-copy `oifs::PinnableSlice`, `oifs::AsyncFuture` with C++20 `co_await` support, `oifs::FilterConfig`, typed `Span<T>` read/write helpers, and exception-safe template lambda callbacks).
- **Formal Verification & Sanitizers**: **192 Kani proofs** (8 function contracts + 184 standard harnesses, including 5 compositional `#[kani::stub_verified]` proofs; **34** fast harnesses run in CI via `./scripts/kani_fast_check.sh`), **5 Verus `#![no_std]` production crates** directly linked by `oifs` (**209 verified items, 0 errors**, zero `assume`/`admit`/`external_body`: `oifs-verified-bitmap`, `oifs-verified-sst`, `oifs-verified-journal`, `oifs-verified-extents`, `oifs-verified-lock`), **3 TLA+ protocol specs** (TLC in CI via `./scripts/tla_check.sh`), ASan/LSan (Linux)/UBSan/TSan CI (`./scripts/sanitizer_check.sh`), and Miri (`./scripts/miri_check.sh`).
- **FS-Layer CAS & Adaptive Large Directories**: Persistent per-inode `generation` (inode record v5, CRC32C-covered, advanced on every content/metadata mutation) backs optimistic `write_if_unchanged` / `set_xattr_if_unchanged` (Stage-1 fast-fail + Stage-3 write-lock recheck, `DiskManagerError::GenerationConflict` on mismatch) so concurrent EDA workers cannot silently lose updates; directories spanning >4 blocks automatically gain the sticky `INODE_FLAG_LARGE_DIR` and promote to the complete in-memory hash index immediately, keeping hits and misses O(1).
- **On-Disk Format v2, v3, v4 & v5**: Fixed 256-byte inode records (`record_version` 2, 3, 4 with CRC32C and POSIX `xattr` block pointers, plus v5 adding the persistent `generation` CAS counter at `[183..191)`; `generation == 0` records stay byte-identical v3/v4), explicit little-endian fields, and zeroed reserved space. The v3 layout sizes inode and data bitmaps dynamically, places Block 0 `[128..192)` `FeatureFlagsHeader` (`"OIFX"`), `[192..256)` `MasterFencingSlot` (`"OFEN"`), and `[256..4096)` Keyslots (`"OIFSKS01"`) strictly in Sector 0, and enables `FEATURE_INCOMPAT_METADATA_CRC` by default (`OIND` 511-slot indirect + `ODIR` 4088 B directory CRC32C trailers) while keeping legacy unflagged / v1 images readable and writable (`oifs migrate` upgrades v1 in place).
- **Metadata WAL v2 (Journaling, opt-in)**: `--journal` reserves 33 blocks (1 header + 128 KB ring) and records `create_file`/`mkdir`/`delete_file`/`write_data`/`truncate`/`rename`/`xattr`/`defragment` as CRC32C-checksummed `WAL2` frames carrying monotonic `master_epoch` fencing (`recover_with_min_epoch`) and `OIND`/`ODIR` trailer sealing. Payload data is *not* journaled (ordered mode), so recovery runs automatically at mount.
- **Encrypted Writes Never Bypass the Cipher**: A compressed, filtered, or encrypted payload is rebuilt as a whole (or transparently upgraded to context-bound 64 KiB AEAD chunks for non-zero-offset writes on v2+ non-filtered encrypted files), so a write at a non-zero offset can never store plaintext on an encrypted image.
- **Zeroed Data Blocks**: A freshly allocated data block (and file-extension slack) is zeroed before it is handed to a new owner, so a recycled block can never expose deleted or truncated plaintext.
- **Context-Bound Encryption**: The AEAD associated data binds a ciphertext to its `inode_id` (and a seekable chunk to its `chunk_idx` and `flags`), so a ciphertext cannot be moved to another file or reordered undetected. Image-wide `encryption_version` selects the scheme so older images stay readable.
- **Pooled Zstd Contexts & Persistent Scoped Worker Pool**: `src/zstd_pool.rs` provides thread-local `CCtx`/`DCtx` pools backed by a bounded global recycling pool plus a zero-dependency persistent scoped worker pool (`par_for_index`) for parallel seekable 64K chunk compression, decompression, and sequential 4-chunk read-ahead.
- **Chunk-Aware & Background Auto-Defragmentation**: Defragmentation decodes packed `ChunkEntry` values for seekable 64K files so chunk runs relocate intact. In-place COW defragmentation is fully WAL-atomic and supported by the opt-in background coordinator (`--auto-defrag[=THRESHOLD]`, `DiskManager::set_auto_defrag`) whose worker holds only a `Weak` reference.
- **Bounded Format, Memory & File Security**: `SuperBlock::validate` enforces version allow-lists (`format_version`, `encryption_version`, `migration_cursor`, `encrypted` flag consistency) and table/region bounds; allocators and block pointers are bounded to their respective regions; whole-file reads and stream decompression enforce `MAX_READ_DATA_BYTES` (2 GiB), `MAX_DECOMPRESSED_STREAM_BYTES` (256 MiB), physical `compressed_size <= data_area_bytes`, and fallible `try_reserve_exact` allocations against forged-size OOM and Zstd bombs; new images are created with owner-only `0600` permissions on Unix (`O_NOFOLLOW` on `create_encrypted`); CLI `ls -r` and `rm -r` enforce cycle detection and depth limits.
- **Hardened IPC Transport**: Frames are deserialized with a hard allocation limit, authentication uses keyed BLAKE2b challenge-response (passwords never cross the wire), sockets and rendezvous files are owner-only (`0700`/`0600`), concurrent peers are bounded (256), and TCP binds loopback by default unless `--allow-remote-ipc` is explicitly passed.

---

## 2. On-Disk Layout (4096-byte Blocks)

```text
+-------------------+--------------------+-------------------+---------------------+-------------------------+
| Block 0           | Blocks 1..I        | Blocks I+1..D     | [Optional WAL]      | Inode Table -> Data     |
| SuperBlock (4KB)  | Inode Bitmap       | Data Bitmap       | 33 Blocks (1+32)    | 256B Slots -> 4KB Data  |
+-------------------+--------------------+-------------------+---------------------+-------------------------+
```

1. **Block 0 - SuperBlock**: Magic (`0x4F494653`), block counts, bitmap offsets, root inode (0), encryption salt/version, format version, and migration cursor.
2. **Inode Bitmap**: Dynamically sized in v3 (1 block tracks up to 32,768 inodes). Bit=1 means allocated.
3. **Data Bitmap**: Dynamically sized in v3 (1 block tracks up to 32,768 data blocks).
4. **Optional Metadata WAL**: 33 reserved blocks (1 header + 128 KB circular ring) placed between the data bitmap and inode table when `--journal` is enabled.
5. **Inode Table**: Contiguous table of 256-byte `Inode` structures (16 inodes per 4KB block).
6. **Data Blocks**: Stores directory entry lists, file payloads, seekable chunk runs, and indirect pointer tables.

### Inode Block Addressing (Max ~513 GB)
An inode stores:
- **10 Direct Blocks**: Blocks 0..9 (up to 40 KB)
- **1 Single Indirect**: Blocks 10..521 (512 pointers, up to 2 MB)
- **1 Double Indirect**: Blocks 522..262,665 (512² pointers, up to 1 GB)
- **1 Triple Indirect**: Blocks 262,666..MAX (512³ pointers, up to 513 GB)

*Note: All pointer resolution logic is centralized and formally proven in `src/inode.rs::BlockPath`.*

---

## 3. Codebase File Map

| Path | Purpose & Key Types |
| :--- | :--- |
| `src/lib.rs` | Public re-exports, module tree, custom `FxHashMap`/`FxHashSet`, and `BLOCK_SIZE = 4096`. |
| `src/storage.rs` | Pluggable image storage engine (`ImageBacking`: `Mmap`, `PROT_READ` `MmapReadOnly`, & `FileIo`, `FileBacking`, `BitmapSliceMut`, `JournalRegionMut`, 16-shard `MetadataBlockCache`, 64-shard `DataPageCache`, `OIND`/`ODIR`-aware `with_indirect_block`/`with_dir_block`, and `crash_sim` deterministic fault-injection harness). |
| `src/superblock.rs` | `SuperBlock` definition, v3 layout geometry calculation, Block 0 `[128..192)` `FeatureFlagsHeader` (`FEATURE_INCOMPAT_METADATA_CRC`), `[192..256)` `MasterFencingSlot`, strict `validate`, Kani proofs. |
| `src/keyslot.rs` | Block 0 `[256..4096)` `"OIFSKS01"` `KeyslotTable` (`KEK -> DEK` separation, persisted Argon2id params, `passwd`/`RawKey256`/`X-Wing` PQC hooks, Kani proofs). |
| `src/inode.rs` | `Inode` (256B `#[repr(C)]`), `FileType`, `ChunkEntry`, 512/511-slot `BlockPath` tier resolver, `OIND` trailer seal/verify (`seal_indirect_block`/`verify_indirect_block`). |
| `src/inode_format.rs` | On-disk inode encoding: fixed 256B v2/v3/v4/v5 records (CRC32C `[171..175)`, `xattr_block`, `generation` v5), legacy `bincode` v1 decoder, version dispatch, 4 Kani proofs. |
| `src/xattr.rs` | Inode v4 extended attribute blocks (`"OXAT"`, CRC32C plaintext & AEAD-encrypted xattrs, Kani proofs). |
| `src/disk.rs` | Core storage engine: `DiskManager` (per-OFD locking with explicit `unlock_whole_file`/`HeldFileLock`, `verify_master_fencing`, `open_read_only*`, `DiskManagerError::ReadOnly`/`StaleMasterEpoch`/`IncompatibleFeatures`, `seek_data`/`seek_hole`, xattr CRUD, lock-free `auto_grow_enabled` fast bypass), `DiskManagerInner`, `DurabilityMode`, `ReadSession`, `FileReadHandle`, `OifsAsyncTask`, `create_file_with_data`, WAL recovery, Zstd dict hooks, directory & standard file paths. |
| `src/disk/caches.rs` | 128B `CachePadded` in-memory caches: `ChunkReadCache`, `DecodedBlobCache`, 32-shard `ShardedDirCache`, and 32-shard Second-Chance `BoundedInodeCache`. |
| `src/disk/batch.rs` | Explicit Multi-Op `WriteBatch` (`DiskManager::begin_write_batch`) with 96 KiB chunked WAL commits & single write-lock batching, `ODIR`/`OIND` sealing, 2 Kani proofs. |
| `src/disk/resize.rs` | Dynamic Auto-Grow, online `grow`/`resize` (`InPlace` & inode-preserving `AtomicRelayout` with `HeldFileLock`), `Vacuum`, and 5 Kani proofs. |
| `src/disk/chunked.rs` | Seekable 64K chunked compression/encryption engine (`write_chunked_64k`, `read_at_chunked_64k` with 4-chunk parallel read-ahead, non-journaled in-place reuse, `truncate_chunked_64k`). |
| `src/disk/maintenance.rs` | Online maintenance: `migrate`, `analyze_fragmentation`, `defragment` (`Safe` with `HeldFileLock` / `InPlace` / `Journaled COW`), `verify_integrity` (`fsck`), and read-only deep `scrub` (`ScrubReport`). |
| `src/disk/transfer.rs` | Cross-image fast transfer & CoW reflink (`clone_image`, `transfer_file_to`, `splice_range_to` with `FICLONERANGE` -> `copy_file_range` -> raw compressed block fallback, `PunchHole`/`CollapseRange`, and 9 Kani proofs). |
| `src/directory.rs` | `DirectoryEntry`, multi-block directory iteration, 64-bit SipHash filename hashing, 4088 B `ODIR` trailer seal/verify (`dir_block_payload_slice_raw`). |
| `src/kv/` | Embedded LSM-Lite / WiscKey KV store under `/.oifs_kv/` (`mod.rs`, `sst.rs` `OIFSSST2` 4 KiB prefix compression & `verify_sst_all_blocks_crc`, `bloom.rs`, `wal.rs`, partial-overlap leveled compaction `L0`–`L6`, non-blocking MVCC `KvSnapshot`, linearized `compare_and_swap`). |
| `src/columnar.rs` | `"OICOL1\0\0"` EDA columnar numeric container (`ColumnWriter`/`ColumnReader`, per-column SIMD `FilterConfig` + parallel Zstd, NaN-safe `ZoneMap` pruning, late-materialization `query`, 4-layer CRC32C, 2 Kani proofs). |
| `src/metrics.rs` | Lock-free 64-bucket log2 latency histograms (lock wait, page/inode/chunk cache, WAL, backing sync, IPC RTT, KV write amplification) + Prometheus text exporter. |
| `src/io_engine.rs` | `IoEngine`, `IoBackend` (`Mmap`, `Pread`, `IoUring`), `ExtentList`, extent merging. |
| `src/journal.rs` | Optional Metadata WAL v2 (`WAL2` + `master_epoch` fencing, CRC32C, transaction frames, `MetadataOp`, `JournalRing::recover_with_min_epoch`, `AllocSim`, `OIND` trailer sealing, idempotent redo). |
| `src/auto_defrag.rs` | Background automatic defragmentation coordinator: `AutoDefragConfig`, `AutoDefragStats`, worker thread. |
| `src/zstd_pool.rs` | Thread-local + global-recycled Zstd `CCtx`/`DCtx` pool and zero-dependency persistent scoped worker pool (`par_for_index`). |
| `src/bitmap.rs` | `BitmapRef` / `Bitmap`, fast 64-bit word `tzcnt` free-bit scanner, range set/clear, set-bit iterator. |
| `src/allocator.rs` | `SimpleBlockAllocator`, sequential block/inode allocation with hint and contiguous allocation. |
| `src/filters.rs` | Numeric pre-compression filters: Delta (NEON/SSE2 SIMD), Shuffle, BitShuffle (delta-swap ILP), TruncPrecision. |
| `src/encryption.rs` | Argon2id KDF (OWASP/RFC 9106), BLAKE2b-512 subkeys, C2SP `XAES-256-GCM` & `XChaCha20-Poly1305` AEAD, `AES-256-GCM-SIV` / 192-bit SIV filename ciphers, SuperBlock `header_mac`. |
| `src/session.rs` | `OifsSession`: Process-level session registry (`get_or_open`), Master/Proxy dispatch, `scrub`, epoch failover. |
| `src/shared_lock.rs` | Cross-platform byte-range locking (`F_OFD_SETLK` / `F_SETLK`), `fstatfs` network FS detection, 64-shard `InodeLeaseTable`, `ProcessVolumeRegistry`, and 4 Kani proofs. |
| `src/shared_volume.rs` | Daemonless lock-free/sharded `SharedVolume`, `SharedFileReader` (`Send + Sync`), `SharedFileWriter` (`Send + !Sync`), direct 256B inode I/O, optimistic CRC32C+`generation` path walks, 2-Phase CoW (`> 64 KiB`), `reclaim_orphan_blocks`, `SharedVolumeMetrics`, and 1 Kani proof. |
| `src/shared_pool.rs` | 64-shard bounded-FD `SharedImagePool` (`SharedPoolConfig`, `SharedPoolStats`) with Second-Chance Clock eviction, out-of-lock drops, busy-lease protection, and 1 Kani proof. |
| `crates/oifs-verified-{bitmap,sst,journal,extents,lock}/` | Five `#![no_std]` Verus-verified production crates directly linked by `oifs` (209 verified items, 0 errors, zero `assume`/`admit`/`external_body`): bitmap scanners (`91`), `OIFSSST2` parser/comparator (`37`), `JournalRing`/epoch state machine (`15`), contiguous run coalescer + 3-tier indirect block planner (`45`), and byte-range lock geometry + inode lease state machine (`21`). |
| `src/ipc.rs` | `IpcServer`, `IpcClient`, length-prefixed binary framing, challenge-response auth, master-epoch fencing, connection pooling. |
| `src/ffi.rs` | C-compatible dynamic library bindings (`include/oifs.h`), `oifs_open_read_only`/`oifs_is_read_only`, `oifs_fuse_dispatch_frame`, `oifs_rename`, `oifs_clone_image`/`oifs_transfer_file_to`/`oifs_splice_range_to`, `oifs_ls_dir`/`oifs_stat`/`oifs_exists`, Auto-Grow/`grow`/`resize`/`vacuum`, `OIFSWriteBatch`, Zstd dict registry & training, SIMD filter writes, online maintenance, metrics, Arc-pinned sessions, zero-copy mmap views, `OIFSAsyncFuture` drop-barrier, and callback APIs. |
| `src/fuse.rs` | Pure-Rust cross-platform Linux & macOS FUSE Kernel Protocol (ABI v7.28) & VFS engine (`OifsFuseFs`, `OifsFuseState`, `FuseMountOptions`, `FuseAbiPlatform`, `FuseHandleTable`, `serve_fuse_fd`, `serve_stream`, `SCM_RIGHTS`, dynamic `max_write` negotiation, `FUSE_RENAME`/`RENAME2`, `xattr`/`FUSE_LSEEK`, UTF-8 NFD→NFC normalization, macOS Finder metadata storm filter, 3 Kani proofs). |
| `src/nfs.rs` | Pure-Rust local loopback NFSv3 Server (`OifsNfsFs`, `OifsNfsServer`, `NfsMountOptions`, `NfsFileHandle`, `XdrReader`/`XdrWriter`, ONC RPC v2 TCP record marking, MOUNT v3 + 18 NFS v3 procedures, `mount_os_nfs`/`mount_and_serve_nfs`, 4 Kani proofs). |
| `include/oifs.hpp` | Header-only Modern C++17/C++20 native wrapper (`namespace oifs`: `FileSystem`, `WriteBatch`, `ReadSession`, `FileReadHandle`, `PinnableSlice`, `AsyncFuture` with C++20 `co_await`, `ByteView`, `MutableByteSpan`, `Error`). |
| `src/bin/oifs.rs` | CLI application entry point (`clap`-based), `--no-mmap` & `--read-only` flags, `mount`/`clone`/`transfer`/`cat`/`info`/`stat`/`xattr`/`keyslot`/`passwd`/`scrub`/`metrics` commands, cycle-safe recursive `ls -r` / `rm -r`. |
| `src/bin/oifs_mcp.rs` | AI Model Context Protocol (MCP) server for IDE/agent tooling (`--journal`/`--no-mmap`/`--read-only`/`--auto-grow`/`--dict`; `write_batch`, `rename_path`, `stat_path`, `resize_image`, `vacuum_image`, `configure_auto_grow`, `train_zstd_dict`/`load_zstd_dict`/`set_default_zstd_dict`, `verify_integrity`, `status`; optional `mcp` feature). |
| `tests/` | 98 integration test files covering shared-disk multi-process & bounded pool (`shared_volume_test`, `shared_pool_test`), Miri unsafe checks (`miri_unsafe_test`), Bolero property/fuzz, Shuttle DPOR concurrency, DST fault injection, KV (`kv_store_test`), columnar (`columnar_test`), metadata CRC & scrub (`metadata_crc_and_scrub_test`), Block 0 feature flags & master epoch fencing (`fencing_and_features_test`), crash-safety, WAL, auto-defrag, `FileIo` storage, `read_only_mode_test`, FUSE/NFSv3, `rename`/`transfer`, `resize`/`vacuum`/`auto_grow`, CAS/large-dir (`cas_and_large_dir_test`), `WriteBatch`/Zstd dicts/xattr/metrics, FFI/C++, IPC security, bounds/zeroed-block checks, and CLI suites. |
| `docs/cpp_and_async_api_design.md` | Architecture, trade-offs, and safety invariants for `include/oifs.hpp`, C FFI zero-copy sessions, Async Inline Fast-Path, and Group-Commit writes. |
| `docs/metadata_wal_design.md` | Metadata WAL specification, v3 33-block layout, durability modes, and crash-recovery guarantees. |
| `docs/nfs_mount_design.md` | Pure-Rust local loopback NFSv3 Server design (zero-kext macOS/Linux mounting, ONC RPC v2/XDR, MOUNT v3 + NFS v3). |
| `docs/cross_image_reflink_design.md` | Cross-image fast transfer & CoW reflink design (`FICLONERANGE` -> `copy_file_range` -> raw compressed block transfer, whole-image `clonefile`/`FICLONE`). |

---

## 4. Key Architectural Patterns & Invariants

1. **Lock Hierarchy & Concurrency**:
   - `DiskManager` wraps `Arc<RwLock<DiskManagerInner>>` and a dedicated `sync_mutex: Arc<Mutex<()>>`.
   - Read operations (`read_data`, `read_at`, `lookup`, `stat`, `list_dir`, `resolve_path`, `flush`, `flush_async`) acquire `.read()` locks.
   - Flush operations (`flush`, `flush_async`) hold `sync_mutex` to serialize physical `msync` calls, but only hold `inner.read()`, allowing all concurrent readers to proceed without latency spikes.
   - Write operations (`create_file`, `mkdir`, `delete_file`, `write_data`) hold `inner.write()` only during Stage 3 commit after Stage 1 read inspection and Stage 2 lock-free CPU processing.
   - **Every metadata mutation must be journaled on a journaled image.** A transaction left pending in the ring becomes stale the moment an unjournaled path touches the same metadata, and recovery will replay the old post-image over the newer change. All journaled paths stage through `AllocSim` so every allocated id is known before the image is touched.
   - Inside `DiskManagerInner`, `inode_cache`, `dir_cache`, and `chunk_read_cache` have their own fine-grained `RwLock`s.
   - **Rule**: Never hold an inner write lock while requesting an outer lock (prevent deadlocks).
   - **Lock poisoning**: use `crate::lock_unpoisoned(&m)` for locks guarding reconstructible in-memory state (caches, registries, serialization-only mutexes). Do **not** return a stateful resource to a shared pool if a panic mid-critical-section could leave it inconsistent: `IpcClient` checks sockets out via `CheckedOutStream` so a panic or I/O error between `write_framed` and `read_framed` closes and discards the desynchronized stream instead of returning it to `idle`.
2. **Zero-Copy Inode & Directory Caching**:
   - `inode_cache`: 32-shard bounded `BoundedInodeCache` (`FxHashMap` + Second-Chance Clock order, capacity 2048). Eviction drops **one** unreferenced entry; it never clears the whole cache.
   - `dir_cache`: 32-shard `ShardedDirCache` (`FxHashMap<u64, DirIndex>` per shard) storing per-directory entry name-to-inode mappings. Negative lookups trigger out-of-lock complete indexing without stalling other directories.
   - **Note**: inodes are persisted through `src::inode_format`, not by casting `#[repr(C)]` bytes. Format v2 writes an explicit deterministic 256-byte little-endian layout with zeroed reserved space.
3. **Multi-Process Access (`SharedVolume` / `SharedImagePool` vs. `OifsSession`)**:
   - Prefer `SharedVolume` / `SharedImagePool` for high-concurrency multi-process or shared-disk (Local/NFS/Lustre) workloads across many images.
   - Use `OifsSession::get_or_open(...)` for legacy Master-Proxy IPC callers (maintenance mode); it canonicalizes paths, coordinates whole-file locking, and shares Master instances within the same process.
4. **Backward Compatibility**:
   - OIFS images created under v1 (single-block directories where `inode.size == 0`) remain transparently readable and upgrade on the fly to multi-block format.
   - **Inode format v1** (packed `bincode` records) images remain readable *and writable*; they keep writing v1 until `oifs migrate` upgrades them, so an image never holds a mix of encodings by accident.
   - `SuperBlock.format_version` selects the inode decoder family. `migration_cursor` makes a partially-applied migration an explicit, resumable state rather than an ambiguous one.

---

## 5. Development & Testing Commands

```bash
# 0. One-click comprehensive pre-release verification (fmt, clippy, build, test,
#    shuttle, the full parallel Kani suite and the LLVM coverage report)
./scripts/release_check.sh
./scripts/release_check.sh --quick   # Fast run (skips Kani, Shuttle & coverage)

# 1. Compile in debug and release modes
cargo build
cargo build --release

# 2. Run all standard unit and integration tests (98 integration test files)
cargo test --release

# 2b. Run integration suites under pure pread/pwrite StorageMode::FileIo (no mmap)
OIFS_STORAGE_MODE=pread cargo test --release --test transfer_test --test rename_test --test fuse_test --test cpp_api_test --test read_only_mode_test --test async_and_ffi_test --test file_io_storage_test --test session_and_cache_test --test journal_test --test integration_test

# 3. Run multi-block directory performance benchmark
cargo test --release --test dir_bench -- --ignored --nocapture

# 3b. Run the metadata WAL benchmarks (journaled vs legacy, durability-mode cost, flush cost)
cargo test --release --test journal_bench -- --ignored --nocapture -- --test-threads=1

# 3c. Run the seekable, cache coherence, and SIMD filter benchmarks
cargo test --release --test cache_coherence_and_simd_filter_test -- --ignored --nocapture --test-threads=1

# 3d. Run the background auto-defragmentation coordinator tests
cargo test --release --test auto_defrag_test

# 3e. Run the IPC framing / transport security tests
cargo test --release --test ipc_frame_test --test ipc_security_test

# 3f. Run Bolero property & fuzz test suite
cargo test --release --test bolero_fuzz_test

# 4. Run Shuttle randomized concurrency permutation tests
cargo test --test shuttle_concurrency_test

# 5. Run Kani formal verification proofs (all 192 proofs) and CI fast subset (34 harnesses)
cargo kani --lib
./scripts/kani_fast_check.sh fast

# 5a. Run unbounded Verus proofs (5 #![no_std] crates, 209 verified items), TLA+ (3 specs),
#     Sanitizers (ASan/LSan/UBSan/TSan), and Miri UB checks
./scripts/verus_check.sh
./scripts/tla_check.sh
./scripts/sanitizer_check.sh asan && ./scripts/sanitizer_check.sh tsan
./scripts/miri_check.sh

# 5b. Run the Kani proofs in parallel (one CBMC process per harness).
#     NOTE: -j REQUIRES --output-format=terse, otherwise cargo-kani errors out.
#     Tune -j to available cores *and* RAM: each harness runs its own CBMC process.
cargo kani --lib -j 4 --output-format=terse

# 6. Run a specific Kani proof harness
cargo kani --harness proof_get_block_checked_arithmetic_prevents_wrap_around

# 7. Check formatting and clippy
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

---

## 6. Guidelines for Making Changes

- **Preserve Formal Proofs**: If you alter `BlockPath`, bitmap scanning, directory block headers, or superblock layout, update and run the corresponding Kani proof harnesses (`cargo kani`).
- **Endianness Portability**: All on-disk numbers are strictly Little-Endian (`to_le_bytes()` / `from_le_bytes()`). Never use native-endian binary casts for on-disk data.
- **No Internal Task Codes in Code/Docs**: Keep comments, tests, `CHANGELOG.md`, and `AGENTS.md` free of internal phase/ticket/milestone labels; use clear technical descriptions instead.
- **Verification Rule (`.agent/rules/cargo_test_verification.md`)**:
  - Always verify that the exit code of `cargo test` is 0.
  - Check for `FAILED` or `test result: FAILED` in stdout.
  - If you touch `DiskManager` or `OifsSession` APIs, check `tests/` for any stale signatures and fix them immediately.
