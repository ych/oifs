# OIFS (O's Inode File System)

[![CI](https://github.com/ych/oifs/actions/workflows/rust.yml/badge.svg)](https://github.com/ych/oifs/actions/workflows/rust.yml)
[![Release](https://img.shields.io/badge/release-v1.11.0-blue.svg)](https://github.com/ych/oifs/releases/tag/1.11.0)
[![License](https://img.shields.io/badge/license-Apache--2.0-green.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-Edition%202024%20%7C%201.85%2B-orange.svg)](Cargo.toml)
[![Kani Verified](https://img.shields.io/badge/Kani%20Verified-192%20Proofs-blueviolet.svg)](docs/formal_verification/README.md)
[![Verus Verified](https://img.shields.io/badge/Verus%20Verified-209%20Items-teal.svg)](docs/formal_verification/README.md)
[![BaaaTON Certified](https://baaaton.com/api/v1/certify/badge/pg_dyn_mcp_mwrq0scq_v6be.svg)](https://baaaton.com/agora/pg_dyn_mcp_mwrq0scq_v6be)
[![Ask DeepWiki](https://img.shields.io/badge/Ask-DeepWiki-0ea5e9.svg)](https://deepwiki.com/ych/oifs)
<!-- [![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/ych/oifs) -->

[English](README.md) | [繁體中文](README_zh.md) | [📖 Online Documentation](https://ych.github.io/oifs/) | [🧠 DeepWiki](https://deepwiki.com/ych/oifs) | [`llms.txt`](llms.txt)

**OIFS** is a high-performance, single-file Unix-like inode filesystem engine written in Rust (Edition 2024). It packs an entire POSIX-style directory tree—with crash-safe WAL journaling, C2SP `XAES-256-GCM` & `XChaCha20-Poly1305` AEAD encryption, SIMD numerical compression filters, seekable 64 KiB random-access chunks, pure-Rust FUSE & zero-kext NFSv3 mounting, cross-image CoW reflink transfers, C/C++17/20 zero-copy bindings, and an AI MCP server—into one portable `.img` container file.

> 🌐 **Interactive Architecture & Specs**: [https://ych.github.io/oifs/](https://ych.github.io/oifs/)

---

## Why OIFS?

Choose OIFS when you need **real filesystem semantics inside a single portable file** without sacrificing raw throughput, compression ratio, or crash safety:

1. **AI Agent Sandboxes & Portable Workspaces**: Pack an entire project or agent memory into one encrypted `.img` container, fork it in O(1) via CoW (`oifs clone`), mount it via FUSE, or expose it directly to Claude Desktop / Cursor via the built-in `oifs_mcp` server.
2. **Scientific Telemetry & ML Datasets**: Replace bloated HDF5 archives or millions of scattered Zarr/Parquet files—SIMD Delta/Shuffle/BitShuffle + Seekable 64 KiB Zstd achieves up to **390× compression** while keeping microsecond random `read_at` and cross-image `FICLONERANGE` dataset splitting.
3. **Embedded App Asset Packs & Encrypted Vaults**: Unlike read-only ZIP/SquashFS archives, OIFS supports concurrent multi-process read-write, `F_RDLCK` read-only mounts, atomic `rename`, WAL crash recovery, and zero-copy C++17/20 `oifs::PinnableSlice` views over a single OS file descriptor.

### Positioning vs. Alternatives

| Capability | **OIFS** | SQLite (Blob Store) | HDF5 | SquashFS / DwarFS |
| :--- | :---: | :---: | :---: | :---: |
| **Read-Write + Crash-Safe WAL** | ✅ (Ordered WAL + `fsck`) | ✅ (SQLite WAL) | ⚠️ (fragile on crash) | ❌ (read-only) |
| **Multi-Process & OS Mount** | ✅ Shared-Disk (`fcntl` 256B Locks, Local/NFS/Lustre) + IPC + FUSE + `F_RDLCK` RO | ✅ File locks | ⚠️ SWMR only | ✅ FUSE (RO only) |
| **Built-in AEAD Encryption** | ✅ `XAES-256-GCM` / `XChaCha20-Poly1305` + SIV filenames | 🔌 Paid / third-party | ❌ | ❌ |
| **Numerical SIMD Filters + Seekable 64K** | ✅ Delta / Shuffle / BitShuffle + 64K Zstd | ❌ | ✅ Chunked filters | ⚠️ Generic / dedup |
| **POSIX Hierarchy & Cross-Image Reflink** | ✅ Directories, `rename`, `FICLONERANGE`, 1 OS FD | ❌ SQL tables | ⚠️ Group tree | ✅ Read-only tree |

---

## Architecture Overview

```mermaid
flowchart TB
    subgraph Clients["Clients & Interfaces"]
        Rust["Rust API / Async OifsAsyncTask"]
        CPP["C FFI (oifs.h) & Modern C++17/20 (oifs.hpp / co_await)"]
        FUSE["Pure-Rust FUSE ABI v7.28 (Linux / macFUSE)"]
        CLI["CLI (oifs) & MCP Server (oifs_mcp)"]
    end

    subgraph IPC["Multi-Process Coordination"]
        SD["Daemonless Shared-Disk (SharedVolume / SharedImagePool, 256B fcntl Locks, Local/NFS/Lustre)"]
        MP["Master-Proxy IPC (Maintenance Mode: UDS / TCP Challenge-Response)"]
    end

    subgraph Engine["OIFS Storage Engine (DiskManager)"]
        Cache["32-Shard Inode Cache & Sharded Dir Cache (Fibonacci Hash)"]
        Pipe["Out-of-Lock Pipeline: SIMD Delta/Shuffle/BitShuffle -> Zstd -> XAES-256-GCM / XChaCha20-Poly1305"]
        Transfer["3-Tier Cross-Image Transfer: FICLONERANGE -> copy_file_range -> Raw Blocks"]
        WAL["Metadata WAL (CRC32C, 128 KiB Ring, Ordered Mode, Deferred Checkpoint)"]
    end

    subgraph Storage["Dual Storage Engine (Single .img Container)"]
        Mmap["StorageMode::Mmap (Zero-Copy MAP_SHARED / PROT_READ)"]
        FileIo["StorageMode::FileIo (Zero-mmap pread/pwrite + 64-Shard DataPageCache)"]
    end

    Clients --> SD --> Cache
    Clients --> IPC --> Cache
    Cache --> Pipe --> WAL
    Cache --> Transfer
    WAL --> Storage
    Transfer --> Storage
```

---

## Quick Start

### Install CLI & Build Shared Library

```bash
# Option 1: One-line install directly from GitHub Release tag (no git clone needed)
cargo install --git https://github.com/ych/oifs --tag 1.11.0

# Option 2: Download prebuilt binaries (Linux x86_64/arm64 & macOS Intel/Apple Silicon)
#   https://github.com/ych/oifs/releases

# Option 3: Build locally from source (produces binaries + target/release/liboifs.{so,dylib})
cargo install --path .
cargo build --release
```

### Everyday CLI Workflows

```bash
# 1. Create a 64 MiB journaled image (add --encrypt for Argon2id + XAES-256-GCM + AES-256-GCM-SIV; optional --cipher xchacha20-poly1305)
oifs -i dataset.img create --size 64 --journal
oifs -i vault.img create --size 64 --journal --encrypt

# 2. Import/export files with automatic SIMD numerical filter selection & 64K seekable chunks
oifs filter-analyze telemetry.bin
oifs -i dataset.img put telemetry.bin --filter auto --chunked
oifs -i dataset.img get telemetry.bin restored.bin

# 3. Directories, POSIX xattrs, Keyslots, and read-only inspection (per-OFD shared lock, zero writes)
oifs -i dataset.img mkdir models
oifs -i dataset.img ls -r
oifs -i dataset.img xattr set telemetry.bin user.run run_042
oifs -i dataset.img --read-only stat telemetry.bin
oifs -i dataset.img --read-only --no-mmap cat README.txt
oifs -i vault.img keyslot list
oifs -i vault.img passwd

# 4. Mount natively via Zero-Kext NFSv3 (macOS auto default) or Pure-Rust FUSE (Linux /dev/fuse or macFUSE)
oifs -i dataset.img mount ./mnt --foreground
oifs -i dataset.img mount ./mnt_nfs --backend nfs --foreground
oifs -i dataset.img --read-only mount ./mnt_ro --foreground

# 5. Instant O(1) CoW image fork & 3-tier cross-image fast transfer / sub-range splice
oifs clone dataset.img sandbox_fork.img
oifs -i dataset.img transfer --to train.img telemetry.bin --dest /train/telemetry.bin
oifs -i dataset.img transfer --to shard.img telemetry.bin --offset 0 --len 65536 --trim-mode punch-hole

# 6. Integrity check (FSCK / Deep Scrub), telemetry metrics, dynamic capacity, Zstd dicts & migration
oifs -i dataset.img fsck --json
oifs -i dataset.img --read-only scrub --json
oifs -i dataset.img metrics
oifs -i dataset.img defrag
oifs -i dataset.img --auto-grow=256 put huge.bin /huge.bin
oifs -i dataset.img resize --size 128
oifs -i dataset.img vacuum --json
oifs -i dataset.img dict train --dir /logs -o logs.dict
oifs -i dataset.img --dict logs.dict put ./log1.json /logs/log1.json
oifs -i legacy_v1.img migrate    # Upgrades legacy v1 bincode inodes in place to fixed 256B v2/v3/v4 records
```

> **Format v2 / v3 / v4 Note**: Newly created images use **Format v3** (dynamic multi-block bitmaps scaling well beyond 128 MiB, Block 0 feature flags & master fencing slot, default end-to-end `OIND`/`ODIR` metadata block CRC32C, and fixed 256-byte **v2/v3/v4 inode records** with CRC32C and optional POSIX `xattr`). Legacy v1/unflagged images remain 100% readable/writable and can upgrade their inode table in place via `oifs migrate`.

---

## MCP Server for AI Agents 🤖

`oifs_mcp` (opt-in via `--features mcp`) exposes an OIFS `.img` container over local **stdio JSON-RPC** (`2024-11-05`) so **Claude Desktop, Claude Code, Cursor, Codex, Gemini CLI**, or custom model-agnostic agents get an isolated, persistent single-file sandbox.

### Multi-Client Setup & Baton Relay

- **Claude Code**:
  ```bash
  claude mcp add oifs-sandbox -- oifs_mcp /path/to/agent_workspace.img --size 64 --journal --auto-grow=512
  ```
- **Claude Desktop / Cursor / Codex / Gemini CLI (`mcpServers` JSON)**:
  ```json
  {
    "mcpServers": {
      "oifs-sandbox": {
        "command": "oifs_mcp",
        "args": ["/path/to/agent_workspace.img", "--size", "64", "--journal", "--auto-grow=512"],
        "env": {
          "OIFS_PASSWORD": "optional-vault-password"
        }
      }
    }
  }
  ```
- **Multi-Agent CoW Baton Relay & Shared Read-Only Inspection**: Fork an agent's workspace in O(1) (`oifs clone agent_a.img agent_b.img`) with 0 extra disk space until write divergence, or attach concurrent verifier agents with `--read-only` (OS `fcntl(F_RDLCK)` + `PROT_READ`).

### Exposed MCP Tools (18 Tools)

| Category | Tools | Key Parameters & Safety Bounds |
| :--- | :--- | :--- |
| **Read & Inspect** | `read_file`, `list_dir`, `stat_path`, `status`, `verify_integrity`, `load_zstd_dict` | `read_file` enforces a **256 KiB** default anti-token-drain cap (max **4 MiB**, UTF-8 boundary-safe `offset`/`max_bytes`); `list_dir` paginates at **500** entries (max **5,000** via `offset`/`limit`). |
| **Write & Atomic Batch** | `write_file`, `append_file`, `mkdir`, `delete_file`, `truncate_file`, `rename_path`, `write_batch` | `write_batch` commits mixed creates, directories, deletes, and renames atomically in chunked WAL transactions; all mutations are rejected under `--read-only`. |
| **Capacity & Dicts** | `resize_image`, `vacuum_image`, `configure_auto_grow`, `train_zstd_dict`, `set_default_zstd_dict` | Online `grow`/`resize`/`vacuum`, capped `auto_grow`, and custom Zstd dictionary training from container corpora. |

### What `oifs_mcp` Never Does & Clean-Exit Sovereignty

* **Zero Outbound Network / Zero Telemetry / Zero Hidden Tolls**: 100% Apache-2.0 open source; runs strictly offline over local stdio and never calls external APIs or requires accounts.
* **Mixed-Trust Encrypted Sandboxes (CRIME / BREACH Side-Channel Note)**: Compression occurs before AEAD encryption. If untrusted external inputs and secrets share the same encrypted file or Zstd dictionary, disable compression (`--no-compress` / `WritePolicy::Raw`) and separate trust domains—see [`SECURITY.md`](SECURITY.md).
* **Anti-Token-Drain Defaults**: Bounded `read_file` and `list_dir` pagination prevent huge files or directories from exhausting LLM context budgets.
* **Zero Vendor Lock-In (Clean Exit)**: Inspect, verify (`verify_integrity`), or export every byte anytime as native host files via `oifs mount` (pure-Rust FUSE or zero-kext NFSv3), `oifs cat`, or the C/C++17/20 & Rust APIs.
* **Machine-Readable Manifests**: [`llms.txt`](llms.txt) · [`server.json`](server.json) · [`SKILL.md`](SKILL.md) · [`SECURITY.md`](SECURITY.md) · [`.well-known/mcp.json`](.well-known/mcp.json) · [`.well-known/agent.json`](.well-known/agent.json)

---

## Code Examples

### Self-Contained Rust API Example

```rust
use std::io::{Read, Seek, SeekFrom};
use oifs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Creates a fresh 16 MiB journaled image (or opens existing) using Mmap or FileIo
    let dm = OpenOptions::new()
        .size_mb(16)
        .journal(true)
        .storage_mode(StorageMode::Mmap) // Or StorageMode::FileIo (zero mmap)
        .open("demo.img")?;

    // Single-transaction create + SIMD Delta/Shuffle + Seekable 64 KiB Zstd write
    let payload: Vec<u8> = (0u32..32_768).flat_map(u32::to_le_bytes).collect();
    let file_id = dm.create_file_with_data_with_filters(
        0,
        "telemetry.bin",
        &payload,
        CompressionMode::Seekable {
            chunk_size: 65_536,
            level: 3,
        },
        FilterConfig::numeric(4),
    )?;

    // Pinned read session + standard library Read/Seek cursor
    let session = dm.begin_read();
    let handle = session.open_file(file_id)?;
    let mut cursor = handle.cursor();
    cursor.seek(SeekFrom::Start(65_536))?;
    let mut slice = [0u8; 4096];
    cursor.read_exact(&mut slice)?;
    assert_eq!(&slice, &payload[65_536..65_536 + 4096]);
    drop(session);

    // Atomic metadata-only rename, structural fsck & end-to-end metadata scrub
    let dir_id = dm.create_directory(0, "archive")?;
    dm.rename(0, "telemetry.bin", dir_id, "run_01.bin")?;
    assert!(dm.verify_integrity()?.is_clean);
    assert!(dm.scrub()?.is_clean);
    Ok(())
}
```

> **Runnable Examples (`examples/`)**: `cargo run --example basic_fs` · `encrypted_vault` · `shared_disk_pool` · `kv_mvcc` · `columnar_query`

### Modern C++17 / C++20 Zero-Copy API (`include/oifs.hpp`)

```cpp
#include "oifs.hpp"
#include <cassert>
#include <vector>

int main() {
    assert(oifs::check_version() == OIFS_VERSION_COMPAT_OK);

    oifs::OpenOptions opts;
    opts.size = 16ULL * 1024 * 1024;
    opts.journaled = true;
    auto fs = oifs::FileSystem::open_with_options("cpp_demo.img", opts);

    // Typed span write with SIMD Delta+Shuffle numerical filter
    std::vector<float> weights(16384, 1.25f);
    fs.create_file_with_span("weights.f32", weights,
                             oifs::WritePolicy::Seekable64K, 3,
                             oifs::FilterConfig::numeric(4));

    // RocksDB-style PinnableSlice: 0-copy mmap pin or automatic 1-copy fallback
    auto session = fs.begin_read();
    auto handle = session.open_file("weights.f32");
    auto slice = handle.read_pinnable(0, 4096);
    auto view = slice.as_span<float>();
    assert(view[0] == 1.25f);

    // C++20 also supports `co_await fs.read_at_async(...)` with Inline Fast-Path zero-suspend!
    assert(fs.verify_integrity().is_clean);
}
```

---

## Core Capabilities & Engineering Highlights

*   **Dual Storage Engine (`Mmap` & `FileIo`)**: Defaults to zero-copy `MAP_SHARED` mmap, with an opt-in 100% `mmap`-free positional `pread`/`pwrite` engine (`--no-mmap` / `OIFS_STORAGE_MODE=pread`) backed by write-through bitmap/WAL mirrors, a 16-shard 4 MiB `MetadataBlockCache`, and a configurable 64-shard 32 MiB Second-Chance Clock `DataPageCache`.
*   **Strict Read-Only Mode (`F_RDLCK` + `PROT_READ`)**: Opens `0444` images with `O_RDONLY`, acquires shared OS read locks for concurrent multi-process inspection, preserves 0-copy `mmap_slice()`, verifies WAL cleanliness with zero writes, and suppresses all `Drop` flushes.
*   **Pure-Rust Cross-Platform FUSE (ABI v7.28)**: Zero external C library dependencies; single-FD open-handle multiplexing (1,000+ FUSE handles on 1 `.img` OS FD), dynamic `max_write` negotiation (`1 MiB` default, Linux `FUSE_MAX_PAGES` & `/sys/module/fuse/parameters/max_pages_limit`, macOS `-o iosize`), `FUSE_RENAME`/`RENAME2`, Finder metadata filtering, and UTF-8 NFD→NFC normalization.
*   **Atomic POSIX `rename` & 3-Tier Cross-Image Transfer / Sub-Range Splice**:
    *   Single-WAL-transaction `DiskManager::rename` with SIV filename re-encryption and cycle prevention.
    *   `clone_image` (APFS `clonefile` / Linux `FICLONE`), `transfer_file_to`, and `splice_range_to` (`FICLONERANGE` → `copy_file_range` → raw compressed block copy) with encryption/AAD fast-path gating, `(src_dev, dst_dev)` negative reflink cache, WAL ordered-mode `fdatasync`, Seekable 64K `ChunkEntry` rebasing, sparse zero-subtree skipping, `Head/Body/Tail` sandwich partitioning, and `SpliceTrimMode::{Keep, PunchHole, CollapseRange}`.
*   **Dynamic Auto-Grow, Online Resize & Vacuum**: Opt-in transparent expansion on block or inode exhaustion (`AutoGrowConfig`, `--auto-grow[=MAX_MB]`), O(1) in-place grow/tail-shrink within bitmap bounds, inode-preserving streaming atomic re-layout (`AtomicRelayout`) across the 128 MiB bitmap boundary or inode table expansion, and one-command compaction + space reclaim (`oifs vacuum`).
*   **Custom Zstd Dictionaries & Explicit `WriteBatch`**: Pooled thread-safe `ZstdDictRegistry` (`CDict`/`DDict`, CLI `--dict` & `oifs dict train`) with small-file `Auto` threshold bypass, plus `DiskManager::begin_write_batch()` coalescing mixed creates, directories, deletes, and renames into chunked 96 KiB WAL commits.
*   **Embedded LSM-Lite / WiscKey KV Store (`src/kv/`)**: Block-aligned `OIFSSST2` SSTables with `RESTART_INTERVAL = 16` prefix compression, sparse fence pointers, partial-overlap leveled compaction (`L0`–`L6`) with write-amplification telemetry, non-blocking MVCC `KvSnapshot` read isolation (delayed blob GC), linearized `compare_and_swap`, and zero-copy range/prefix scans coexisting inside `.img`.
*   **Columnar Numeric Container (`src/columnar.rs`)**: `"OICOL1\0\0"` row-group columnar storage layering per-column `FilterConfig` SIMD filters + pooled parallel Zstd, NaN-safe `ZoneMap` min/max pruning (`-0.0` normalized), late-materialization `ColumnReader::query`, 4-layer CRC32C checks, and Seekable encryption enforcement.
*   **Transactional WAL v2, End-to-End Metadata CRC32C & Master Fencing**: Opt-in 33-block (1 header + 128 KiB ring) WAL v2 (`WAL2` with monotonic `master_epoch` fencing against stale zombie writes), Block 0 `FeatureFlagsHeader` (`OIFX`) & `MasterFencingSlot` (`OFEN`), per-OFD locking (`F_OFD_SETLK` / `flock` with explicit `unlock_whole_file` across concurrent `fork()`), Inode v3/v4 CRC32C + POSIX `xattr` + `SEEK_DATA`/`SEEK_HOLE`, `FEATURE_INCOMPAT_METADATA_CRC` indirect (`OIND`) & directory (`ODIR`) CRC32C with online `oifs scrub`, and Prometheus runtime latency metrics (`oifs metrics`).
*   **128B Cache-Line Isolation & 32-Shard Concurrency**: 32-shard Fibonacci-hashed `BoundedInodeCache` & `ShardedDirCache`, 16/64-shard caches and `zstd_pool` workers isolated with 128-byte `CachePadded` alignment against cross-core false sharing, out-of-lock SIMD filter / Zstd / AEAD execution, and non-blocking `flush()`.
*   **Hardened Cryptography & Keyslots (`KEK -> DEK`)**: Block 0 `"OIFSKS01"` Keyslots with persisted OWASP/RFC 9106 Argon2id (`64 MiB`, `t=3`, `p=4`), O(1) rotation (`oifs passwd`), `RawKey256` & hybrid PQC `X-Wing` hooks, BLAKE2b-512 subkeys, SuperBlock `header_mac` anti-downgrade authentication, default hardware-accelerated C2SP `XAES-256-GCM` + RFC 8452 `AES-256-GCM-SIV` filenames (plus legacy `XChaCha20-Poly1305`), zeroed block reuse, owner-only `0600` files, bounded OOM/bomb protections, and loopback-only default TCP IPC (`--allow-remote-ipc` opt-in).
*   **Daemonless Shared-Disk Multi-Process & Bounded Image Pool (`SharedVolume` / `SharedImagePool`)**: Direct multi-process and multi-threaded access over Local FS, NFSv3/v4, and Lustre with zero sidecar files. Narrows `fcntl` byte-range locks (`F_OFD_SETLK` / `F_SETLK`) to individual 256-byte inode slots (Level 1) and the bitmap/WAL region (Level 2), coalesces same-process readers via a 64-shard `InodeLeaseTable`, uses optimistic CRC32C+`generation` path walks, streams payloads `> 64 KiB` via lock-free 2-Phase CoW with zero-allocation contiguous run coalescing and orphan block reclamation, and manages 1,000+ images inside a bounded 64-shard `SharedImagePool` with Second-Chance Clock eviction and busy-lease protection.
*   **Formal Verification & Quality Assurance**: **192 AWS Kani (CBMC) formal proofs** (8 function contracts + 184 standard harnesses, including 5 compositional `#[kani::stub_verified]` proofs; 34 fast harnesses run in CI), **5 Verus `#![no_std]` production crates** directly linked by `oifs` (**209 verified items, 0 errors**, zero `assume`/`admit`/`external_body`), **3 TLA+ protocol specs** (TLC in CI), ASan/LSan/UBSan/TSan & Miri checking, deterministic fault-injection simulation (DST), Bolero property/fuzz testing, Shuttle DPOR concurrency testing, and **98 integration test suites** (see [`SECURITY.md`](SECURITY.md)).

---

## Platform Support & Feature Flags

| Feature / Subsystem | Linux (`x86_64` / `aarch64`) | macOS (Apple Silicon / Intel) | Windows |
| :--- | :---: | :---: | :---: |
| Core Engine (`Mmap` / `FileIo`, WAL, Encryption, Filters, C/C++ FFI) | ✅ Full | ✅ Full | ⚠️ Experimental (OFD locks & Unix IPC are Unix-only) |
| Native Kernel FUSE Mount (`oifs mount`) | ✅ `/dev/fuse` + `fusermount3` | ✅ `macFUSE 5.x` (`SCM_RIGHTS`) | ❌ Userspace `dispatch_frame` only |
| Cross-Image Zero-Copy Reflink (`FICLONERANGE` / `clonefile`) | ✅ Btrfs / XFS / bcachefs / Lustre Lreflink | ✅ Whole-image APFS `clonefile`; sub-range raw fallback | ❌ Raw block fallback |
| `IoBackend::IoUring` | ✅ (`--features io_uring`, default) | ↩️ Falls back to `Pread` | ↩️ Falls back to `Pread` |
| Shared-Disk Multi-Process (`SharedVolume` / `SharedImagePool`) | ✅ `F_OFD_SETLK` (Local/NFS/Lustre) | ✅ `F_SETLK` (Local/NFS) | ❌ Standalone only |
| Master-Proxy Multi-Process IPC (Maintenance Mode) | ✅ UDS & TCP | ✅ UDS & TCP | ❌ Standalone only |

| Cargo Feature Flag | Default | Description |
| :--- | :---: | :--- |
| `cli` | ✅ On | Builds the `oifs` CLI binary (`clap`). |
| `io_uring` | ✅ On (Linux only) | Enables Linux `io_uring` async payload-read backend (`io-uring`). |
| `mcp` | ❌ Off | Builds the `oifs_mcp` JSON-RPC server (`rmcp`, `tokio`, `schemars`). |
| `blosc2` | ❌ Off | Enables optional native C-Blosc2 interop wrappers (`filters::blosc2_*`). |

---

## Performance Benchmarks

Measured on **Apple M5 Pro, 64 GiB RAM, macOS (`aarch64`, `--release`)**, operating on warm OS page cache (`Mmap` / `FileIo` + WAL where noted):

| Benchmark Scenario | Workload / Configuration | Result / Throughput | Notes / Comparison |
| :--- | :--- | :--- | :--- |
| **Dense Indirect `read_at`** | 1,000 × 1 MiB double-indirect reads (`Mmap`, warm cache) | **58.2 GB/s** (`16.8 ms`) | **2.63× faster** via batch leaf resolution + extent coalescing |
| **Sparse Subtree Hole-Skip** | 200 × 4 MiB unallocated subtrees (logical zero-fill) | **232.5 GB/s** (`3.36 ms`) | Logical throughput (skips unallocated subtrees without disk I/O; **4.55× faster**) |
| **Seekable 64K `read_at`** | 16 MiB seekable file (`1 MiB` / `4 KiB` seq reads) | **12.6 GB/s** (`1.27 ms`) / **3.32 GB/s** (`4.82 ms`) | **2.70× / 1.47× faster** via persistent worker pool + 4-chunk read-ahead |
| **Cross-Image Fast Transfer** | 16 MiB `Delta+Shuffle+Zstd` / 64 MiB Sparse (`64 KiB` alloc) | **0.04 ms** / **0.23 ms** (`RawBlockCopy`) | **137.7× / 104.0× faster** vs logical decompress+recompress (`6.14 ms` / `24.43 ms`) |
| **Cross-Image Zstd & Splice** | 16 MiB Zstd stream / 8 MiB Seekable Splice+Collapse | **0.47 ms** / **0.79 ms** | **16.3× / 2.81× faster** vs logical re-encode |
| **Whole-Image CoW Clone** | 64 MiB `.img` fork (`oifs clone`, APFS `clonefile`) | **0.09 ms** | **2.19× faster** than `std::fs::copy`, 0 extra disk space |
| **C++ Zero-Copy `PinnableSlice`** | Random 4 KiB reads (`Mmap`, `FileReadHandle`) | **4.5–6.1 ns/op** | **23×–27× faster** than path-based C `oifs_read_at` (`106–167 ns/op`) |
| **32-Shard Directory Cache** | 16 threads × 10k ops (97% lookup + 3% build) | **8.60M lookups/sec** (`3.24 ms`) | **9.97× faster** vs single `RwLock` |
| **Journal Durability Modes** | 500 × 512 B `create` + `write` (WAL, `Mmap`) | Lazy **626k/s** \| RangeAsync **234k/s** \| Strict **10.9k/s** | `Strict` **2.31× faster** via deferred metadata checkpointing |
| **Live macFUSE 5.5.0 Mount** | 16 MiB seq write (`Mmap+WAL` / `FileIo+WAL`) | **2.13 GB/s** / **1.09 GB/s** (warm peak) | Full OS VFS + kernel FUSE round-trip; UBC reads **19.5–20.7 GB/s** |
| **Numerical Data Compression** | 4-byte structured telemetry (`Delta` + Zstd) | **390.1× ratio** (99.7% savings) | **200× better** than raw Zstd (`1.95×`) |

---

## Build, Test & Formal Verification

```bash
# Run all 98 integration suites + unit tests
cargo test --release

# Run key suites under pure pread/pwrite StorageMode::FileIo (zero mmap)
OIFS_STORAGE_MODE=pread cargo test --release --test transfer_test --test rename_test --test fuse_test --test cpp_api_test --test read_only_mode_test

# Run live kernel FUSE mount E2E tests & APFS benchmark (requires macFUSE or /dev/fuse)
cargo test --release --test fuse_live_mount_test -- --ignored --nocapture --test-threads=1

# Run unbounded Verus proofs (5 #![no_std] crates, 209 verified items), Kani fast subset (34), and TLA+ (3 specs)
./scripts/verus_check.sh
./scripts/kani_fast_check.sh fast
./scripts/tla_check.sh

# Run all 192 Kani formal verification proofs in parallel
cargo kani --lib -j 8 --output-format=terse

# One-click pre-release verification (fmt, clippy, build, test, shuttle, kani, coverage)
./scripts/release_check.sh --quick
```

---

## License

Copyright (c) 2026 Yu-Chun Huang <ych@ychuang.org>

Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file except in compliance with the License. You may obtain a copy of the License at [http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0).
