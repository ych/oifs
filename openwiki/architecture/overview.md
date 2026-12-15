---
type: architecture
title: Architecture Overview
description: High-level system map showing owned subsystems, runtime domains, and cross-system data flows for OIFS.
tags: [architecture, overview, storage-engine, wal, encryption, compression, reflink, fuse, nfs, ffi, mcp, cli]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-651d1fb6c9e49916a916ab51
    resource: repo://Cargo.toml
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-32f1512ef9415ecb8e7277f7
    resource: repo://src/keyslot.rs
  - id: openwiki-source-ed8bf05e307c6278442542c2
    resource: repo://src/lib.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

# Architecture Overview

OIFS (O's Inode File System) is a high-performance, embedded, multi-process inode filesystem engine implemented in Rust. It delivers crash-resilient storage, fine-grained concurrency, military-grade AEAD encryption, scientific data pre-compression filters, pluggable asynchronous I/O engines, a native Model Context Protocol (MCP) server for AI agents, a zero-external-C-dependency FUSE kernel protocol implementation (ABI v7.28), a stable C/C++ FFI interface, a pure-Rust NFSv3 loopback server, and cross-image fast transfer/splice/cloning capabilities — all packaged in a single portable `.img` container file.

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
    end

    subgraph Coordination["Multi-Process Coordination"]
        Session["Session Registry<br/>`OifsSession` (Direct/Remote)"]
        IPC["IPC Transport<br/>UDS Local / TCP Network<br/>Active Ping Probe"]
    end

    subgraph Engine["Storage Engine (DiskManager)"]
        Cache["Inode & Dir Caches<br/>32-shard Fibonacci Hash"]
        Pipeline["Out-of-Lock Pipeline<br/>Delta/Shuffle/BitShuffle → Zstd → XChaCha20-Poly1305 / XAES-256-GCM"]
        Transfer["3-Tier Cross-Image Transfer<br/>Reflink → copy_file_range → Raw Blocks"]
        WAL["Metadata WAL Journal<br/>CRC32C, 128 KiB Ring, Ordered Mode"]
        Defrag["Auto Defrag Coordinator<br/>WAL-atomic In-Place Defrag"]
        IoEngine["Pluggable I/O Engine<br/>Mmap / Pread / io_uring"]
    end

    subgraph Storage["Dual Storage Engine (Single .img Container)"]
        Mmap["StorageMode::Mmap<br/>memmap2::MmapMut<br/>Zero-Copy MAP_SHARED"]
        MmapRO["StorageMode::MmapReadOnly<br/>memmap2::Mmap<br/>PROT_READ Only"]
        FileIo["StorageMode::FileIo<br/>pread/pwrite + 64-shard<br/>DataPageCache + 16-shard MetadataCache"]
    end

    Clients --> Session
    Session --> IPC
    Session --> Engine
    IPC --> Engine
    Engine --> Cache
    Cache --> Pipeline
    Cache --> Transfer
    Pipeline --> WAL
    Pipeline --> IoEngine
    WAL --> Storage
    Transfer --> Storage
    Defrag -.-> WAL
    Defrag -.-> Engine
    IoEngine --> Storage
```

*Diagram: OIFS system context showing client interfaces, coordination layer, storage engine pipeline, pluggable I/O engine, and dual storage backends.*

---

## Core Design Principles

| Principle | Description |
|-----------|-------------|
| **Single-Image Container** | All filesystem metadata (superblock, inodes, directories, bitmaps, WAL journal, keyslot table) and file data stored contiguously in one host file. |
| **Block-Oriented Layout** | Fixed 4 KiB block size with extent-based indexing (direct, single/double/triple indirect) supports files up to 513 GB. |
| **Pluggable I/O Engine** | Decouples payload block access from memory mapping via configurable backends: `Mmap` (default), `Pread`, Linux `io_uring`. |
| **Out-of-Lock Pipeline** | Compression → encryption executes outside metadata locks for parallelism. |
| **Multi-Process Coordination** | Master/Proxy IPC with fcntl locking, UDS (Local) or TCP + rendezvous file (Network), challenge-response auth. |
| **Zero-Unsafe FUSE/NFS** | Pure-Rust kernel protocol implementations with zero C dependencies and zero kernel extensions. |

---

## Feature-Gated Subsystems

OIFS uses Cargo features to keep the default dependency surface small:

| Feature | Subsystem | Description |
|---------|-----------|-------------|
| `cli` (default) | CLI binary | `oifs` command-line tool with create/put/get/ls/tree/fsck/defrag/clone/transfer/mount |
| `io_uring` (default) | `io_engine::IoBackend::IoUring` | Linux `io_uring` async payload-read backend; auto-fallback to `Pread` on unsupported kernel/seccomp/feature-disabled |
| `mcp` | MCP server (`oifs_mcp` binary) | JSON-RPC over stdio for AI agents (Claude Desktop, Cursor); requires `rmcp` 0.16, `tokio`, `schemars` |
| `blosc2` | `filters::blosc2_compress` / `blosc2_decompress` | Native C-Blosc2 interop for arbitrary filters/codecs; OIFS ships its own pure-Rust pipeline so C library is opt-in |

The `fuse`, `nfs`, `journal`, `encryption`, `keyslot`, `sync`, `metrics`, `kv`, `xattr`, `allocator`, `auto_defrag`, `bitmap`, `directory`, `disk`, `filters`, `inode`, `inode_format`, `io_engine`, `ipc`, `keyslot`, `session`, `storage`, `superblock`, `zstd_pool` subsystems are **always available** (not feature-gated).

---

## Crate Structure & Public API Surface

`src/lib.rs` declares **23 core subsystems** (plus `sync` as `pub(crate)`) and re-exports the public API:

```rust
pub mod allocator;        // Block allocation (bitmap + extent allocator)
pub mod auto_defrag;      // Background automatic defragmentation coordinator
pub mod bitmap;           // Zero-copy bitmap operations & analysis
pub mod directory;        // Directory entry encoding / B-tree layout
pub mod disk;             // DiskManager: main engine façade
pub mod encryption;       // AEAD key hierarchy, KDF, domain-separated subkeys
pub mod ffi;              // C/C++ FFI bindings (opaque handle, thread-local errors)
pub mod filters;          // SIMD Delta / Shuffle / BitShuffle pre-compression
pub mod fuse;             // Pure-Rust FUSE ABI v7.28 VFS engine
pub mod inode;            // In-memory inode representation
pub mod inode_format;     // On-disk v2 fixed 256-byte inode record format
pub mod io_engine;        // Pluggable read engine (Mmap / Pread / io_uring)
pub mod ipc;              // Master-Proxy IPC (UDS Local / TCP Network)
pub mod journal;          // Metadata WAL (CRC32C, 128 KiB ring, ordered mode)
pub mod keyslot;          // KEK→DEK separation, persisted Argon2id params, PQ hooks
pub mod kv;               // Embedded key-value table (append-only log + index)
pub mod metrics;          // Prometheus-compatible metrics & latency histograms
pub mod nfs;              // Pure-Rust NFSv3 loopback server (ONC RPC / XDR)
pub mod session;          // OifsSession: Direct/Remote transparent coordination
pub mod storage;          // StorageMode::Mmap / MmapReadOnly / FileIo backends
pub mod superblock;       // On-disk layout (v1/v2/v3, multi-block bitmaps, journal)
pub mod xattr;            // Extended attributes (user. namespace)
pub mod zstd_pool;        // Thread-local Zstd compression context pool

pub(crate) mod sync;      // Writer-preferring SendRwLock, ShutdownWriter/Reader

pub const BLOCK_SIZE: usize = 4096;
```

**Key exported types**: `DiskManager`, `OifsSession`, `OifsAsyncTask`, `StorageMode`, `IoBackend`, `CompressionMode`, `EncryptionCipher`, `AutoDefragConfig`, `TransferOptions`, `SpliceOptions`, `FuseMountOptions`, `NfsMountOptions`, `JournalState`, `FragmentationStats`, `DefragStats`, `TransferStats`, `SpliceStats`, `FsckReport`, `MigrationStats`, `ResizeStats`, `VacuumStats`, `KeyslotTable`, `Argon2Params`, `KemWrapper`, `KemUnwrapper`, `KvTable`, `KvOptions`, `OifsMetricsSnapshot`.

---

## Runtime Domains

### 1. Client Interface Layer

| Interface | Entry Point | Description |
|-----------|-------------|-------------|
| **Rust API** | `DiskManager::open*` / `OifsSession::get_or_open*` | Core engine façade; async batch API via `OifsAsyncTask` |
| **C/C++ FFI** | `oifs_open`, `oifs_read_at`, `oifs_write_at`, `co_await` | Opaque `OIFSHandle`, thread-local error slots, zero-copy `PinnableSlice` |
| **FUSE** | `OifsFuseFs::mount` / `oifs mount` CLI | ABI v7.28, Linux `/dev/fuse` + macOS `macFUSE`, NFD→NFC normalization |
| **NFSv3** | `OifsNfsServer::start` / `oifs nfs` CLI | ONC RPC v2 / XDR, loopback TCP, 16-byte stateless handles |
| **MCP** | `oifs_mcp` binary (`mcp` feature) | JSON-RPC over stdio for AI agents (Claude Desktop, Cursor) |
| **CLI** | `oifs` binary (`cli` feature) | Create, put, get, ls, tree, fsck, defrag, clone, transfer, mount |

### 2. Coordination Layer (`session` + `ipc`)

| Mode | Transport | Auth | Use Case |
|------|-----------|------|----------|
| **Standalone** | Direct mmap, zero IPC | N/A | Single-process, zero overhead (default) |
| **Local** | Unix Domain Socket in `$XDG_RUNTIME_DIR/oifs-<uid>/oifs/` (owner-only `0700` perms) | Kernel peer credentials (`SO_PEERCRED` / `getpeereid`) | Multi-process on one machine |
| **Network** | TCP + `.image.master` rendezvous file in the image directory (contains address, PID, auth token) | Challenge-response with 32-byte nonce + BLAKE2b-512 MAC (domain `oifs.kdf.v2.ipc.auth.blake2b`) | NFS/Lustre clusters, multi-node |

**Session registry**: Process-wide `HashMap<PathBuf, OifsSession>` keyed by canonical path; `OifsSession::Direct` holds `Arc<DiskManager>` + optional `Arc<IpcServer>`, `OifsSession::Remote` holds `Arc<RwLock<Arc<IpcClient>>>` with auto-failover to local `DiskManager` fallback.

### 3. Storage Engine (`DiskManager`)

**In-Memory Caches**
- **Inode cache**: 32 shards, Fibonacci hash (`INODE_CACHE_CAPACITY = 8192`), per-shard `RwLock`, generation counter for O(1) invalidation
- **Directory cache**: 32 shards, same hash, stores `Vec<DirectoryEntry>`
- **Payload caches**: Per-inode compressed extent map cache (seekable 64K) + indirect block cache

**Out-of-Lock Pipeline** (applied to payload blocks on write, reversed on read):
1. **SIMD Filters** (`filters`): Delta (1/2/4/8-byte), Shuffle (byte reorder), BitShuffle (bit transpose) — auto-selected per chunk
2. **Zstd** (`zstd_pool`): Seekable 64 KiB frames (independent chunks) or stream mode; thread-local compression contexts
3. **AEAD Encryption** (`encryption`): XChaCha20-Poly1305 (v1/v2) or XAES-256-GCM (v3, C2SP construction) with inode-bound AAD

**Metadata WAL Journal** (`journal`):
- CRC32C per record, 128 KiB ring buffer (32 blocks × 4 KiB) between data bitmap and inode table (v3 layout)
- Ordered mode: payload flush → journal commit → metadata checkpoint
- Deferred checkpointing with batched `WriteInode`/`AllocBlock`/`FreeBlock` records

**Auto Defragmentation Coordinator** (`auto_defrag`):
- Background daemon thread measuring fragmentation ratio `(free_runs - 1) / (free_blocks - 1)`
- Triggers when ratio exceeds threshold (default 0.25), min free blocks guard, configurable interval (default 300s)
- WAL-atomic in-place defrag: payload moves ordered before metadata, batched WAL commits
- Runs on write lock, serializes against mutations

**3-Tier Cross-Image Transfer** (`disk::transfer`):
| Tier | Mechanism | Condition |
|------|-----------|-----------|
| 1. Reflink | Linux `ioctl(FICLONERANGE)` | Both images unencrypted, same filter layout, Btrfs/XFS/bcachefs/NFSv4.2/Lustre |
| 2. CopyFileRange | Linux `copy_file_range(2)` | Both unencrypted, ext4, Lustre cross-OST |
| 3. RawBlockCopy | Portable `pread`/`pwrite` of compressed extents | Both unencrypted, macOS APFS, fallback kernels |
| Fallback | Logical Reencode | Either side encrypted, mismatched filters, stream-compressed |

Also provides `splice_range_to` (sub-range copy/move with Sandwich Head/Body/Tail alignment), `punch_hole`, `collapse_range`, and whole-image `clone_image` (APFS `clonefile` / Linux `FICLONE` / standard copy).

**Pluggable I/O Engine** (`io_engine`):
- `IoBackend::Mmap` (default): `memcpy` from shared mapping
- `IoBackend::Pread`: Coalesced positional `pread(2)` per extent
- `IoBackend::IoUring` (Linux, `io_uring` feature): Batched async submission, concurrent kernel queue depth > 1
- Auto-fallback: `IoUring` → `Pread` on unsupported kernel/seccomp/feature-disabled (kernel ≥ 5.15 standard, or RHEL 9.3+ backport 5.14.0-362+)
- Environment variable `OIFS_IO_BACKEND` (`mmap`/`pread`/`io_uring`) or per-open override

### 4. Storage Backends (`storage`)

| Mode | Mechanism | Properties |
|------|-----------|------------|
| `StorageMode::Mmap` | `memmap2::MmapMut` (MAP_SHARED) | Zero-copy, 40–58 GB/s on resident pages, SIGBUS on truncation |
| `StorageMode::MmapReadOnly` | `memmap2::Mmap` (PROT_READ) | Read-only, safe on 0444 files, zero writes |
| `StorageMode::FileIo` | `pread`/`pwrite` + 64-shard DataPageCache (32 MiB default, up to 4 GiB) + 16-shard MetadataCache | 100% mmap-free, eliminates SIGBUS/unsafe, all Safe Rust |

### 5. Keyslot Architecture (`keyslot`)

- **KEK → DEK separation**: Master key encrypts a per-image Data Encryption Key (DEK) using XAES-256-GCM wrap
- **Persisted Argon2id parameters**: Per-keyslot `m_cost`, `t_cost`, `p_cost` stored in Block 0 for future-proof migration/re-tuning
- **Up to 8 active keyslots**: Password (Argon2id), Raw 256-bit key, or future X-Wing (`ML-KEM-768 + X25519`) hybrid PQ
- **IPC auth integration**: Challenge-response uses per-keyslot KDF parameters to prevent offline amplification attacks
- **Table MAC**: BLAKE2b-256 keyed integrity MAC over entire keyslot table (domain `oifs.kdf.v4.keyslot.mac.blake2b`)

### 6. Embedded Key-Value Table (`kv`)

- **Append-only log + sparse hash index** stored in dedicated inode (hidden from POSIX namespace)
- **Seekable 64 KiB chunked compression** with Zstd + pre-filters (Delta/Shuffle/BitShuffle)
- **Atomic batch writes**: `KvWriteBatch` stages mutations, commits with single journal transaction
- **Pinned range iteration**: `KvPinnedRangeIter` yields zero-copy `&[u8]` for read-heavy workloads
- **Compaction**: `compact()` rewrites active keys, reclaims space

### 7. Concurrency Primitives (`sync`)

- **`SendRwLock<T>`**: Writer-preferring read-write lock with `Send` guards (avoids POSIX thread-affinity UB when guards move across threads/tasks)
- **`ShutdownWriter` / `ShutdownReader`**: Wrapper that couples I/O handles to a global `AtomicBool` shutdown flag, enabling instant unblock of blocked `pread`/`pwrite`/`msync` without `SIGBUS` hazards

---

## On-Disk Layout (Superblock v3)

```
Block 0:          SuperBlock (format_version=3, header_mac)
Bytes 256–4095:   Keyslot Table (optional, magic OIFSKS01)
Block 1:          Inode Bitmap (multi-block, spans inode_count / 32768)
Block 1+N:        Data Bitmap (multi-block, spans data_blocks / 32768)
Block 1+N+M:      Journal Region (128 KiB ring, CRC32C per record) — v3 only
Block 1+N+M+J:    Inode Table (256-byte fixed slots, v2 format, up to 32,768 inodes)
Block 1+N+M+J+T:  Data Blocks (4 KiB each, extent-indexed)
```

**Key constants**: `BLOCK_SIZE = 4096`, `BITMAP_BLOCK_BITS = 32768`, `INODE_SLOT_SIZE = 256`, `INODE_SLOTS_PER_BLOCK = 16`, `MAX_TRACKED_INODES = 32768`, `JOURNAL_RESERVED_BLOCKS = 32` (128 KiB), `KEYSLOT_BLOCK_OFFSET = 256`, `KEYSLOT_REGION_LEN = 3840`.

**Format versions**:
- `v1` (legacy): bincode-packed inodes, single bitmap block
- `v2`: Fixed 256-byte inode slots, single bitmap block
- `v3`: Multi-block bitmaps + journal region between data bitmap and inode table + keyslot table in Block 0

**Encryption**: Argon2id KDF (m=64 MiB, t=3, p=4) → 256-bit master key → BLAKE2b-512 domain-separated subkeys for:
- Payload: XChaCha20-Poly1305 (v1/v2) / XAES-256-GCM C2SP (v3)
- Filename SIV: BLAKE2b-512 (v2)
- Filename AEAD: XChaCha20-Poly1305 (v2) / AES-256-GCM-SIV (v3)
- IPC auth: BLAKE2b-512 MAC
- Superblock MAC: BLAKE2b-256 (v3)
- Keyslot wrap: XAES-256-GCM (domain `oifs.kdf.v4.keyslot.wrap.xaes256gcm`)
- Keyslot table MAC: BLAKE2b-256 (domain `oifs.kdf.v4.keyslot.mac.blake2b`)

All keys implement `ZeroizeOnDrop`.

---

## Cross-System Data Flows

### Write Path (simplified)
```
Client (write_at)
  → DiskManager::write_at
  → Inode cache lookup / alloc
  → Out-of-lock pipeline:
      SIMD Filter → Zstd → AEAD (payload_key / aes_payload_key)
  → Block allocator (extent-based)
  → IoEngine::write (mmap / pwrite / io_uring not used for writes)
  → Journal: WriteInode + AllocBlock records (ordered)
  → Checkpoint (batched, configurable durability)
  → Storage backend flush (msync / fsync / async)
```

### Read Path (simplified)
```
Client (read_at / read_at_batch)
  → DiskManager::read_at
  → Inode cache lookup
  → Build ExtentList (coalesce contiguous runs)
  → IoEngine::read:
      Mmap: memcpy from shared mapping
      Pread: coalesced positional reads
      IoUring: batched SQE submission
  → Reverse pipeline:
      AEAD decrypt → Zstd decompress → inverse SIMD filter
  → Return bytes
```

### Cross-Image Transfer (`transfer_file_to` / `splice_range_to`)
```
Source DiskManager
  → collect_inode_block_layout (LogicalRun[] with phys block IDs)
  → can_splice_fast_path (filter metadata, encryption, alignment check)
  → Tier selection:
      Reflink → copy_file_range → RawBlockCopy → LogicalReencode
  → Destination DiskManager
  → Journal both sides (source: FreeBlock/PunchHole, dest: AllocBlock/WriteInode)
  → Atomic commit: destination flush → source trim (PunchHole/CollapseRange)
```

---

## Version & Compatibility

- **Crate version**: 1.10.0 (Cargo.toml)
- **Rust edition**: 2024
- **On-disk format**: v3 (multi-block bitmaps + journal region + keyslot table)
- **Kani formal verification**: 165 proofs (CI-verified)
