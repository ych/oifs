---
type: architecture
title: Architecture Overview
description: High-level system map showing owned subsystems, runtime domains, and cross-system data flows for OIFS.
tags: [architecture, overview, storage-engine, wal, encryption, compression, reflink, fuse, nfs, ffi, mcp, cli, columnar, kv, shared-disk]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-32f1512ef9415ecb8e7277f7
    resource: repo://src/keyslot.rs
  - id: openwiki-source-ed8bf05e307c6278442542c2
    resource: repo://src/lib.rs
  - id: openwiki-source-3631336be3d6ebf7c8d4dd97
    resource: repo://src/nfs.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Architecture Overview

OIFS (O's Inode File System) is a high-performance, embedded, multi-process inode filesystem engine implemented in Rust. It delivers crash-resilient storage, fine-grained concurrency, military-grade AEAD encryption, scientific data pre-compression filters, pluggable asynchronous I/O engines, a native Model Context Protocol (MCP) server for AI agents, a zero-external-C-dependency FUSE kernel protocol implementation (ABI v7.28), a stable C/C++ FFI interface, a pure-Rust NFSv3 loopback server, an embedded MVCC key-value store, columnar numeric storage, and cross-image fast transfer/splice/cloning capabilities — all packaged in a single portable `.img` container file.

> 🌐 **Interactive Architecture & Specs**: [https://ych.github.io/oifs/](https://ych.github.io/oifs/)  
> 📦 **Source Repository**: [https://github.com/ych/oifs](https://github.com/ych/oifs)

## System Context Diagram

```mermaid
flowchart TB
    subgraph Clients["Client Interfaces"]
        RustAPI["Rust API<br/>`DiskManager`, `OifsSession`, `OifsAsyncTask`"]
        CFFI["C/C++ FFI<br/>`oifs.h` / `oifs.hpp` / `co_await`"]
        FUSE["Pure-Rust FUSE<br/>ABI v7.28 Linux/macOS"]
        NFS["Pure-Rust NFSv3<br/>Loopback TCP Mount"]
        CLI["CLI Tool<br/>`oifs` binary"]
        MCP["MCP Server<br/>`oifs_mcp` for AI Agents"]
        SharedVol["Shared Volume API<br/>`SharedVolume` + `SharedImagePool`"]
    end

    subgraph Coordination["Multi-Process Coordination"]
        Session["Session Registry<br/>`OifsSession` (Direct/Remote)"]
        IPC["IPC Transport<br/>UDS Local / TCP Network<br/>Active Ping Probe"]
        SharedLock["Shared Lock Coordinator<br/>fcntl byte-range + WAL v2"]
    end

    subgraph Engine["Storage Engine (DiskManager)"]
        Cache["Inode & Dir Caches<br/>32-shard Fibonacci Hash"]
        Pipeline["Out-of-Lock Pipeline<br/>Delta/Shuffle/BitShuffle → Zstd → XChaCha20-Poly1305 / XAES-256-GCM"]
        Transfer["3-Tier Cross-Image Transfer<br/>Reflink → copy_file_range → Raw Blocks"]
        WAL["Metadata WAL Journal v2<br/>CRC32C, 128 KiB Ring, Ordered Mode"]
        Defrag["Auto Defrag Coordinator<br/>WAL-atomic In-Place Defrag"]
        IoEngine["Pluggable I/O Engine<br/>Mmap / Pread / io_uring"]
        KV["Embedded MVCC KV Store<br/>LSM-lite + Columnar"]
    end

    subgraph Storage["Dual Storage Engine (Single .img Container)"]
        Mmap["StorageMode::Mmap<br/>memmap2::MmapMut<br/>Zero-Copy MAP_SHARED"]
        MmapRO["StorageMode::MmapReadOnly<br/>memmap2::Mmap<br/>PROT_READ Only"]
        FileIo["StorageMode::FileIo<br/>pread/pwrite + 64-shard<br/>DataPageCache + 16-shard MetadataCache"]
    end

    Clients --> Session
    Clients --> SharedVol
    Session --> IPC
    Session --> Engine
    SharedVol --> SharedLock
    SharedLock --> Engine
    IPC --> Engine
    Engine --> Cache
    Cache --> Pipeline
    Cache --> Transfer
    Cache --> KV
    Pipeline --> WAL
    Pipeline --> IoEngine
    WAL --> Storage
    Transfer --> Storage
    Defrag -.-> WAL
    Defrag -.-> Engine
    IoEngine --> Storage
```

*Diagram: OIFS system context showing client interfaces, coordination layer, storage engine pipeline with embedded KV, pluggable I/O engine, dual storage backends, and shared-disk multi-process API.*

---

## Core Design Principles

| Principle | Description |
|-----------|-------------|
| **Single-Image Container** | All filesystem metadata (superblock, inodes, directories, bitmaps, WAL journal, keyslot table) and file data stored contiguously in one host file. |
| **Block-Oriented Layout** | Fixed 4 KiB block size with extent-based indexing (direct, single/double/triple indirect) supports files up to 513 GB. |
| **Pluggable I/O Engine** | Decouples payload block access from memory mapping via configurable backends: `Mmap` (default), `Pread`, Linux `io_uring`. |
| **Out-of-Lock Pipeline** | Compression → encryption executes outside metadata locks for parallelism. |
| **Multi-Process Coordination** | Master/Proxy IPC with fcntl locking, UDS (Local) or TCP + rendezvous file (Network), challenge-response auth. |
| **Daemonless Shared-Disk** | `SharedVolume` + `SharedImagePool` provide lock-free multi-process access over NFS/Lustre/local FS without a daemon. |
| **Zero-Unsafe FUSE/NFS** | Pure-Rust kernel protocol implementations with zero C dependencies and zero kernel extensions. |

---

## Subsystem Map

OIFS v1.11.0 (Edition 2024) declares **25 core subsystems** in `src/lib.rs` plus internal `sync`, all operating on a uniform **4096-byte block size** (`BLOCK_SIZE`).

| Subsystem | Source File | Primary Responsibility |
|-----------|-------------|------------------------|
| **allocator** | `src/allocator.rs` | Block/inode bitmap allocation with Fibonacci-hash free-block hints |
| **auto_defrag** | `src/auto_defrag.rs` | Background WAL-atomic in-place defragmentation coordinator |
| **bitmap** | `src/bitmap.rs` | Bitmap operations with multi-block v3 layout support |
| **columnar** | `src/columnar.rs` | Columnar numeric storage with ZoneMap pruning, row-group encoding |
| **directory** | `src/directory.rs` | Directory entry encoding/decoding, hash-indexed blocks, large dir support |
| **disk** | `src/disk.rs` | `DiskManager`: main filesystem API, inode lifecycle, read/write, transactions |
| **encryption** | `src/encryption.rs` | Argon2id KDF, XChaCha20-Poly1305 / XAES-256-GCM, BLAKE2b domain separation |
| **ffi** | `src/ffi.rs` | Stable C/C++ FFI: 3-state version handshake, async `co_await` wrappers |
| **filters** | `src/filters.rs` | SIMD pre-compression filters: Delta, Shuffle, BitShuffle, Zstd dict |
| **fuse** | `src/fuse.rs` | Pure-Rust FUSE ABI v7.28: Linux/macOS, zero-copy, read-only enforcement |
| **inode** | `src/inode.rs` | 256-byte on-disk inode v2, extent pointers (direct/indirect up to triple) |
| **inode_format** | `src/inode_format.rs` | Inode serialization v2, CRC32C integrity, extent encoding helpers |
| **io_adapters** | `src/io_adapters.rs` | `FileReadCursor`, `SharedFileCursor`, `SharedWriteCursor` adapters |
| **io_engine** | `src/io_engine.rs` | Pluggable backends: Mmap, Pread, IoUring (Linux ≥ 5.15) |
| **ipc** | `src/ipc.rs` | Master/Proxy IPC: UDS Local, TCP Network, auth, failover, ping probe |
| **journal** | `src/journal.rs` | WAL v2: CRC32C ring buffer (128 KiB), ordered metadata transactions |
| **keyslot** | `src/keyslot.rs` | Block 0 keyslot table (KEK→DEK), Argon2id params, multi-key support |
| **kv** | `src/kv/` | Embedded MVCC KV: LSM-lite, SST, WAL, snapshots, iterators |
| **metrics** | `src/metrics.rs` | Latency histograms, cache counters, operation throughput |
| **nfs** | `src/nfs.rs` | Pure-Rust NFSv3 loopback: ONC RPC v2, XDR, MOUNT v3, stateless handles |
| **open_options** | `src/open_options.rs` | Builder pattern for `DiskManager` construction |
| **session** | `src/session.rs` | `OifsSession`: Standalone/Local/Network modes, process-wide registry |
| **shared_lock** | `src/shared_lock.rs` | Byte-range fcntl locks, coherence modes, write lease protocol |
| **shared_pool** | `src/shared_pool.rs` | `SharedImagePool`: multi-image connection pooling, LRU eviction |
| **shared_volume** | `src/shared_volume.rs` | Daemonless shared-disk API: `SharedVolume`, `SharedFileReader/Writer` |
| **storage** | `src/storage.rs` | Dual backend: `Mmap` (zero-copy) vs `FileIo` (pread/pwrite + caches) |
| **superblock** | `src/superblock.rs` | v3 layout: multi-block bitmaps, journal region, feature flags, fencing |
| **xattr** | `src/xattr.rs` | Extended attributes: 4 KiB blocks, CRC32C, per-inode |
| **zstd_pool** | `src/zstd_pool.rs` | Zstd compression pool with dictionary registry |
| **sync** (pub(crate)) | `src/lib.rs` | Lock poisoning recovery, EINTR retry, Fibonacci hasher, cache padding |

---

## Runtime Domains

### 1. Direct (Single-Process) — `DiskManager` / `OifsSession::Direct`
- Opens image in `StorageMode::Mmap` (default) or `FileIo`
- Zero IPC overhead; direct `mmap` or `pread`/`pwrite` access
- Full mutation API: `WriteBatch`, `create_file`, `rename`, `defrag`, `kv` tables

### 2. Master/Proxy IPC — `OifsSession::Remote` + `IpcServer`
- **Local**: Unix Domain Socket in `$XDG_RUNTIME_DIR/oifs-<uid>/oifs/` (0700 perms)
- **Network**: TCP + `.image.master` rendezvous file (address, PID, auth token)
- Challenge-response auth using BLAKE2b-512 MAC over nonce
- Active ping probe (clock-free) detects master liveness for NFS/Lustre failover
- Transparent reconnection with fallback to `dm_fallback` if master restarts

### 3. Daemonless Shared-Disk — `SharedVolume` + `SharedImagePool`
- `StorageMode::FileIo` only (no `mmap`, no sidecar files)
- Optimistic CRC32C + `inode.generation` directory lookup
- 64-shard page cache keyed by `(inode_id, generation, logical_block)`
- Level-1 shared read lease (refcounted) on 256-byte inode slot
- Level-2 exclusive write lease (kernel `F_WRLCK` on inode slot range)
- Two-phase CoW for writes > 64 KiB: reserve → stream data+indirects → atomic WAL commit
- Works over Local FS, NFS, Lustre without a lock daemon

### 4. Kernel Mount Frontends
- **FUSE**: `OifsFuseFs` — ABI v7.28, Linux `/dev/fuse` + macOS FUSE-T/macFUSE/osxfuse
  - Single FD multiplexes all open handles (`fh`) via `FuseHandleTable`
  - NFD→NFC filename normalization, macOS Finder metadata storm filtering
- **NFSv3**: `OifsNfsServer` — Loopback TCP (127.0.0.1), no `rpcbind` required
  - 16-byte stateless handles: `[fs_generation:u64 LE, inode_id:u64 LE]`
  - Multiplexes MOUNT v3 (100005) + NFS v3 (100003) on single port
  - Full parity: encryption, compression, atomic rename, read-only enforcement

### 5. Embedded Interfaces
- **MCP**: `oifs_mcp` binary (feature `mcp`) — stdio JSON-RPC for AI agents
  - Bounded reads (256 KiB default, 4 MiB hard cap) to prevent token drain
  - Paginated directory listings (500 default, 5k cap)
  - Auto-grow with 16 GiB ceiling
- **FFI**: `liboifs.so` / `liboifs.dylib` (`cdylib`) + `oifs.h` / `oifs.hpp`
  - Version handshake: `oifs_check_version` → OK/WARN/ERR
  - `oifs_loaded_path` for runtime introspection
  - C++ `co_await` coroutine wrappers via `oifs_async_submit` / `oifs_async_poll`
- **CLI**: `oifs` binary (feature `cli`) — full filesystem administration

---

## On-Disk Layout (v3, `format_version = 3`)

```
Block 0 (4 KiB): SuperBlock + FeatureFlagsHeader (128..192) + MasterFencingSlot (192..256) + KeyslotTable (256..4095)
Block 1..N:      Inode Bitmap (multi-block, sized to inode_count)
Block N+1..M:    Data Bitmap (multi-block, sized to data area)
Block M+1..M+J:  Journal Region (J = 0 or JOURNAL_RESERVED_BLOCKS = 32 blocks = 128 KiB)
Block M+J+1..K:  Inode Table (256-byte slots, 16 per block)
Block K+1..end:  Data Blocks (4 KiB each)
```

- **Multi-block bitmaps**: Scales beyond 128 MiB (v1/v2 limit)
- **Journal region**: Between data bitmap and inode table; CRC32C ring buffer
- **Keyslot table**: 3840 bytes in Block 0 for KEK→DEK separation, persisted Argon2id params
- **Feature flags**: `incompat_flags` at bytes 128..192 for forward-compatible layout evolution
- **Master fencing**: Monotonic epoch at bytes 192..256 prevents split-brain in multi-process

---

## Data & Control Flows

### Write Path (Out-of-Lock Pipeline)
```
Application → WriteBatch / DiskManager.write_at
    │
    ├─► Stage 1 (Metadata Lock): Allocate blocks, update inode extents, dir entries
    │       └─► WAL: Record MetadataOp (inode, dir, bitmap) with CRC32C
    │
    ├─► Stage 2 (No Lock): Compression Pipeline
    │       Filter: Delta → Shuffle → BitShuffle (SIMD) → Zstd (level 1–19)
    │       Encryption: XChaCha20-Poly1305 (default) / XAES-256-GCM (hardware)
    │       Nonce: BLAKE2b-512 keyed by per-file subkey + block index
    │
    └─► Stage 3 (Metadata Lock): Commit WAL, flush async ranges (DurabilityMode)
            └─► IoEngine: Mmap (msync) / Pread (pwrite) / io_uring (SQE)
```

### Read Path
```
Application → DiskManager.read_at / ReadSession / SharedFileReader
    │
    ├─► Inode Cache (32-shard FxHashMap) → Extent List
    │
    ├─► Chunk Read Cache (seekable 64K) / Decoded Blob Cache (stream)
    │
    ├─► IoEngine: Mmap (direct pointer) / Pread (coalesced extents) / io_uring
    │
    └─► Decrypt → Decompress → Unfilter → Return
```

### Cross-Image Transfer (3-Tier)
```
TransferOptions { reflink, copy_file_range, raw }
    │
    ├─► Tier 1: reflink (FICLONE / FICLONERANGE) — instant, CoW
    │
    ├─► Tier 2: copy_file_range — kernel zero-copy, no user buffer
    │
    └─► Tier 3: Raw block streaming — logical run iteration, extent-aware
```

---

## Key Invariants & Failure Semantics

| Invariant | Enforcement |
|-----------|-------------|
| **Crash consistency** | WAL v2 ordered mode: metadata ops durable before data blocks; `fsync` on commit |
| **Encryption integrity** | AEAD tags verified on every read; BLAKE2b-512 synthetic IV prevents nonce reuse |
| **Multi-process exclusion** | Block 0 master fencing epoch + fcntl byte-range locks on inode slots |
| **Generation conflict detection** | Per-inode `write_gen` counter (4096-slot ring) + `inode.generation` on disk |
| **Stale master detection** | Active ping probe (TCP/UDS) + Block 0 epoch comparison on each mutation |
| **Read-only enforcement** | `DurabilityMode` + `read_only` flag checked at every mutation entry point |
| **OOM safety** | Bounded caches (inode 32-shard, dir 32-shard, page 64-shard), streaming for large I/O |

---

## Extension Points

| Extension Point | Mechanism |
|-----------------|-----------|
| **Custom compression filters** | Implement `FilterType` trait, register via `FilterPipeline` |
| **Zstd dictionaries** | `ZstdDictRegistry::register(dict_id, bytes)` per mount |
| **Additional I/O engines** | Implement `IoBackend` trait, register in `IoEngine::new()` |
| **Columnar encodings** | Add `ColumnEncoding` variants to `columnar.rs` |
| **KV table types** | Extend `KvOptions` / `KvTable` in `kv/` crate |
| **FFI surface** | Add functions to `ffi.rs` with `#[no_mangle]` + C++ wrappers in `oifs.hpp` |
| **MCP tools** | Add `#[tool]` functions to `OifsMcpServer` in `src/bin/oifs_mcp.rs` |

---

## Configuration & Operations

| Interface | Configuration Method |
|-----------|---------------------|
| **Storage backend** | `OpenOptions::storage_mode(StorageMode)` or `OIFS_STORAGE_MODE=pread` |
| **Durability** | `OpenOptions::durability(DurabilityMode)`: Lazy / RangeAsync / Strict / LegacyWholeMmapAsync |
| **Auto-grow** | `DiskManager::set_auto_grow(AutoGrowConfig)` or `OpenOptions::auto_grow` |
| **Compression** | `CompressionMode::Auto` (default ≥8 KiB) / `Always` / `Never` / `Stream{level}` / `Seekable{chunk,level}` |
| **Encryption** | `OpenOptions::password()` + `EncryptionCipher::XChaCha20Poly1305` (default) / `XAes256Gcm` |
| **Journaling** | `OpenOptions::journal(true)` — enables WAL v2 region |
| **FUSE mount** | `OifsFuseFs::mount(mountpoint, FuseMountOptions)` — requires `/dev/fuse` access |
| **NFS mount** | `OifsNfsServer::start(port)` → `mount -t nfs -o vers=3,proto=tcp 127.0.0.1:/path <mnt>` |
| **MCP server** | `cargo run --bin oifs_mcp --features mcp -- --image agent_memory.img` |
| **CLI** | `cargo run --bin oifs --features cli -- <command>` |

---

## Focused Tests

| Test Area | Location |
|-----------|----------|
| **Filesystem integrity** | `tests/fsck_test.rs`, `tests/scrub_test.rs` |
| **Crash resilience** | `tests/journal_recovery_test.rs`, `tests/power_loss_sim_test.rs` |
| **Encryption correctness** | `tests/encryption_test.rs`, `tests/keyslot_test.rs` |
| **Compression pipeline** | `tests/compression_test.rs`, `tests/seekable_compression_test.rs` |
| **FUSE conformance** | `tests/fuse_test.rs` (linux_abi, macos_abi, xattr, readdir) |
| **NFSv3 protocol** | `tests/nfs_test.rs` (MOUNT, LOOKUP, READ, WRITE, RENAME, ACCESS) |
| **Multi-process IPC** | `tests/ipc_test.rs` (local, network, failover, auth) |
| **Shared-disk** | `tests/shared_volume_test.rs` (coherence, leases, CoW, NFS/Lustre) |
| **Columnar storage** | `tests/columnar_test.rs` (zone_map, encoding, predicate pushdown) |
| **KV store** | `tests/kv_test.rs` (MVCC, snapshots, compaction, iterators) |
| **Property/Fuzz** | `tests/fuzz/*.rs` (bolero + libfuzzer/AFL/honggfuzz/Kani) |

---

## Version & Layout Summary

| Property | Value |
|----------|-------|
| **Crate version** | 1.11.0 |
| **Rust edition** | 2024 |
| **On-disk format** | v3 (`format_version = 3`) |
| **Block size** | 4096 bytes |
| **Max file size** | 513 GB (triple indirect) |
| **Max inodes** | 32,768 (per bitmap block × 8 blocks) |
| **Journal size** | 128 KiB (32 blocks) ring buffer |
| **Keyslot table** | 3840 bytes in Block 0 (bytes 256–4095) |
| **FUSE ABI** | v7.28 |
| **NFS version** | v3 (RFC 1813) over TCP loopback |
